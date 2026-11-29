//! Builders for the summary and review-page tests.

use chrono::Utc;
use ohara_core::task::decision::{
    CostIfWrong, DecisionId, DecisionRecord, DecisionState, Evidence,
};
use ohara_core::task::{
    CostCents, Deadline, Outcome, Role, RuntimeName, StepRecord, StepState, TaskId, TaskRecord,
    TaskState,
};

pub(super) fn task(state: TaskState) -> TaskRecord {
    let id = TaskId::new();
    TaskRecord {
        id,
        outcome: Outcome("make the failing test pass".into()),
        workflow: "bug".into(),
        repo_root: "/tmp/r".into(),
        base_sha: "b".into(),
        branch: format!("ohara/{}", id.to_string().to_lowercase()),
        state,
        deadline: Deadline(Utc::now()),
        cost_ceiling: Some(CostCents(500)),
        cost_spent: CostCents(120),
        contract_hash: None,
        heartbeat_at: None,
        round: 2,
        created_at: Utc::now() - chrono::Duration::minutes(30),
        finished_at: Some(Utc::now()),
        detail: None,
        push: false,
        source_branch: None,
    }
}

pub(super) fn decision(
    task: &TaskRecord,
    question: &str,
    cost: CostIfWrong,
    state: DecisionState,
) -> DecisionRecord {
    DecisionRecord {
        id: DecisionId::new(),
        task_id: task.id,
        round: 1,
        parent_ids: Vec::new(),
        question: question.into(),
        options: vec!["a".into(), "b".into()],
        chosen: "a".into(),
        runner_up: None,
        assumptions: Vec::new(),
        cost_if_wrong: cost,
        checkpoint_sha: None,
        evidence: Evidence {
            script_results: Vec::new(),
            runtime: None,
        },
        state,
        rejected_reason: None,
        human_verdict: None,
        verdict_note: None,
    }
}

pub(super) fn step(task: &TaskRecord, seq: u32, runtime: &str, from: Option<&str>) -> StepRecord {
    StepRecord {
        task_id: task.id,
        round: 1,
        seq,
        role: Role::Builder,
        runtime: RuntimeName(runtime.into()),
        model: None,
        state: StepState::Passed,
        started_at: Utc::now(),
        finished_at: None,
        head_sha: None,
        cost: None,
        failover_from: from.map(|f| RuntimeName(f.into())),
        transcript: "t.log".into(),
        summary: None,
    }
}
