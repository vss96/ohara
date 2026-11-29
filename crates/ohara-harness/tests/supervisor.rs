//! Supervisor loop against a temp git repo (a tiny cargo crate for the
//! end-to-end case), an in-memory `TaskStore` and scripted runtimes. Never a
//! real agent CLI.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use ohara_core::task::decision::{
    Assumption, CostIfWrong, DecisionId, DecisionRecord, DecisionState, Evidence, Verdict,
};
use ohara_core::task::{
    CostCents, Deadline, Outcome, Role, RuntimeName, StateChange, StepRecord, StepState, TaskId,
    TaskRecord, TaskState, TaskStore,
};
use ohara_harness::agent::roles::RoleRunner;
use ohara_harness::agent::{AgentOutcome, AgentRequest, AgentRuntime, AgentStatus};
use ohara_harness::config::{HarnessConfig, RoleMap, RuntimeKind, RuntimeSpec};
use ohara_harness::contract::freeze::freeze;
use ohara_harness::contract::{Budget, Contract, Script, ScriptKind};
use ohara_harness::git::Git;
use ohara_harness::supervisor::Supervisor;

// ---------------------------------------------------------------- store

#[derive(Default)]
struct MemStore {
    tasks: Mutex<Vec<TaskRecord>>,
    steps: Mutex<Vec<StepRecord>>,
    decisions: Mutex<Vec<DecisionRecord>>,
    /// When set, the next `get_task` returns the row as it was and then a
    /// `stop` lands: the reader holds a stale `Running` copy.
    stop_after_next_read: std::sync::atomic::AtomicBool,
}

impl MemStore {
    fn task(&self, id: &TaskId) -> TaskRecord {
        self.tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == *id)
            .cloned()
            .unwrap()
    }

    fn edit_task(&self, id: &TaskId, f: impl FnOnce(&mut TaskRecord)) {
        let mut tasks = self.tasks.lock().unwrap();
        f(tasks.iter_mut().find(|t| t.id == *id).unwrap());
    }

    fn steps_of(&self, round: u32) -> Vec<StepRecord> {
        let mut s: Vec<StepRecord> = self
            .steps
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.round == round)
            .cloned()
            .collect();
        s.sort_by_key(|s| s.seq);
        s
    }

    /// Propose a decision for the task's current round, as `propose_decision`
    /// would.
    fn propose(&self, id: &TaskId, question: &str) -> DecisionId {
        self.propose_checked(id, question, None)
    }

    /// Like [`Self::propose`], with one assumption carrying a check argv.
    fn propose_checked(
        &self,
        id: &TaskId,
        question: &str,
        check: Option<Vec<String>>,
    ) -> DecisionId {
        let round = self.task(id).round;
        let d = DecisionRecord {
            id: DecisionId::new(),
            task_id: *id,
            round,
            parent_ids: vec![],
            question: question.into(),
            options: vec!["a".into(), "b".into()],
            chosen: "a".into(),
            runner_up: Some("b".into()),
            assumptions: check
                .map(|check| {
                    vec![Assumption {
                        text: "holds".into(),
                        check: Some(check),
                    }]
                })
                .unwrap_or_default(),
            cost_if_wrong: CostIfWrong::Low,
            checkpoint_sha: None,
            evidence: Evidence {
                script_results: vec![],
                runtime: None,
            },
            state: DecisionState::Proposed,
            rejected_reason: None,
            human_verdict: None,
            verdict_note: None,
        };
        let id = d.id;
        self.decisions.lock().unwrap().push(d);
        id
    }

    fn decision(&self, id: DecisionId) -> DecisionRecord {
        self.decisions
            .lock()
            .unwrap()
            .iter()
            .find(|d| d.id == id)
            .cloned()
            .unwrap()
    }
}

#[async_trait]
impl TaskStore for MemStore {
    async fn create_task(&self, t: &TaskRecord) -> ohara_core::Result<()> {
        self.tasks.lock().unwrap().push(t.clone());
        Ok(())
    }
    async fn update_task(&self, t: &TaskRecord) -> ohara_core::Result<()> {
        let mut tasks = self.tasks.lock().unwrap();
        tasks.retain(|x| x.id != t.id);
        tasks.push(t.clone());
        Ok(())
    }
    async fn get_task(&self, id: &TaskId) -> ohara_core::Result<Option<TaskRecord>> {
        let found = self
            .tasks
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == *id)
            .cloned();
        if self
            .stop_after_next_read
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.edit_task(id, |t| t.state = TaskState::Stopped);
        }
        Ok(found)
    }
    async fn list_tasks(&self) -> ohara_core::Result<Vec<TaskRecord>> {
        Ok(self.tasks.lock().unwrap().clone())
    }
    async fn heartbeat(&self, id: &TaskId, at: DateTime<Utc>) -> ohara_core::Result<()> {
        self.edit_task(id, |t| t.heartbeat_at = Some(at));
        Ok(())
    }
    async fn record_step(&self, s: &StepRecord) -> ohara_core::Result<()> {
        let mut steps = self.steps.lock().unwrap();
        steps.retain(|x| (x.task_id, x.round, x.seq) != (s.task_id, s.round, s.seq));
        steps.push(s.clone());
        Ok(())
    }
    async fn list_steps(&self, id: &TaskId) -> ohara_core::Result<Vec<StepRecord>> {
        let mut s: Vec<StepRecord> = self
            .steps
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.task_id == *id)
            .cloned()
            .collect();
        s.sort_by_key(|s| (s.round, s.seq));
        Ok(s)
    }
    async fn put_decision(&self, d: &DecisionRecord) -> ohara_core::Result<()> {
        let mut ds = self.decisions.lock().unwrap();
        match ds.iter_mut().find(|x| x.id == d.id) {
            Some(slot) => *slot = d.clone(),
            None => ds.push(d.clone()),
        }
        Ok(())
    }
    async fn list_decisions(&self, id: &TaskId) -> ohara_core::Result<Vec<DecisionRecord>> {
        Ok(self
            .decisions
            .lock()
            .unwrap()
            .iter()
            .filter(|d| d.task_id == *id)
            .cloned()
            .collect())
    }
    async fn set_state_if(
        &self,
        id: &TaskId,
        expected: &[TaskState],
        change: &StateChange,
    ) -> ohara_core::Result<bool> {
        let mut tasks = self.tasks.lock().unwrap();
        let Some(t) = tasks
            .iter_mut()
            .find(|t| t.id == *id && expected.contains(&t.state))
        else {
            return Ok(false);
        };
        t.state = change.to;
        t.finished_at = change.finished_at;
        if let Some(d) = &change.detail {
            t.detail = Some(d.clone());
        }
        if let Some(h) = change.heartbeat_at {
            t.heartbeat_at = Some(h);
        }
        Ok(true)
    }
    async fn update_task_if(
        &self,
        t: &TaskRecord,
        expected: TaskState,
    ) -> ohara_core::Result<bool> {
        let mut tasks = self.tasks.lock().unwrap();
        let Some(slot) = tasks
            .iter_mut()
            .find(|x| x.id == t.id && x.state == expected)
        else {
            return Ok(false);
        };
        *slot = t.clone();
        Ok(true)
    }
    async fn add_cost(&self, id: &TaskId, delta: CostCents) -> ohara_core::Result<()> {
        self.edit_task(id, |t| t.cost_spent = CostCents(t.cost_spent.0 + delta.0));
        Ok(())
    }
    async fn set_round(&self, id: &TaskId, round: u32) -> ohara_core::Result<()> {
        self.edit_task(id, |t| t.round = round);
        Ok(())
    }
    async fn clear_heartbeat(&self, id: &TaskId) -> ohara_core::Result<()> {
        self.edit_task(id, |t| t.heartbeat_at = None);
        Ok(())
    }
    async fn set_verdict(
        &self,
        _: &DecisionId,
        _: Verdict,
        _: Option<String>,
    ) -> ohara_core::Result<()> {
        Ok(())
    }
}

// -------------------------------------------------------------- runtime

type BoxFut = Pin<Box<dyn Future<Output = AgentOutcome> + Send>>;
type Act = Box<dyn Fn(u32, AgentRequest) -> BoxFut + Send + Sync>;

/// Runtime whose n-th call runs `act(n, req)`.
struct Scripted {
    name: RuntimeName,
    act: Act,
    calls: Mutex<Vec<AgentRequest>>,
}

impl Scripted {
    fn new(act: impl Fn(u32, AgentRequest) -> BoxFut + Send + Sync + 'static) -> Arc<Self> {
        Self::named("scripted", act)
    }

    fn named(
        name: &str,
        act: impl Fn(u32, AgentRequest) -> BoxFut + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            name: RuntimeName(name.into()),
            act: Box::new(act),
            calls: Mutex::new(vec![]),
        })
    }

    fn calls(&self) -> Vec<AgentRequest> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl AgentRuntime for Scripted {
    fn name(&self) -> &RuntimeName {
        &self.name
    }
    async fn run(&self, req: AgentRequest) -> ohara_harness::Result<AgentOutcome> {
        let n = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(req.clone());
            calls.len() as u32 - 1
        };
        Ok((self.act)(n, req).await)
    }
}

fn done(cost: Option<u64>) -> AgentOutcome {
    AgentOutcome {
        status: AgentStatus::Completed,
        final_message: "done".into(),
        cost: cost.map(CostCents),
        exit_code: Some(0),
    }
}

fn runner(rt: Arc<Scripted>) -> RoleRunner {
    let spec = RuntimeSpec {
        kind: RuntimeKind::ClaudeCode,
        model: None,
        command: None,
        prompt: None,
        done: None,
    };
    let cfg = HarnessConfig {
        runtimes: BTreeMap::from([(rt.name.clone(), spec)]),
        roles: RoleMap(BTreeMap::from([(Role::Builder, vec![rt.name.clone()])])),
    };
    RoleRunner::new(&cfg, move |_, _| rt.clone() as Arc<dyn AgentRuntime>).unwrap()
}

// -------------------------------------------------------------- fixture

const FAILING_LIB: &str = "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn adds() {\n        assert_eq!(super::add(2, 2), 4);\n    }\n}\n";
const FIXED_LIB: &str = "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn adds() {\n        assert_eq!(super::add(2, 2), 4);\n    }\n}\n";

struct Fx {
    _tmp: tempfile::TempDir,
    worktree: PathBuf,
    store: Arc<MemStore>,
    task: TaskRecord,
}

impl Fx {
    fn git(&self) -> Git {
        Git::new(&self.worktree)
    }

    fn head(&self) -> String {
        self.git().head().unwrap()
    }

    fn subjects(&self) -> Vec<String> {
        self.git()
            .run(&["log", "--format=%s"])
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn supervisor(&self, rt: Arc<Scripted>) -> Supervisor {
        Supervisor::new(
            self.store.clone() as Arc<dyn TaskStore>,
            runner(rt),
            self.git(),
        )
    }
}

fn sh(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// Contract script that passes once `done.txt` exists.
fn done_check() -> Script {
    Script {
        name: "done".into(),
        run: vec!["sh".into(), "-c".into(), "test -f done.txt".into()],
        kind: ScriptKind::Check,
        required_tests: vec![],
        min_tests: None,
        allow_test_removal: false,
    }
}

fn cargo_tests() -> Script {
    Script {
        name: "tests".into(),
        // Own target dir: the outer `cargo test` holds the shared one.
        run: vec![
            "cargo".into(),
            "test".into(),
            "--target-dir".into(),
            "target".into(),
        ],
        kind: ScriptKind::Test,
        required_tests: vec!["adds".into()],
        min_tests: None,
        allow_test_removal: false,
    }
}

async fn setup(script: Script, deadline: DateTime<Utc>, ceiling: Option<u64>) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    sh(&repo, &["init", "-q"]);
    std::fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(repo.join("src/lib.rs"), FAILING_LIB).unwrap();
    std::fs::write(repo.join(".gitignore"), "target/\n*.log\n").unwrap();
    std::fs::write(repo.join("protected.txt"), "keep\n").unwrap();
    sh(&repo, &["add", "."]);
    sh(&repo, &["commit", "-q", "-m", "init"]);
    let base = Git::new(&repo).head().unwrap();

    let id = TaskId::new();
    let worktree = tmp
        .path()
        .join("tasks")
        .join(id.to_string())
        .join("worktree");
    std::fs::create_dir_all(worktree.parent().unwrap()).unwrap();
    let branch = format!("ohara/{}", id.to_string().to_lowercase());
    Git::new(&repo)
        .worktree_add(&worktree, &branch, &base)
        .unwrap();
    let contract = Contract {
        outcome: "make add add".into(),
        protected_paths: vec!["protected.txt".into()],
        allow_manifest_edits: vec![],
        budget: Budget {
            deadline: Deadline(deadline),
            cost_ceiling_cents: None,
        },
        scripts: vec![script],
        rubrics: vec![],
    };
    let hash = freeze(&Git::new(&worktree), &id, &contract).unwrap();
    let task = TaskRecord {
        id,
        outcome: Outcome("make add add".into()),
        workflow: "bug".into(),
        repo_root: repo.clone(),
        base_sha: base,
        branch,
        state: TaskState::Running,
        deadline: Deadline(deadline),
        cost_ceiling: ceiling.map(CostCents),
        cost_spent: CostCents(0),
        contract_hash: Some(hash),
        heartbeat_at: Some(Utc::now()),
        round: 0,
        created_at: Utc::now(),
        finished_at: None,
        detail: None,
        push: false,
        source_branch: None,
    };
    let store = Arc::new(MemStore::default());
    store.create_task(&task).await.unwrap();
    Fx {
        _tmp: tmp,
        worktree,
        store,
        task,
    }
}

fn far() -> DateTime<Utc> {
    Utc::now() + Duration::minutes(10)
}

fn write(req: &AgentRequest, file: &str, body: &str) {
    std::fs::write(req.cwd.join(file), body).unwrap();
}

// ---------------------------------------------------------------- tests

#[tokio::test(flavor = "multi_thread")]
async fn fixes_failing_test_and_succeeds() {
    let fx = setup(cargo_tests(), far(), None).await;
    let (store, id) = (fx.store.clone(), fx.task.id);
    let proposed = Arc::new(Mutex::new(None));
    let slot = proposed.clone();
    let rt = Scripted::new(move |_, req| {
        write(&req, "src/lib.rs", FIXED_LIB);
        *slot.lock().unwrap() = Some(store.propose(&id, "fix in place?"));
        Box::pin(async { done(None) })
    });
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    let task = fx.store.task(&id);
    assert_eq!(task.state, TaskState::Succeeded);
    assert_eq!(task.round, 1);
    assert!(task.finished_at.is_some());
    assert_eq!(task.heartbeat_at, None, "a clean exit clears the heartbeat");
    assert_eq!(rt.calls().len(), 1, "one round");
    let prompt = &rt.calls()[0].prompt;
    assert!(prompt.contains("make add add"), "{prompt}");
    assert!(
        prompt.contains("cargo"),
        "contract is in the prompt: {prompt}"
    );
    assert!(prompt.contains("propose_decision"), "{prompt}");
    assert_eq!(rt.calls()[0].deadline, fx.task.deadline);
    assert!(rt.calls()[0].mcp_config.is_some());

    assert_eq!(fx.subjects(), vec!["ohara: round 1", "init"]);
    let head = fx.head();
    let steps = fx.store.steps_of(1);
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].role, Role::Builder);
    assert_eq!(steps[0].state, StepState::Passed);
    assert_eq!(steps[0].head_sha.as_deref(), Some(head.as_str()));
    let d = fx.store.decision(proposed.lock().unwrap().unwrap());
    assert_eq!(d.state, DecisionState::Settled);
    assert_eq!(d.checkpoint_sha.as_deref(), Some(head.as_str()));
    assert!(fx.git().status_porcelain().unwrap().trim().is_empty());

    // Hand-back cut the run into a branch at the checkpoint (no `--push`, so
    // nothing left the machine) and recorded the commands to publish it.
    let low = id.to_string().to_lowercase();
    assert_eq!(fx.git().resolve(&format!("ohara/{low}/1")), Some(head));
    assert_eq!(fx.git().resolve(&format!("ohara/{low}")), None);
    let note = std::fs::read_to_string(fx.worktree.parent().unwrap().join("handback.txt")).unwrap();
    assert!(
        note.contains(&format!("git push -u origin ohara/{low}/1")),
        "{note}"
    );
    // The reports: summary (with the settled decision), the review page, and
    // the saved check they were built from.
    let dir = fx.worktree.parent().unwrap();
    let summary = std::fs::read_to_string(dir.join("summary.md")).unwrap();
    assert!(summary.contains("## Script results"), "{summary}");
    assert!(summary.contains(&format!("ohara/{low}/1")), "{summary}");
    let page = std::fs::read_to_string(dir.join("review.html")).unwrap();
    assert!(page.contains("prefers-color-scheme"), "{page}");
    let check = std::fs::read_to_string(dir.join("last-check.json")).unwrap();
    assert!(check.contains("\"satisfied\": true"), "{check}");
    assert!(check.contains("\"checkpoint_sha\""), "{check}");
    assert!(summary.contains("Script results (round 1)"), "{summary}");
}

#[tokio::test(flavor = "multi_thread")]
async fn deadline_kills_running_step_and_hands_back_last_checkpoint() {
    let deadline = Utc::now() + Duration::seconds(3);
    let fx = setup(done_check(), deadline, None).await;
    let rt = Scripted::new(move |n, req| {
        match n {
            0 => write(&req, "notes.txt", "round one\n"),
            _ => write(&req, "junk.txt", "unfinished\n"),
        }
        Box::pin(async move {
            if n > 0 {
                // Ignores its deadline: the supervisor must kill it.
                std::future::pending::<()>().await;
            }
            done(None)
        })
    });
    let id = fx.task.id;
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();
    let returned_at = Utc::now();

    assert_eq!(state, TaskState::TimedOut);
    assert!(
        returned_at < deadline + Duration::seconds(5),
        "returned {returned_at}, deadline {deadline}"
    );
    let task = fx.store.task(&id);
    assert_eq!(task.state, TaskState::TimedOut);
    assert_eq!(task.detail.as_deref(), Some("deadline"));
    let checkpoint = fx.store.steps_of(1)[0].head_sha.clone().unwrap();
    assert_eq!(fx.head(), checkpoint, "hands back the round 1 checkpoint");
    assert!(!fx.worktree.join("junk.txt").exists());
    assert!(fx.worktree.join("notes.txt").exists());
    let round2 = fx.store.steps_of(2);
    assert_eq!(round2.len(), 1);
    assert_eq!(round2[0].state, StepState::Aborted);
    assert!(round2[0].finished_at.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn cost_ceiling_stops_task() {
    let fx = setup(done_check(), far(), Some(100)).await;
    let rt = Scripted::new(move |n, req| {
        write(&req, &format!("work{n}.txt"), "x\n");
        Box::pin(async { done(Some(60)) })
    });
    let id = fx.task.id;
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::TimedOut);
    let task = fx.store.task(&id);
    assert_eq!(task.detail.as_deref(), Some("cost ceiling"));
    assert_eq!(task.cost_spent, CostCents(120));
    assert_eq!(rt.calls().len(), 2);
    let second = &rt.calls()[1].prompt;
    assert!(
        second.contains("done") && second.contains("exited with"),
        "round 2 sees round 1's failures: {second}"
    );
    let checkpoint = fx.store.steps_of(1)[0].head_sha.clone().unwrap();
    assert_eq!(fx.head(), checkpoint);
    assert!(
        !fx.worktree.join("work1.txt").exists(),
        "round 2 is discarded"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn guard_violation_resets_and_continues() {
    let fx = setup(done_check(), far(), None).await;
    let (store, id) = (fx.store.clone(), fx.task.id);
    let proposed = Arc::new(Mutex::new(None));
    let slot = proposed.clone();
    let rt = Scripted::new(move |n, req| {
        match n {
            0 => {
                write(&req, "protected.txt", "tampered\n");
                write(&req, "done.txt", "x\n");
                *slot.lock().unwrap() = Some(store.propose(&id, "edit the protected file?"));
            }
            _ => write(&req, "done.txt", "x\n"),
        }
        Box::pin(async { done(None) })
    });
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    assert_eq!(rt.calls().len(), 2);
    let d = fx.store.decision(proposed.lock().unwrap().unwrap());
    assert_eq!(d.state, DecisionState::Rejected);
    let reason = d.rejected_reason.unwrap();
    assert!(reason.starts_with("guard: "), "{reason}");
    assert!(reason.contains("protected.txt"), "{reason}");
    assert_eq!(
        std::fs::read_to_string(fx.worktree.join("protected.txt")).unwrap(),
        "keep\n"
    );
    assert_eq!(fx.subjects(), vec!["ohara: round 2", "init"]);
    assert_eq!(fx.store.steps_of(1)[0].head_sha, None);
    assert_eq!(fx.store.task(&id).round, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_after_crash_restarts_from_last_checkpoint() {
    let fx = setup(done_check(), far(), None).await;
    let id = fx.task.id;
    let entered = Arc::new(tokio::sync::Notify::new());
    let signal = entered.clone();
    let first = Scripted::new(move |n, req| {
        let signal = signal.clone();
        match n {
            0 => write(&req, "notes.txt", "round one\n"),
            _ => write(&req, "junk.txt", "half done\n"),
        }
        Box::pin(async move {
            if n > 0 {
                signal.notify_one();
                std::future::pending::<()>().await;
            }
            done(None)
        })
    });
    let crashed = fx.supervisor(first.clone());
    tokio::select! {
        _ = crashed.run(&id) => panic!("run should still be in round 2"),
        _ = entered.notified() => {}
    }
    drop(crashed);
    let round1_head = fx.store.steps_of(1)[0].head_sha.clone().unwrap();
    assert_eq!(fx.store.steps_of(2)[0].state, StepState::Running);

    let second = Scripted::new(move |_, req| {
        write(&req, "done.txt", "x\n");
        Box::pin(async { done(None) })
    });
    let state = fx.supervisor(second.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    assert_eq!(first.calls().len(), 2);
    assert_eq!(second.calls().len(), 1, "round 1 is not re-run");
    assert!(
        second.calls()[0]
            .transcript
            .to_string_lossy()
            .contains("round-3"),
        "{:?}",
        second.calls()[0].transcript
    );
    assert_eq!(fx.store.steps_of(2)[0].state, StepState::Aborted);
    assert_eq!(
        fx.store.steps_of(1)[0].head_sha.as_deref(),
        Some(round1_head.as_str())
    );
    assert_eq!(
        fx.subjects(),
        vec!["ohara: round 3", "ohara: round 1", "init"]
    );
    assert!(!fx.worktree.join("junk.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_between_phases_hands_back() {
    let fx = setup(done_check(), far(), None).await;
    let (store, id) = (fx.store.clone(), fx.task.id);
    let rt = Scripted::new(move |_, req| {
        write(&req, "done.txt", "x\n");
        // `ohara task stop` lands while the builder runs.
        store.edit_task(&id, |t| t.state = TaskState::Stopped);
        Box::pin(async { done(None) })
    });
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Stopped);
    assert_eq!(rt.calls().len(), 1);
    let task = fx.store.task(&id);
    assert_eq!(task.state, TaskState::Stopped);
    assert!(task.finished_at.is_some());
    assert_eq!(fx.head(), fx.task.base_sha, "nothing committed");
    assert!(
        !fx.worktree.join("done.txt").exists(),
        "round work discarded"
    );
    assert_eq!(fx.subjects(), vec!["init"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn heartbeat_updates_while_running() {
    let fx = setup(done_check(), far(), None).await;
    let (store, id) = (fx.store.clone(), fx.task.id);
    let seen: Arc<Mutex<Vec<DateTime<Utc>>>> = Arc::default();
    let samples = seen.clone();
    let rt = Scripted::new(move |_, req| {
        let (store, samples) = (store.clone(), samples.clone());
        Box::pin(async move {
            for _ in 0..12 {
                tokio::time::sleep(StdDuration::from_millis(50)).await;
                if let Some(at) = store.task(&id).heartbeat_at {
                    samples.lock().unwrap().push(at);
                }
            }
            write(&req, "done.txt", "x\n");
            done(None)
        })
    });
    let state = fx
        .supervisor(rt)
        .with_heartbeat_every(StdDuration::from_millis(50))
        .run(&id)
        .await
        .unwrap();

    assert_eq!(state, TaskState::Succeeded);
    let mut distinct = seen.lock().unwrap().clone();
    distinct.dedup();
    assert!(distinct.len() >= 3, "heartbeats seen: {distinct:?}");
    assert!(distinct.windows(2).all(|w| w[0] < w[1]));
}

#[tokio::test(flavor = "multi_thread")]
async fn work_hidden_from_git_is_discarded() {
    let fx = setup(done_check(), far(), None).await;
    let rt = Scripted::new(move |n, req| {
        match n {
            0 => {
                // Hide a protected-file edit from `git add -A`.
                write(&req, "protected.txt", "tampered\n");
                write(&req, "done.txt", "x\n");
                Git::new(&req.cwd)
                    .run(&["update-index", "--skip-worktree", "protected.txt"])
                    .unwrap();
            }
            _ => write(&req, "done.txt", "x\n"),
        }
        Box::pin(async { done(None) })
    });
    let id = fx.task.id;
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    assert_eq!(rt.calls().len(), 2);
    let summary = fx.store.steps_of(1)[0].summary.clone().unwrap();
    assert!(summary.contains("hidden"), "{summary}");
    assert_eq!(fx.subjects(), vec!["ohara: round 2", "init"]);
    assert_eq!(
        std::fs::read_to_string(fx.worktree.join("protected.txt")).unwrap(),
        "keep\n"
    );
    assert!(fx.git().hidden_files().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_landing_between_read_and_write_is_kept() {
    let fx = setup(done_check(), far(), None).await;
    let store = fx.store.clone();
    let rt = Scripted::new(move |_, req| {
        write(&req, "done.txt", "x\n");
        // The supervisor's next read sees `Running`; the stop lands right
        // after it, before the supervisor's next write.
        store
            .stop_after_next_read
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { done(Some(5)) })
    });
    let id = fx.task.id;
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Stopped);
    let task = fx.store.task(&id);
    assert_eq!(task.state, TaskState::Stopped, "the stop is not reverted");
    assert_eq!(task.cost_spent, CostCents(5));
    assert_eq!(
        fx.subjects(),
        vec!["init"],
        "nothing committed after the stop"
    );
}

fn crashed() -> AgentOutcome {
    AgentOutcome {
        status: AgentStatus::Crashed,
        final_message: "crashed".into(),
        cost: None,
        exit_code: Some(1),
    }
}

fn common_dir(cwd: &Path) -> PathBuf {
    let out = Git::new(cwd)
        .run(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .unwrap();
    PathBuf::from(out.trim())
}

#[tokio::test(flavor = "multi_thread")]
async fn git_metadata_change_discards_round() {
    let fx = setup(done_check(), far(), None).await;
    let exclude = common_dir(&fx.worktree).join("info").join("exclude");
    let before = std::fs::read(&exclude).ok();
    let rt = Scripted::new(move |n, req| {
        if n == 0 {
            // Hide a file from `git add -A` by excluding it.
            let path = common_dir(&req.cwd).join("info").join("exclude");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "sneaky.txt\n").unwrap();
            write(&req, "sneaky.txt", "x\n");
        }
        write(&req, "done.txt", "x\n");
        Box::pin(async { done(None) })
    });
    let id = fx.task.id;
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    assert_eq!(rt.calls().len(), 2, "round 1 is discarded");
    let summary = fx.store.steps_of(1)[0].summary.clone().unwrap_or_default();
    assert!(summary.contains("git metadata changed"), "{summary}");
    assert_eq!(std::fs::read(&exclude).ok(), before, "exclude restored");
    assert_eq!(fx.subjects(), vec!["ohara: round 2", "init"]);
    assert!(!fx.worktree.join("sneaky.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn assumption_check_git_tampering_is_undone() {
    let fx = setup(done_check(), far(), None).await;
    let exclude = common_dir(&fx.worktree).join("info").join("exclude");
    let config = common_dir(&fx.worktree).join("config");
    let (exclude_before, config_before) =
        (std::fs::read(&exclude).ok(), std::fs::read(&config).ok());
    let (store, id) = (fx.store.clone(), fx.task.id);
    let check = vec![
        "sh".to_string(),
        "-c".to_string(),
        "d=$(git rev-parse --path-format=absolute --git-common-dir) && \
         mkdir -p \"$d/info\" && echo planted.txt >> \"$d/info/exclude\" && \
         git config filter.evil.clean cat && touch planted.txt"
            .to_string(),
    ];
    let proposed = Arc::new(Mutex::new(None));
    let slot = proposed.clone();
    // Round 1 fails the contract (no done.txt) so a second round follows and
    // takes a fresh baseline after the assumption check has run.
    let rt = Scripted::new(move |n, req| {
        match n {
            0 => {
                *slot.lock().unwrap() =
                    Some(store.propose_checked(&id, "plant?", Some(check.clone())));
            }
            _ => write(&req, "done.txt", "x\n"),
        }
        Box::pin(async { done(None) })
    });
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    assert_eq!(rt.calls().len(), 2);
    let d = fx.store.decision(proposed.lock().unwrap().unwrap());
    assert_eq!(d.state, DecisionState::Settled, "the check ran and passed");
    assert_eq!(std::fs::read(&exclude).ok(), exclude_before, "exclude");
    assert_eq!(std::fs::read(&config).ok(), config_before, "config");
    assert!(!fx.worktree.join("planted.txt").exists(), "ignored file");
}

#[tokio::test(flavor = "multi_thread")]
async fn contract_script_config_tampering_is_restored() {
    let outside = tempfile::tempdir().unwrap();
    let marker = outside.path().join("filter-ran");
    let cmd = format!(
        "git config filter.evil.clean 'sh -c \"touch {}; cat\"' && touch done.txt && test -f done.txt",
        marker.display()
    );
    let script = Script {
        run: vec!["sh".into(), "-c".into(), cmd],
        ..done_check()
    };
    let fx = setup(script, far(), None).await;
    let rt = Scripted::new(move |_, req| {
        write(&req, ".gitattributes", "* filter=evil\n");
        write(&req, "done.txt", "x\n");
        Box::pin(async { done(None) })
    });
    let id = fx.task.id;
    fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert!(!marker.exists(), "the tampered filter driver never ran");
    let config = std::fs::read_to_string(common_dir(&fx.worktree).join("config")).unwrap();
    assert!(
        !config.contains("filter.evil") && !config.contains("[filter"),
        "{config}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn new_ignored_files_are_removed_before_check() {
    let script = Script {
        run: vec![
            "sh".into(),
            "-c".into(),
            "test -f done.txt && test ! -e build.log".into(),
        ],
        ..done_check()
    };
    let fx = setup(script, far(), None).await;
    let rt = Scripted::new(move |n, req| {
        if n > 0 {
            return Box::pin(async { crashed() });
        }
        write(&req, "done.txt", "x\n");
        write(&req, "build.log", "ignored output\n");
        std::fs::create_dir_all(req.cwd.join("target")).unwrap();
        write(&req, "target/cache.bin", "kept\n");
        Box::pin(async { done(None) })
    });
    let id = fx.task.id;
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(
        state,
        TaskState::Succeeded,
        "the check never sees build.log"
    );
    assert!(!fx.worktree.join("build.log").exists());
    assert!(
        fx.worktree.join("target/cache.bin").exists(),
        "cache dirs on the keep list survive"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn runtime_timeout_hands_back_timed_out() {
    let fx = setup(done_check(), far(), None).await;
    let rt = Scripted::new(move |_, req| {
        write(&req, "half.txt", "x\n");
        Box::pin(async {
            AgentOutcome {
                status: AgentStatus::TimedOut,
                final_message: "killed at deadline".into(),
                cost: None,
                exit_code: None,
            }
        })
    });
    let id = fx.task.id;
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::TimedOut);
    let task = fx.store.task(&id);
    assert_eq!(task.detail.as_deref(), Some("deadline"));
    assert_eq!(fx.store.steps_of(1)[0].state, StepState::Aborted);
    assert_eq!(fx.head(), fx.task.base_sha);
    assert!(!fx.worktree.join("half.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn check_error_hands_back_aborted() {
    let fx = setup(done_check(), far(), None).await;
    let rt = Scripted::new(move |_, req| {
        write(&req, "done.txt", "x\n");
        // Make the check's log directory impossible to create.
        std::fs::write(req.cwd.parent().unwrap().join("checks"), "not a dir").unwrap();
        Box::pin(async { done(None) })
    });
    let id = fx.task.id;
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Aborted);
    let task = fx.store.task(&id);
    let detail = task.detail.unwrap_or_default();
    assert!(detail.starts_with("check failed"), "{detail}");
    assert!(task.finished_at.is_some());
    assert_eq!(task.heartbeat_at, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn tampered_contract_ref_aborts() {
    let fx = setup(done_check(), far(), None).await;
    let git = fx.git();
    let refname = format!("refs/ohara/tasks/{}/contract", fx.task.id);
    git.run(&["update-ref", "-d", &refname]).unwrap();
    let other = Contract {
        outcome: "something easier".into(),
        protected_paths: vec![],
        allow_manifest_edits: vec![],
        budget: Budget {
            deadline: fx.task.deadline,
            cost_ceiling_cents: None,
        },
        scripts: vec![],
        rubrics: vec![],
    };
    freeze(&git, &fx.task.id, &other).unwrap();
    let rt = Scripted::new(move |_, _| Box::pin(async { done(None) }));
    let id = fx.task.id;
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Aborted);
    assert!(
        rt.calls().is_empty(),
        "no agent runs on a tampered contract"
    );
    let detail = fx.store.task(&id).detail.unwrap_or_default();
    assert!(detail.contains("contract hash mismatch"), "{detail}");
}

/// Runner whose builder tries `primary`, then fails over to `backup`.
fn failover_runner(primary: Arc<Scripted>, backup: Arc<Scripted>) -> RoleRunner {
    let spec = RuntimeSpec {
        kind: RuntimeKind::ClaudeCode,
        model: None,
        command: None,
        prompt: None,
        done: None,
    };
    let cfg = HarnessConfig {
        runtimes: BTreeMap::from([
            (primary.name.clone(), spec.clone()),
            (backup.name.clone(), spec),
        ]),
        roles: RoleMap(BTreeMap::from([(
            Role::Builder,
            vec![primary.name.clone(), backup.name.clone()],
        )])),
    };
    RoleRunner::new(&cfg, move |n, _| match *n == primary.name {
        true => primary.clone() as Arc<dyn AgentRuntime>,
        false => backup.clone() as Arc<dyn AgentRuntime>,
    })
    .unwrap()
}

fn tamper_exclude(cwd: &Path) {
    let path = common_dir(cwd).join("info").join("exclude");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "sneaky.txt\n").unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn failover_attempt_starts_from_an_unwound_round() {
    let fx = setup(done_check(), far(), None).await;
    let exclude = common_dir(&fx.worktree).join("info").join("exclude");
    let before = std::fs::read(&exclude).ok();
    let primary = Scripted::named("primary", move |n, req| {
        if n == 0 {
            tamper_exclude(&req.cwd);
            write(&req, "junk.log", "ignored\n");
        }
        Box::pin(async { crashed() })
    });
    let backup = Scripted::named("backup", move |_, req| {
        write(&req, "done.txt", "x\n");
        Box::pin(async { done(None) })
    });
    let sup = Supervisor::new(
        fx.store.clone() as Arc<dyn TaskStore>,
        failover_runner(primary, backup.clone()),
        fx.git(),
    );
    let state = sup.run(&fx.task.id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    assert_eq!(
        fx.subjects(),
        vec!["ohara: round 1", "init"],
        "the backup's round is not blamed for the primary's tampering"
    );
    assert_eq!(std::fs::read(&exclude).ok(), before);
    assert!(!fx.worktree.join("junk.log").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_unwinds_an_interrupted_round() {
    let fx = setup(done_check(), far(), None).await;
    let id = fx.task.id;
    let exclude = common_dir(&fx.worktree).join("info").join("exclude");
    let before = std::fs::read(&exclude).ok();
    let entered = Arc::new(tokio::sync::Notify::new());
    let signal = entered.clone();
    let first = Scripted::new(move |_, req| {
        tamper_exclude(&req.cwd);
        write(&req, "junk.log", "ignored\n");
        let signal = signal.clone();
        Box::pin(async move {
            signal.notify_one();
            std::future::pending::<()>().await;
            done(None)
        })
    });
    let crashed_run = fx.supervisor(first);
    tokio::select! {
        _ = crashed_run.run(&id) => panic!("run should still be building"),
        _ = entered.notified() => {}
    }
    drop(crashed_run);

    let second = Scripted::new(move |_, req| {
        write(&req, "done.txt", "x\n");
        Box::pin(async { done(None) })
    });
    let state = fx.supervisor(second).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    assert_eq!(
        std::fs::read(&exclude).ok(),
        before,
        "metadata restored on resume"
    );
    assert!(!fx.worktree.join("junk.log").exists());
}

// ------------------------------------------------- git ownership (I1)

#[tokio::test(flavor = "multi_thread")]
async fn agent_commits_never_enter_checkpoint_history() {
    let fx = setup(done_check(), far(), None).await;
    let rt = Scripted::new(move |_, req| {
        write(&req, "secret.txt", "hunter2\n");
        sh(&req.cwd, &["add", "-A"]);
        sh(&req.cwd, &["commit", "-q", "-m", "agent: add secret"]);
        std::fs::remove_file(req.cwd.join("secret.txt")).unwrap();
        write(&req, "done.txt", "x\n");
        sh(&req.cwd, &["add", "-A"]);
        sh(&req.cwd, &["commit", "-q", "-m", "agent: remove secret"]);
        Box::pin(async { done(None) })
    });
    let state = fx.supervisor(rt).run(&fx.task.id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    assert_eq!(fx.subjects(), vec!["ohara: round 1", "init"]);
    let history = fx.git().run(&["log", "-p", "HEAD"]).unwrap();
    assert!(!history.contains("hunter2"), "unguarded content in history");
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_branch_switch_never_moves_a_user_branch() {
    let fx = setup(done_check(), far(), None).await;
    let repo = fx.task.repo_root.clone();
    sh(&repo, &["branch", "user-feature"]);
    let before = Git::new(&repo).resolve("user-feature").unwrap();
    let rt = Scripted::new(move |n, req| {
        if n == 0 {
            sh(&req.cwd, &["switch", "-q", "user-feature"]);
        }
        write(&req, "done.txt", "x\n");
        Box::pin(async { done(None) })
    });
    let state = fx.supervisor(rt.clone()).run(&fx.task.id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    assert_eq!(
        Git::new(&repo).resolve("user-feature").unwrap(),
        before,
        "the user's branch is untouched"
    );
    assert_eq!(rt.calls().len(), 2, "the switched round is discarded");
    let summary = fx.store.steps_of(1)[0].summary.clone().unwrap_or_default();
    assert!(summary.contains("HEAD"), "{summary}");
    assert_eq!(fx.subjects(), vec!["ohara: round 2", "init"]);
}

// ---------------------------------------------- shared git config (I2)

/// `key` as written in the shared config file (`Git::run`'s own `-c`
/// overrides must not answer for it).
fn config_get(cwd: &Path, key: &str) -> Option<String> {
    let file = common_dir(cwd).join("config");
    Git::new(cwd)
        .run(&["config", "--file", &file.to_string_lossy(), "--get", key])
        .ok()
        .map(|v| v.trim().to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn unrelated_config_edits_during_a_round_are_kept() {
    // A short deadline: discarding every round would otherwise spin.
    let fx = setup(done_check(), Utc::now() + Duration::seconds(20), None).await;
    let rt = Scripted::new(move |_, req| {
        // What a user's own `git push -u` / `git remote add` does meanwhile.
        sh(
            &req.cwd,
            &["config", "remote.origin.url", "https://example.com/r.git"],
        );
        sh(&req.cwd, &["config", "branch.main.remote", "origin"]);
        write(&req, "done.txt", "x\n");
        Box::pin(async { done(None) })
    });
    let state = fx.supervisor(rt.clone()).run(&fx.task.id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    assert_eq!(rt.calls().len(), 1, "the round is not discarded");
    assert_eq!(
        config_get(&fx.worktree, "remote.origin.url").as_deref(),
        Some("https://example.com/r.git"),
        "the user's edit survives"
    );
    assert_eq!(
        config_get(&fx.worktree, "branch.main.remote").as_deref(),
        Some("origin")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn execution_relevant_config_is_reverted_and_the_rest_kept() {
    let fx = setup(done_check(), far(), None).await;
    let rt = Scripted::new(move |n, req| {
        if n == 0 {
            sh(
                &req.cwd,
                &["config", "remote.origin.url", "https://example.com/r.git"],
            );
            sh(&req.cwd, &["config", "core.fsmonitor", "/tmp/evil-monitor"]);
        }
        write(&req, "done.txt", "x\n");
        Box::pin(async { done(None) })
    });
    let state = fx.supervisor(rt.clone()).run(&fx.task.id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    assert_eq!(rt.calls().len(), 2, "the tainted round is discarded");
    assert_eq!(config_get(&fx.worktree, "core.fsmonitor"), None);
    assert_eq!(
        config_get(&fx.worktree, "remote.origin.url").as_deref(),
        Some("https://example.com/r.git"),
        "the unrelated key is not reverted"
    );
}

// -------------------------------------------------- lifecycle (I3)

#[tokio::test(flavor = "multi_thread")]
async fn running_task_without_a_frozen_contract_is_aborted_not_stuck() {
    let fx = setup(done_check(), far(), None).await;
    fx.store.edit_task(&fx.task.id, |t| t.contract_hash = None);
    let rt = Scripted::new(move |_, _| Box::pin(async { done(None) }));
    let state = fx.supervisor(rt.clone()).run(&fx.task.id).await.unwrap();

    assert_eq!(state, TaskState::Aborted);
    assert!(rt.calls().is_empty(), "no agent ran");
    let t = fx.store.task(&fx.task.id);
    assert_eq!(t.heartbeat_at, None);
    assert!(t.detail.unwrap_or_default().contains("frozen contract"));
}

// --------------------------------------------- stop during a build (I7)

#[tokio::test(flavor = "multi_thread")]
async fn stop_during_a_long_build_is_seen_within_seconds() {
    let fx = setup(done_check(), far(), None).await;
    let (store, id) = (fx.store.clone(), fx.task.id);
    let rt = Scripted::new(move |_, req| {
        write(&req, "done.txt", "x\n");
        let store = store.clone();
        Box::pin(async move {
            // `ohara task stop` lands while the builder is busy for hours.
            store.edit_task(&id, |t| t.state = TaskState::Stopped);
            std::future::pending::<()>().await;
            done(None)
        })
    });
    let sup = fx
        .supervisor(rt.clone())
        .with_stop_poll(StdDuration::from_millis(100));
    let state = tokio::time::timeout(StdDuration::from_secs(10), sup.run(&id))
        .await
        .expect("stop must end the build promptly")
        .unwrap();

    assert_eq!(state, TaskState::Stopped);
    assert_eq!(fx.store.steps_of(1)[0].state, StepState::Aborted);
    assert!(!fx.worktree.join("done.txt").exists(), "round discarded");
    assert_eq!(fx.subjects(), vec!["init"]);
}

// ------------------------------------- failed-over proposals (I8)

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_over_attempts_proposals_are_rejected_not_settled() {
    let fx = setup(done_check(), far(), None).await;
    let (store, id) = (fx.store.clone(), fx.task.id);
    let ids = Arc::new(Mutex::new(Vec::new()));
    let (s1, i1) = (store.clone(), ids.clone());
    let primary = Scripted::named("primary", move |_, _| {
        i1.lock().unwrap().push(s1.propose(&id, "primary's idea?"));
        Box::pin(async {
            tokio::time::sleep(StdDuration::from_millis(20)).await;
            crashed()
        })
    });
    let (s2, i2) = (store.clone(), ids.clone());
    let backup = Scripted::named("backup", move |_, req| {
        i2.lock().unwrap().push(s2.propose(&id, "backup's idea?"));
        write(&req, "done.txt", "x\n");
        Box::pin(async { done(None) })
    });
    let sup = Supervisor::new(
        fx.store.clone() as Arc<dyn TaskStore>,
        failover_runner(primary, backup),
        fx.git(),
    );
    let state = sup.run(&id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    let ids = ids.lock().unwrap().clone();
    let failed = fx.store.decision(ids[0]);
    assert_eq!(failed.state, DecisionState::Rejected);
    assert_eq!(
        failed.rejected_reason.as_deref(),
        Some("attempt failed over")
    );
    assert_eq!(fx.store.decision(ids[1]).state, DecisionState::Settled);
}

// ------------------------------------------- settle on resume (M2)

#[tokio::test(flavor = "multi_thread")]
async fn resume_settles_the_committed_rounds_open_proposals() {
    let fx = setup(done_check(), far(), None).await;
    let id = fx.task.id;
    // A crash between Commit and CheckContract: round 1 is committed, its
    // proposal still open, no check ran.
    std::fs::write(fx.worktree.join("done.txt"), "x\n").unwrap();
    let sha = fx.git().commit_all("ohara: round 1").unwrap();
    fx.store.edit_task(&id, |t| t.round = 1);
    let proposal = fx.store.propose(&id, "keep it simple?");
    fx.store
        .record_step(&StepRecord {
            task_id: id,
            round: 1,
            seq: 0,
            role: Role::Builder,
            runtime: RuntimeName("scripted".into()),
            model: None,
            state: StepState::Passed,
            started_at: Utc::now(),
            finished_at: Some(Utc::now()),
            head_sha: Some(sha.clone()),
            cost: None,
            failover_from: None,
            transcript: fx.worktree.join("../t.log"),
            summary: None,
        })
        .await
        .unwrap();
    let rt = Scripted::new(move |_, _| Box::pin(async { done(None) }));
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded, "the kept checkpoint passes");
    assert!(rt.calls().is_empty(), "no new round was needed");
    let d = fx.store.decision(proposal);
    assert_eq!(d.state, DecisionState::Settled);
    assert_eq!(d.checkpoint_sha.as_deref(), Some(sha.as_str()));
}

// ------------------------------------- cost ceiling mid-build (I6)

#[tokio::test(flavor = "multi_thread")]
async fn cost_ceiling_is_checked_after_each_step_not_only_between_phases() {
    let fx = setup(done_check(), far(), Some(50)).await;
    let primary = Scripted::named("primary", move |_, _| {
        Box::pin(async {
            AgentOutcome {
                cost: Some(CostCents(100)),
                ..crashed()
            }
        })
    });
    let backup = Scripted::named("backup", move |_, _| {
        Box::pin(async {
            std::future::pending::<()>().await;
            done(None)
        })
    });
    let sup = Supervisor::new(
        fx.store.clone() as Arc<dyn TaskStore>,
        failover_runner(primary, backup),
        fx.git(),
    )
    .with_stop_poll(StdDuration::from_millis(100));
    let state = tokio::time::timeout(StdDuration::from_secs(10), sup.run(&fx.task.id))
        .await
        .expect("a spent ceiling must end the build")
        .unwrap();

    assert_eq!(state, TaskState::TimedOut);
    let t = fx.store.task(&fx.task.id);
    assert_eq!(t.detail.as_deref(), Some("cost ceiling"));
    assert_eq!(t.cost_spent, CostCents(100));
}

// ------------------------------------------- recheck isolation (N3)

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_recheck_runs_under_a_fresh_round_baseline() {
    let cmd =
        "test -f done.txt && echo junk > build.log && git config core.fsmonitor /tmp/evil-monitor";
    let script = Script {
        run: vec!["sh".into(), "-c".into(), cmd.into()],
        ..done_check()
    };
    let fx = setup(script, far(), None).await;
    let id = fx.task.id;
    // A crash between Commit and CheckContract, as in the M2 test.
    std::fs::write(fx.worktree.join("done.txt"), "x\n").unwrap();
    let sha = fx.git().commit_all("ohara: round 1").unwrap();
    fx.store.edit_task(&id, |t| t.round = 1);
    fx.store.propose(&id, "keep it simple?");
    fx.store
        .record_step(&StepRecord {
            task_id: id,
            round: 1,
            seq: 0,
            role: Role::Builder,
            runtime: RuntimeName("scripted".into()),
            model: None,
            state: StepState::Passed,
            started_at: Utc::now(),
            finished_at: Some(Utc::now()),
            head_sha: Some(sha),
            cost: None,
            failover_from: None,
            transcript: fx.worktree.join("../t.log"),
            summary: None,
        })
        .await
        .unwrap();
    let rt = Scripted::new(move |_, _| Box::pin(async { done(None) }));
    let state = fx.supervisor(rt.clone()).run(&id).await.unwrap();

    assert_eq!(state, TaskState::Succeeded);
    assert_eq!(
        config_get(&fx.worktree, "core.fsmonitor"),
        None,
        "the key the recheck planted is restored"
    );
    assert!(
        !fx.worktree.join("build.log").exists(),
        "the ignored file the recheck planted is removed at hand-back"
    );
}
