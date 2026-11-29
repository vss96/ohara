use chrono::{DateTime, TimeZone, Utc};
use ohara_core::task::decision::{
    Assumption, CostIfWrong, DecisionId, DecisionRecord, DecisionState, Evidence, Verdict,
};
use ohara_core::task::{
    ContractHash, CostCents, Deadline, Outcome, Role, RuntimeName, StateChange, StepRecord,
    StepState, TaskId, TaskRecord, TaskState, TaskStore,
};
use ohara_storage::SqliteTaskStore;
use std::path::PathBuf;

fn ts(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms).single().unwrap()
}

fn task(created_ms: i64) -> TaskRecord {
    TaskRecord {
        id: TaskId::new(),
        outcome: Outcome("ship it".into()),
        workflow: "default".into(),
        repo_root: PathBuf::from("/tmp/repo"),
        base_sha: "abc123".into(),
        branch: "ohara/x".into(),
        state: TaskState::Drafting,
        deadline: Deadline(ts(9_000_000)),
        cost_ceiling: Some(CostCents(500)),
        cost_spent: CostCents(0),
        contract_hash: None,
        heartbeat_at: None,
        round: 0,
        created_at: ts(created_ms),
        finished_at: None,
        detail: None,
        push: false,
        source_branch: Some("feature/x".into()),
    }
}

fn step(task_id: TaskId, round: u32, seq: u32, state: StepState) -> StepRecord {
    StepRecord {
        task_id,
        round,
        seq,
        role: Role::Builder,
        runtime: RuntimeName("claude".into()),
        model: Some("m".into()),
        state,
        started_at: ts(1_000),
        finished_at: None,
        head_sha: None,
        cost: Some(CostCents(3)),
        failover_from: Some(RuntimeName("codex".into())),
        transcript: PathBuf::from("t.log"),
        summary: None,
    }
}

fn decision(task_id: TaskId, chosen: &str) -> DecisionRecord {
    DecisionRecord {
        id: DecisionId::new(),
        task_id,
        round: 1,
        parent_ids: vec![DecisionId::new()],
        question: "q".into(),
        options: vec!["a".into(), "b".into()],
        chosen: chosen.into(),
        runner_up: Some("b".into()),
        assumptions: vec![Assumption {
            text: "t".into(),
            check: Some(vec!["true".into()]),
        }],
        cost_if_wrong: CostIfWrong::High,
        checkpoint_sha: None,
        evidence: Evidence {
            script_results: vec![],
            runtime: None,
        },
        state: DecisionState::Proposed,
        rejected_reason: None,
        human_verdict: None,
        verdict_note: None,
    }
}

async fn open(dir: &tempfile::TempDir) -> SqliteTaskStore {
    SqliteTaskStore::open(&dir.path().join("harness.sqlite"))
        .await
        .unwrap()
}

#[tokio::test]
async fn push_flag_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(&dir).await;
    let mut t = task(1);
    t.push = true;
    s.create_task(&t).await.unwrap();
    assert!(s.get_task(&t.id).await.unwrap().unwrap().push);
}

#[tokio::test]
async fn create_get_update_task_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(&dir).await;
    let mut t = task(1_000);
    s.create_task(&t).await.unwrap();
    assert_eq!(s.get_task(&t.id).await.unwrap(), Some(t.clone()));
    assert_eq!(s.get_task(&TaskId::new()).await.unwrap(), None);

    t.state = TaskState::Running;
    t.contract_hash = Some(ContractHash([7; 32]));
    t.heartbeat_at = Some(ts(2_000));
    t.cost_ceiling = None;
    t.cost_spent = CostCents(42);
    t.round = 2;
    t.finished_at = Some(ts(3_000));
    t.detail = Some("note".into());
    s.update_task(&t).await.unwrap();
    assert_eq!(s.get_task(&t.id).await.unwrap(), Some(t));
}

#[tokio::test]
async fn list_tasks_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(&dir).await;
    let (a, b, c) = (task(1_000), task(3_000), task(2_000));
    for t in [&a, &b, &c] {
        s.create_task(t).await.unwrap();
    }
    let ids: Vec<_> = s
        .list_tasks()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect();
    assert_eq!(ids, vec![b.id, c.id, a.id]);
}

#[tokio::test]
async fn record_step_upserts_on_key() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(&dir).await;
    let t = task(1_000);
    s.create_task(&t).await.unwrap();
    let mut st = step(t.id, 1, 1, StepState::Running);
    s.record_step(&st).await.unwrap();
    s.record_step(&step(t.id, 1, 2, StepState::Running))
        .await
        .unwrap();
    st.state = StepState::Passed;
    st.finished_at = Some(ts(5_000));
    st.summary = Some("done".into());
    s.record_step(&st).await.unwrap();
    let steps = s.list_steps(&t.id).await.unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0], st);
    assert_eq!(steps[1].seq, 2);
}

#[tokio::test]
async fn put_decision_upserts_and_lists_by_task() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(&dir).await;
    let t = task(1_000);
    let other = task(2_000);
    let mut d = decision(t.id, "a");
    s.put_decision(&d).await.unwrap();
    s.put_decision(&decision(other.id, "z")).await.unwrap();
    d.state = DecisionState::Settled;
    d.human_verdict = Some(Verdict::Overturned);
    d.verdict_note = Some("no".into());
    s.put_decision(&d).await.unwrap();
    let got = s.list_decisions(&t.id).await.unwrap();
    assert_eq!(got, vec![d]);
}

#[tokio::test]
async fn set_verdict_touches_only_the_verdict_columns() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(&dir).await;
    let t = task(1_000);
    let mut d = decision(t.id, "a");
    d.state = DecisionState::Settled;
    s.put_decision(&d).await.unwrap();
    s.set_verdict(&d.id, Verdict::Upheld, Some("fine".into()))
        .await
        .unwrap();
    d.human_verdict = Some(Verdict::Upheld);
    d.verdict_note = Some("fine".into());
    assert_eq!(s.list_decisions(&t.id).await.unwrap(), vec![d.clone()]);
    s.set_verdict(&d.id, Verdict::Overturned, None)
        .await
        .unwrap();
    let got = &s.list_decisions(&t.id).await.unwrap()[0];
    assert_eq!(got.human_verdict, Some(Verdict::Overturned));
    assert_eq!(got.verdict_note, None);
    let unknown = ohara_core::task::decision::DecisionId::new();
    assert!(s
        .set_verdict(&unknown, Verdict::Upheld, None)
        .await
        .is_err());
}

#[tokio::test]
async fn list_decisions_is_chronological_within_and_across_rounds() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(&dir).await;
    let t = task(1_000);
    // Ids sort opposite to insertion order, so `ORDER BY id` would reverse them.
    let ids = [
        "7ZZZZZZZZZZZZZZZZZZZZZZZZZ",
        "5ZZZZZZZZZZZZZZZZZZZZZZZZZ",
        "3ZZZZZZZZZZZZZZZZZZZZZZZZZ",
        "1ZZZZZZZZZZZZZZZZZZZZZZZZZ",
    ];
    // (round, chosen) in proposal order; round 2 proposed before round 1 was settled is
    // not realistic, so keep rounds non-decreasing and check ties keep insertion order.
    let plan = [
        (1, "r1-first"),
        (1, "r1-second"),
        (2, "r2-first"),
        (2, "r2-second"),
    ];
    for (id, (round, chosen)) in ids.iter().zip(plan) {
        let mut d = decision(t.id, chosen);
        d.id = serde_json::from_str(&format!("\"{id}\"")).unwrap();
        d.round = round;
        s.put_decision(&d).await.unwrap();
    }
    let got: Vec<String> = s
        .list_decisions(&t.id)
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.chosen)
        .collect();
    assert_eq!(got, ["r1-first", "r1-second", "r2-first", "r2-second"]);
}

#[tokio::test]
async fn harness_migrations_do_not_touch_index_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("harness.sqlite");
    drop(SqliteTaskStore::open(&path).await.unwrap());
    let c = rusqlite::Connection::open(&path).unwrap();
    let n = |name: &str| -> i64 {
        c.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = ?1",
            [name],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(n("commit_record"), 0);
    assert_eq!(n("task"), 1);
    assert_eq!(n("step"), 1);
    assert_eq!(n("decision"), 1);
}

#[tokio::test]
async fn concurrent_writers_do_not_fail_busy() {
    let dir = tempfile::tempdir().unwrap();
    let a = open(&dir).await;
    let b = open(&dir).await;
    let t = task(1_000);
    a.create_task(&t).await.unwrap();
    let id = t.id;
    let run = |s: SqliteTaskStore| async move {
        for i in 0..50 {
            s.heartbeat(&id, ts(10_000 + i)).await.unwrap();
        }
    };
    tokio::join!(run(a), run(b));
}

#[tokio::test]
async fn set_state_if_applies_only_from_expected_states() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(&dir).await;
    let mut t = task(1_000);
    t.state = TaskState::Running;
    t.heartbeat_at = Some(ts(2_000));
    t.detail = Some("note".into());
    s.create_task(&t).await.unwrap();

    let stop = StateChange {
        to: TaskState::Stopped,
        finished_at: Some(ts(5_000)),
        detail: None,
        heartbeat_at: None,
    };
    assert!(s
        .set_state_if(
            &t.id,
            &[TaskState::Running, TaskState::AwaitingApproval],
            &stop
        )
        .await
        .unwrap());
    let got = s.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(got.state, TaskState::Stopped);
    assert_eq!(got.finished_at, Some(ts(5_000)));
    assert_eq!(got.detail.as_deref(), Some("note"), "None keeps detail");
    assert_eq!(got.heartbeat_at, Some(ts(2_000)), "None keeps heartbeat");

    // A supervisor finishing after the stop must not overwrite it.
    let done = StateChange {
        to: TaskState::Succeeded,
        finished_at: Some(ts(6_000)),
        detail: Some("x".into()),
        heartbeat_at: None,
    };
    assert!(!s
        .set_state_if(&t.id, &[TaskState::Running], &done)
        .await
        .unwrap());
    assert_eq!(s.get_task(&t.id).await.unwrap().unwrap(), got);

    let resume = StateChange {
        to: TaskState::Running,
        finished_at: None,
        detail: Some("resumed".into()),
        heartbeat_at: Some(ts(7_000)),
    };
    assert!(s
        .set_state_if(&t.id, &[TaskState::Stopped], &resume)
        .await
        .unwrap());
    let got = s.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(got.state, TaskState::Running);
    assert_eq!(got.finished_at, None);
    assert_eq!(got.detail.as_deref(), Some("resumed"));
    assert_eq!(got.heartbeat_at, Some(ts(7_000)));
    assert!(!s
        .set_state_if(&TaskId::new(), &[TaskState::Running], &resume)
        .await
        .unwrap());
}

#[tokio::test]
async fn column_scoped_writes_leave_other_columns_alone() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(&dir).await;
    let mut t = task(1_000);
    t.state = TaskState::Running;
    t.heartbeat_at = Some(ts(2_000));
    s.create_task(&t).await.unwrap();
    // A stop lands; then the supervisor's column writes must keep it.
    s.set_state_if(
        &t.id,
        &[TaskState::Running],
        &StateChange {
            to: TaskState::Stopped,
            finished_at: Some(ts(3_000)),
            detail: None,
            heartbeat_at: None,
        },
    )
    .await
    .unwrap();
    s.add_cost(&t.id, CostCents(7)).await.unwrap();
    s.add_cost(&t.id, CostCents(5)).await.unwrap();
    s.set_round(&t.id, 4).await.unwrap();
    s.clear_heartbeat(&t.id).await.unwrap();
    let got = s.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(got.state, TaskState::Stopped);
    assert_eq!(got.cost_spent, CostCents(12));
    assert_eq!(got.round, 4);
    assert_eq!(got.heartbeat_at, None);
    assert!(s.set_round(&TaskId::new(), 1).await.is_err());
}

#[tokio::test]
async fn update_task_if_applies_only_from_the_expected_state() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(&dir).await;
    let t = task(1_000);
    s.create_task(&t).await.unwrap();
    let ready = TaskRecord {
        state: TaskState::AwaitingApproval,
        detail: Some("drafted".into()),
        ..t.clone()
    };
    assert!(s.update_task_if(&ready, TaskState::Drafting).await.unwrap());
    assert_eq!(s.get_task(&t.id).await.unwrap(), Some(ready.clone()));
    let stale = TaskRecord {
        state: TaskState::Running,
        ..ready.clone()
    };
    assert!(!s.update_task_if(&stale, TaskState::Drafting).await.unwrap());
    assert_eq!(s.get_task(&t.id).await.unwrap(), Some(ready));
}
