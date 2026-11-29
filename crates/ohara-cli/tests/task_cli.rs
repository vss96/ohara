//! `ohara task` create / approve / list / show against a temp repo, a temp
//! `OHARA_HOME` and a scripted `FakeRuntime` (never a real agent CLI).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use chrono::{DateTime, Duration, Utc};
use clap::{Parser, Subcommand};
use ohara_cli::commands::task::approve::{approval_report, approve, load_frozen_contract};
use ohara_cli::commands::task::clock::{parse_cost, parse_duration, parse_until, Budget};
use ohara_cli::commands::task::create::{create, create_until, CreateOpts};
use ohara_cli::commands::task::review::{apply_json, regenerate_reports, review_interactive};
use ohara_cli::commands::task::supervise::{
    prepare_resume, stop, stop_and_hand_back, stop_message, supervise, supervise_until,
};
use ohara_cli::commands::task::view::{render_list, render_task};
use ohara_cli::commands::task::{
    create_flow, resolve_budget, Args as TaskArgs, Interrupted, TaskCmd,
};
use ohara_core::task::decision::DecisionRecord;
use ohara_core::task::{
    CostCents, RuntimeName, StateChange, StepRecord, TaskId, TaskRecord, TaskState, TaskStore,
};
use ohara_harness::agent::fake::FakeRuntime;
use ohara_harness::agent::roles::RoleRunner;
use ohara_harness::agent::{AgentOutcome, AgentStatus};
use ohara_harness::config::{HarnessConfig, RoleMap, RuntimeKind, RuntimeSpec};
use ohara_harness::contract::freeze::load_frozen;
use ohara_harness::git::Git;
use ohara_storage::harness::SqliteTaskStore;

/// `OHARA_HOME` is process-global; one test at a time.
fn env_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

struct Env {
    _home: tempfile::TempDir,
    repo: tempfile::TempDir,
    store: SqliteTaskStore,
    runner: RoleRunner,
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A fake that completes without writing a draft, so drafting falls back to
/// the workflow template.
fn runner() -> RoleRunner {
    let name = RuntimeName("fake".into());
    let spec = RuntimeSpec {
        kind: RuntimeKind::Fake,
        model: None,
        command: None,
        prompt: None,
        done: None,
    };
    let roles = [ohara_core::task::Role::Contract]
        .into_iter()
        .map(|r| (r, vec![name.clone()]))
        .collect();
    let cfg = HarnessConfig {
        runtimes: BTreeMap::from([(name.clone(), spec)]),
        roles: RoleMap(roles),
    };
    let outcome = AgentOutcome {
        status: AgentStatus::Completed,
        final_message: "done".into(),
        cost: None,
        exit_code: Some(0),
    };
    let fake = Arc::new(FakeRuntime::new(name, vec![outcome]));
    RoleRunner::new(&cfg, move |_, _| fake.clone()).unwrap()
}

async fn setup(rust_repo: bool) -> Env {
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("OHARA_HOME", home.path());
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    let marker = if rust_repo { "Cargo.toml" } else { "notes.txt" };
    std::fs::write(repo.path().join(marker), "x = 1\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "init"]);
    let store = SqliteTaskStore::open_default().await.unwrap();
    Env {
        _home: home,
        repo,
        store,
        runner: runner(),
    }
}

fn opts(env: &Env, budget: Budget) -> CreateOpts {
    CreateOpts {
        outcome: "add a retry helper".into(),
        budget,
        workflow: "feature".into(),
        repo: env.repo.path().to_path_buf(),
        push: false,
        max_cost: None,
    }
}

fn worktree_of(t: &TaskRecord) -> PathBuf {
    ohara_core::paths::ohara_home()
        .unwrap()
        .join("tasks")
        .join(t.id.to_string())
        .join("worktree")
}

#[tokio::test]
async fn detach_leaves_task_awaiting_approval() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        now,
    )
    .await
    .unwrap();
    assert_eq!(t.state, TaskState::AwaitingApproval);
    assert!(t.contract_hash.is_none());
    assert_eq!(
        t.branch,
        format!("ohara/{}", t.id.to_string().to_lowercase())
    );
    assert!(worktree_of(&t).join("Cargo.toml").is_file());
    let stored = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TaskState::AwaitingApproval);
    assert_eq!(
        stored.base_sha,
        Git::new(env.repo.path()).head().unwrap(),
        "worktree starts at the repo's HEAD"
    );
}

#[tokio::test]
async fn push_flag_is_persisted_on_the_task() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let mut o = opts(&env, Budget::For(Duration::hours(1)));
    o.push = true;
    let t = create(&env.store, &env.runner, o, Utc::now())
        .await
        .unwrap();
    let stored = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert!(stored.push);
}

fn parse_task(argv: &[&str]) -> Result<TaskArgs, clap::Error> {
    #[derive(Subcommand, Debug)]
    enum C {
        Task(TaskArgs),
    }
    #[derive(Parser, Debug)]
    struct W {
        #[command(subcommand)]
        c: C,
    }
    let mut full = vec!["ohara", "task"];
    full.extend_from_slice(argv);
    W::try_parse_from(full).map(|w| match w.c {
        C::Task(a) => a,
    })
}

#[tokio::test]
async fn detach_flow_prints_approve_hint_and_never_prompts() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let repo = env.repo.path().to_str().unwrap().to_string();
    let args = parse_task(&["do it", "--for", "1h", "--detach", "--repo", &repo]).unwrap();
    assert!(args.detach);
    let mut out = Vec::new();
    let mut ask = |_: &str| -> anyhow::Result<String> { panic!("detach must not prompt") };
    let t = create_flow(
        &env.store,
        &env.runner,
        args,
        Utc::now(),
        &mut out,
        &mut ask,
    )
    .await
    .unwrap();
    assert_eq!(t.state, TaskState::AwaitingApproval);
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains(&format!("ohara task approve {}", t.id)),
        "{text}"
    );
    assert!(text.contains("no sandbox"), "{text}");
    // Declining at the prompt also leaves it awaiting approval.
    let args = parse_task(&["do it", "--for", "1h", "--repo", &repo]).unwrap();
    let mut out = Vec::new();
    let mut ask = |_: &str| -> anyhow::Result<String> { Ok("n".into()) };
    let t2 = create_flow(
        &env.store,
        &env.runner,
        args,
        Utc::now(),
        &mut out,
        &mut ask,
    )
    .await
    .unwrap();
    assert_eq!(t2.state, TaskState::AwaitingApproval);
}

#[test]
fn clap_surface() {
    let list = parse_task(&["list"]).unwrap();
    assert!(list.outcome.is_none());
    assert!(matches!(list.command, Some(TaskCmd::List { .. })));
    let create = parse_task(&["ship it", "--until", "23:59"]).unwrap();
    assert_eq!(create.outcome.as_deref(), Some("ship it"));
    assert!(create.command.is_none());
    assert!(parse_task(&["x", "--for", "1h", "--until", "23:59"]).is_err());
    let stop = parse_task(&["stop", "01ARZ3NDEKTSV4RRFFQ69G5FAV"]).unwrap();
    assert!(matches!(stop.command, Some(TaskCmd::Stop { .. })));
    let resume = parse_task(&["resume", "01ARZ3NDEKTSV4RRFFQ69G5FAV"]).unwrap();
    assert!(matches!(resume.command, Some(TaskCmd::Resume { .. })));
    assert!(parse_task(&["stop"]).is_err(), "stop needs an id");
    let review = parse_task(&["review", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--json", "v.json"]).unwrap();
    assert!(matches!(
        review.command,
        Some(TaskCmd::Review { json: Some(_), .. })
    ));
    assert!(!create.push, "pushing is opt-in");
    assert!(parse_task(&["x", "--for", "1h", "--push"]).unwrap().push);
    let none = parse_task(&["x"]).unwrap();
    let err = resolve_budget(&none, Utc::now()).unwrap_err();
    assert!(err.to_string().contains("--for"), "{err}");
}

#[tokio::test]
async fn approve_refuses_pending_contract_changed_since_display() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        now,
    )
    .await
    .unwrap();
    let pending = pending_file(&t);
    let text = std::fs::read_to_string(&pending).unwrap();
    std::fs::write(
        &pending,
        text.replace("add a retry helper", "something else"),
    )
    .unwrap();
    let err = approve(&env.store, &t.id, now, None).await.unwrap_err();
    assert!(err.to_string().contains("changed since"), "{err}");
    let stored = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TaskState::AwaitingApproval);
    // Reviewing through --edit accepts the new text.
    let mut keep = |_: &Path| -> anyhow::Result<()> { Ok(()) };
    let run = approve(&env.store, &t.id, now, Some(&mut keep))
        .await
        .unwrap();
    assert_eq!(run.state, TaskState::Running);
}

#[tokio::test]
async fn approve_prints_frozen_contract_and_hash() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        now,
    )
    .await
    .unwrap();
    let run = approve(&env.store, &t.id, now, None).await.unwrap();
    let hash = run.contract_hash.unwrap();
    let (c, _) = load_frozen(&Git::new(worktree_of(&t)), &t.id, &hash).unwrap();
    let report = approval_report(&run, &c);
    assert!(report.contains(&c.to_toml()), "{report}");
    assert!(report.contains(&hash.to_string()), "{report}");
    assert!(report.contains("no sandbox"), "{report}");
    assert!(
        report.contains(&(now + Duration::hours(1)).to_rfc3339()[..19]),
        "{report}"
    );
}

/// Fails the first write that moves a task to Running.
struct Flaky<'a> {
    inner: &'a SqliteTaskStore,
    armed: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl TaskStore for Flaky<'_> {
    async fn create_task(&self, t: &TaskRecord) -> ohara_core::Result<()> {
        self.inner.create_task(t).await
    }
    async fn update_task(&self, t: &TaskRecord) -> ohara_core::Result<()> {
        let running = t.state == TaskState::Running;
        if running && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(ohara_core::OhraError::Storage("injected failure".into()));
        }
        self.inner.update_task(t).await
    }
    async fn get_task(&self, id: &TaskId) -> ohara_core::Result<Option<TaskRecord>> {
        self.inner.get_task(id).await
    }
    async fn list_tasks(&self) -> ohara_core::Result<Vec<TaskRecord>> {
        self.inner.list_tasks().await
    }
    async fn heartbeat(&self, id: &TaskId, at: DateTime<Utc>) -> ohara_core::Result<()> {
        self.inner.heartbeat(id, at).await
    }
    async fn record_step(&self, s: &StepRecord) -> ohara_core::Result<()> {
        self.inner.record_step(s).await
    }
    async fn list_steps(&self, id: &TaskId) -> ohara_core::Result<Vec<StepRecord>> {
        self.inner.list_steps(id).await
    }
    async fn put_decision(&self, d: &DecisionRecord) -> ohara_core::Result<()> {
        self.inner.put_decision(d).await
    }
    async fn list_decisions(&self, id: &TaskId) -> ohara_core::Result<Vec<DecisionRecord>> {
        self.inner.list_decisions(id).await
    }
    async fn set_state_if(
        &self,
        id: &TaskId,
        expected: &[TaskState],
        change: &StateChange,
    ) -> ohara_core::Result<bool> {
        let running = change.to == TaskState::Running;
        if running && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(ohara_core::OhraError::Storage("injected failure".into()));
        }
        self.inner.set_state_if(id, expected, change).await
    }
    async fn update_task_if(
        &self,
        t: &TaskRecord,
        expected: TaskState,
    ) -> ohara_core::Result<bool> {
        let running = t.state == TaskState::Running;
        if running && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(ohara_core::OhraError::Storage("injected failure".into()));
        }
        self.inner.update_task_if(t, expected).await
    }
    async fn add_cost(&self, id: &TaskId, delta: CostCents) -> ohara_core::Result<()> {
        self.inner.add_cost(id, delta).await
    }
    async fn set_round(&self, id: &TaskId, round: u32) -> ohara_core::Result<()> {
        self.inner.set_round(id, round).await
    }
    async fn clear_heartbeat(&self, id: &TaskId) -> ohara_core::Result<()> {
        self.inner.clear_heartbeat(id).await
    }
    async fn set_verdict(
        &self,
        id: &ohara_core::task::decision::DecisionId,
        verdict: ohara_core::task::decision::Verdict,
        note: Option<String>,
    ) -> ohara_core::Result<()> {
        self.inner.set_verdict(id, verdict, note).await
    }
}

fn pending_file(t: &TaskRecord) -> PathBuf {
    worktree_of(t).with_file_name("contract.pending.toml")
}

#[tokio::test]
async fn approve_recovers_after_freeze_succeeded_but_record_update_failed() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let t0 = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        t0,
    )
    .await
    .unwrap();
    let flaky = Flaky {
        inner: &env.store,
        armed: std::sync::atomic::AtomicBool::new(true),
    };
    assert!(approve(&flaky, &t.id, t0, None).await.is_err());
    let stuck = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(stuck.state, TaskState::AwaitingApproval);
    let run = approve(&flaky, &t.id, t0 + Duration::seconds(5), None)
        .await
        .unwrap();
    assert_eq!(run.state, TaskState::Running);
    assert_eq!(
        run.deadline.0,
        t0 + Duration::hours(1),
        "frozen deadline adopted"
    );
    let (c, h) = load_frozen(
        &Git::new(worktree_of(&t)),
        &t.id,
        &run.contract_hash.unwrap(),
    )
    .unwrap();
    assert_eq!(h, c.hash());

    // A different contract under the ref is not adopted.
    let t2 = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        t0,
    )
    .await
    .unwrap();
    let wt = Git::new(worktree_of(&t2));
    let other = ohara_harness::contract::Contract {
        outcome: "tampered".into(),
        ..c
    };
    ohara_harness::contract::freeze::freeze(&wt, &t2.id, &other).unwrap();
    let err = approve(&env.store, &t2.id, t0, None).await.unwrap_err();
    assert!(
        err.to_string()
            .contains(&format!("refs/ohara/tasks/{}/contract", t2.id)),
        "{err}"
    );
}

#[tokio::test]
async fn approve_rejects_an_expired_recovered_deadline() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let t0 = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::minutes(10))),
        t0,
    )
    .await
    .unwrap();
    let flaky = Flaky {
        inner: &env.store,
        armed: std::sync::atomic::AtomicBool::new(true),
    };
    assert!(approve(&flaky, &t.id, t0, None).await.is_err());
    let err = approve(&flaky, &t.id, t0 + Duration::minutes(20), None)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("already passed"), "{msg}");
    assert!(
        msg.contains(&format!("refs/ohara/tasks/{}/contract", t.id)),
        "{msg}"
    );
    let stored = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TaskState::AwaitingApproval);
}

#[tokio::test]
async fn approve_measures_the_for_budget_from_after_the_edit() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        now,
    )
    .await
    .unwrap();
    let mut slow = |_: &Path| -> anyhow::Result<()> {
        std::thread::sleep(std::time::Duration::from_millis(400));
        Ok(())
    };
    let run = approve(&env.store, &t.id, now, Some(&mut slow))
        .await
        .unwrap();
    let floor = now + Duration::milliseconds(400);
    assert!(run.heartbeat_at.unwrap() >= floor, "{:?}", run.heartbeat_at);
    assert!(
        run.deadline.0 >= floor + Duration::hours(1),
        "{:?}",
        run.deadline
    );
}

#[tokio::test]
async fn failed_create_removes_worktree_and_branch() {
    let _g = env_lock().lock().await;
    let mut env = setup(true).await;
    // A runner with no contract role makes drafting fail after the worktree exists.
    let cfg = HarnessConfig {
        runtimes: BTreeMap::new(),
        roles: RoleMap(BTreeMap::new()),
    };
    env.runner = RoleRunner::new(&cfg, |_, _| unreachable!()).unwrap();
    let err = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        Utc::now(),
    )
    .await;
    assert!(err.is_err());
    let git = Git::new(env.repo.path());
    let trees = git.run(&["worktree", "list", "--porcelain"]).unwrap();
    assert_eq!(trees.matches("worktree ").count(), 1, "{trees}");
    let branches = git.run(&["branch", "--list", "ohara/*"]).unwrap();
    assert!(branches.trim().is_empty(), "{branches}");
    let tasks = env.store.list_tasks().await.unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].state, TaskState::Aborted);
    assert!(!worktree_of(&tasks[0]).exists());
}

#[tokio::test]
async fn refuses_ohara_home_inside_the_repo() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    std::env::set_var("OHARA_HOME", env.repo.path().join(".ohara-home"));
    let err = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        Utc::now(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("OHARA_HOME"), "{err}");
}

#[tokio::test]
async fn approve_freezes_contract_and_sets_running() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        now,
    )
    .await
    .unwrap();
    let run = approve(&env.store, &t.id, now, None).await.unwrap();
    assert_eq!(run.state, TaskState::Running);
    let hash = run.contract_hash.expect("hash stored at approval");
    let (c, h) = load_frozen(&Git::new(worktree_of(&t)), &t.id, &hash).unwrap();
    assert_eq!(h, hash);
    assert_eq!(c.outcome, "add a retry helper");
    let again = approve(&env.store, &t.id, now, None).await;
    assert!(again.is_err(), "only awaiting tasks can be approved");
}

#[tokio::test]
async fn for_duration_counts_from_approval() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let t0 = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(2))),
        t0,
    )
    .await
    .unwrap();
    let approved_at = t0 + Duration::hours(3);
    let run = approve(&env.store, &t.id, approved_at, None).await.unwrap();
    assert_eq!(run.deadline.0, approved_at + Duration::hours(2));
    let (c, _) = load_frozen(
        &Git::new(worktree_of(&t)),
        &t.id,
        &run.contract_hash.unwrap(),
    )
    .unwrap();
    assert_eq!(c.budget.deadline.0, approved_at + Duration::hours(2));
}

#[tokio::test]
async fn until_in_past_is_error() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let err = parse_until("2001-01-01T00:00:00Z", Utc::now()).unwrap_err();
    assert!(err.to_string().contains("past"), "{err}");
    let past = Utc::now() - Duration::hours(1);
    let err = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::Until(past)),
        Utc::now(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("past"), "{err}");
    assert!(env.store.list_tasks().await.unwrap().is_empty());
    assert!(parse_duration("bogus").is_err());
    assert_eq!(parse_duration("1h30m").unwrap(), Duration::minutes(90));
    // Absolute deadlines pass through unchanged.
    let at: DateTime<Utc> = Utc::now() + Duration::hours(5);
    let b = parse_until(&at.to_rfc3339(), Utc::now()).unwrap();
    assert!(matches!(b, Budget::Until(d) if d.timestamp() == at.timestamp()));
}

#[tokio::test]
async fn list_shows_interrupted_for_stale_heartbeat() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        now - Duration::seconds(300),
    )
    .await
    .unwrap();
    approve(&env.store, &t.id, now - Duration::seconds(120), None)
        .await
        .unwrap();
    let tasks = env.store.list_tasks().await.unwrap();
    let listing = render_list(&tasks, now);
    assert!(listing.contains("interrupted"), "{listing}");
    assert!(render_task(&tasks[0], now, true, &[]).contains("interrupted"));
    let fresh = render_list(&tasks, now - Duration::seconds(100));
    assert!(fresh.contains("running") && !fresh.contains("interrupted"));
}

#[tokio::test]
async fn approve_refuses_empty_scripts_for_non_research() {
    let _g = env_lock().lock().await;
    let env = setup(false).await;
    let now = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        now,
    )
    .await
    .unwrap();
    let err = approve(&env.store, &t.id, now, None).await.unwrap_err();
    assert!(err.to_string().contains("scripts"), "{err}");
    let stored = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TaskState::AwaitingApproval);
}

#[tokio::test]
async fn edit_replaces_contract_and_reprompts_on_invalid() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        now,
    )
    .await
    .unwrap();
    let pending = ohara_core::paths::ohara_home()
        .unwrap()
        .join("tasks")
        .join(t.id.to_string())
        .join("contract.pending.toml");
    let original = std::fs::read_to_string(&pending).unwrap();
    let mut calls = 0;
    // First pass saves invalid TOML (the loop must re-open the editor), the
    // second saves a valid contract with a new outcome.
    let mut editor2 = |p: &Path| -> anyhow::Result<()> {
        calls += 1;
        let body = match calls {
            1 => "this is not toml [".to_string(),
            _ => original.replace("add a retry helper", "edited outcome"),
        };
        std::fs::write(p, body)?;
        Ok(())
    };
    let run = approve(&env.store, &t.id, now, Some(&mut editor2))
        .await
        .unwrap();
    let (c, _) = load_frozen(
        &Git::new(worktree_of(&t)),
        &t.id,
        &run.contract_hash.unwrap(),
    )
    .unwrap();
    assert_eq!(c.outcome, "edited outcome");
    assert_eq!(calls, 2);
}

async fn approved(env: &Env, at: DateTime<Utc>) -> TaskRecord {
    let t = create(
        &env.store,
        &env.runner,
        opts(env, Budget::For(Duration::hours(1))),
        at,
    )
    .await
    .unwrap();
    approve(&env.store, &t.id, at, None).await.unwrap()
}

#[tokio::test]
async fn stop_marks_task_stopped_and_refuses_finished_tasks() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let t = approved(&env, Utc::now()).await;
    let stopped = stop(&env.store, &t.id, Utc::now()).await.unwrap();
    assert_eq!(stopped.state, TaskState::Stopped);
    assert!(stopped.finished_at.is_some());
    let stored = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TaskState::Stopped);
    let err = stop(&env.store, &t.id, Utc::now()).await.unwrap_err();
    assert!(err.to_string().contains("already stopped"), "{err}");
}

#[tokio::test]
async fn resume_needs_an_interrupted_or_stopped_task() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = approved(&env, now).await;
    let err = prepare_resume(&env.store, &t.id, now).await.unwrap_err();
    assert!(err.to_string().contains("supervisor is alive"), "{err}");

    // Two minutes without a heartbeat: interrupted, so it resumes.
    let later = now + Duration::seconds(120);
    let resumed = prepare_resume(&env.store, &t.id, later).await.unwrap();
    assert_eq!(resumed.state, TaskState::Running);
    assert_eq!(resumed.heartbeat_at, Some(later));

    // Stopped, and its supervisor's heartbeat has gone stale.
    stop(&env.store, &t.id, later).await.unwrap();
    let much_later = later + Duration::seconds(120);
    let resumed = prepare_resume(&env.store, &t.id, much_later).await.unwrap();
    assert_eq!(resumed.state, TaskState::Running);
    assert_eq!(resumed.finished_at, None);

    // Past its deadline it still resumes: straight into hand-back.
    stop(&env.store, &t.id, much_later).await.unwrap();
    let past_deadline = resumed.deadline.0 + Duration::seconds(1);
    let resumed = prepare_resume(&env.store, &t.id, past_deadline)
        .await
        .unwrap();
    assert_eq!(resumed.state, TaskState::Running);
}

#[tokio::test]
async fn resumed_task_does_not_keep_interrupted_detail() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = approved(&env, now).await;
    let interrupted = StateChange {
        to: TaskState::Stopped,
        finished_at: Some(now),
        detail: Some("interrupted".to_string()),
        heartbeat_at: None,
    };
    assert!(env
        .store
        .set_state_if(&t.id, &[TaskState::Running], &interrupted)
        .await
        .unwrap());
    env.store.clear_heartbeat(&t.id).await.unwrap();
    prepare_resume(&env.store, &t.id, now).await.unwrap();
    let done = StateChange {
        to: TaskState::Succeeded,
        finished_at: Some(now),
        detail: None,
        heartbeat_at: None,
    };
    assert!(env
        .store
        .set_state_if(&t.id, &[TaskState::Running], &done)
        .await
        .unwrap());
    let stored = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert_ne!(stored.detail.as_deref(), Some("interrupted"));
}

#[tokio::test]
async fn supervising_a_stopped_task_hands_back_without_building() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let t = approved(&env, Utc::now()).await;
    stop(&env.store, &t.id, Utc::now()).await.unwrap();
    let store = Arc::new(SqliteTaskStore::open_default().await.unwrap());
    let mut out = Vec::new();
    // `runner()` scripts only the contract role: a build attempt would fail.
    let done = supervise(store, runner(), &t.id, &mut out).await.unwrap();
    assert_eq!(done.state, TaskState::Stopped);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("stopped"), "{text}");
    assert!(text.contains(&t.branch), "{text}");
}

#[tokio::test]
async fn resume_refused_while_previous_supervisor_heartbeats() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = approved(&env, now).await;
    // Stopped, but the old supervisor may still be inside a long Build.
    stop(&env.store, &t.id, now).await.unwrap();
    let err = prepare_resume(&env.store, &t.id, now + Duration::seconds(10))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("heartbeat"), "{err}");
    let stored = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TaskState::Stopped, "refusal changes nothing");

    // A supervisor that exited cleanly cleared its heartbeat: resume at once.
    env.store.clear_heartbeat(&t.id).await.unwrap();
    let resumed = prepare_resume(&env.store, &t.id, now + Duration::seconds(10))
        .await
        .unwrap();
    assert_eq!(resumed.state, TaskState::Running);
}

/// Builder that signals it started, then never returns.
struct Hang {
    name: RuntimeName,
    entered: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl ohara_harness::agent::AgentRuntime for Hang {
    fn name(&self) -> &RuntimeName {
        &self.name
    }
    async fn run(
        &self,
        _req: ohara_harness::agent::AgentRequest,
    ) -> ohara_harness::Result<AgentOutcome> {
        self.entered.notify_one();
        std::future::pending().await
    }
}

fn hanging_builder(entered: Arc<tokio::sync::Notify>) -> RoleRunner {
    hanging(ohara_core::task::Role::Builder, entered)
}

fn hanging(role: ohara_core::task::Role, entered: Arc<tokio::sync::Notify>) -> RoleRunner {
    let name = RuntimeName("hang".into());
    let spec = RuntimeSpec {
        kind: RuntimeKind::Fake,
        model: None,
        command: None,
        prompt: None,
        done: None,
    };
    let cfg = HarnessConfig {
        runtimes: BTreeMap::from([(name.clone(), spec)]),
        roles: RoleMap(BTreeMap::from([(role, vec![name.clone()])])),
    };
    let rt = Arc::new(Hang { name, entered });
    RoleRunner::new(&cfg, move |_, _| {
        rt.clone() as Arc<dyn ohara_harness::agent::AgentRuntime>
    })
    .unwrap()
}

#[tokio::test]
async fn malformed_workflow_is_an_error_and_leaves_the_task_stopped() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let t = approved(&env, Utc::now()).await;
    let file = ohara_core::paths::ohara_home()
        .unwrap()
        .join("workflows")
        .join("feature.toml");
    std::fs::write(&file, "this is [not valid toml").unwrap();
    let store = Arc::new(SqliteTaskStore::open_default().await.unwrap());
    let mut out = Vec::new();
    let err = supervise(store, runner(), &t.id, &mut out)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("workflow"), "{err:#}");
    let stored = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TaskState::Stopped, "not stuck as Running");
    assert_eq!(stored.heartbeat_at, None, "resumable once fixed");
    assert!(
        stored.detail.as_deref().unwrap_or("").contains("workflow"),
        "{:?}",
        stored.detail
    );
}

#[tokio::test]
async fn missing_workflow_falls_back_to_global_roles() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let t = approved(&env, Utc::now()).await;
    stop(&env.store, &t.id, Utc::now()).await.unwrap();
    let ghost = TaskRecord {
        workflow: "ghost".into(),
        ..env.store.get_task(&t.id).await.unwrap().unwrap()
    };
    env.store.update_task(&ghost).await.unwrap();
    let store = Arc::new(SqliteTaskStore::open_default().await.unwrap());
    let mut out = Vec::new();
    let done = supervise(store, runner(), &t.id, &mut out).await.unwrap();
    assert_eq!(done.state, TaskState::Stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_stops_the_foreground_supervisor() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let t = approved(&env, Utc::now()).await;
    let store = Arc::new(SqliteTaskStore::open_default().await.unwrap());
    let entered = Arc::new(tokio::sync::Notify::new());
    let cancel = {
        let entered = entered.clone();
        async move { entered.notified().await }
    };
    let mut out = Vec::new();
    let done = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        supervise_until(store, hanging_builder(entered), &t.id, &mut out, cancel),
    )
    .await
    .expect("cancel must end supervision")
    .unwrap();
    assert_eq!(done.state, TaskState::Stopped);
    let stored = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TaskState::Stopped);
    assert!(stored.finished_at.is_some());
    assert_eq!(stored.heartbeat_at, None, "resumable at once");
}

#[tokio::test]
async fn approve_takes_the_tighter_cost_ceiling_from_the_contract() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    for (record, contract, want) in [
        (None, 700, 700),
        (Some(300), 700, 300),
        (Some(900), 700, 700),
    ] {
        let t = create(
            &env.store,
            &env.runner,
            opts(&env, Budget::For(Duration::hours(1))),
            now,
        )
        .await
        .unwrap();
        let stored = TaskRecord {
            cost_ceiling: record.map(ohara_core::task::CostCents),
            ..t.clone()
        };
        env.store.update_task(&stored).await.unwrap();
        let pending = ohara_core::paths::ohara_home()
            .unwrap()
            .join("tasks")
            .join(t.id.to_string())
            .join("contract.pending.toml");
        let original = std::fs::read_to_string(&pending).unwrap();
        let mut editor = |p: &Path| -> anyhow::Result<()> {
            let body = original.replace(
                "[budget]\n",
                &format!("[budget]\ncost_ceiling_cents = {contract}\n"),
            );
            std::fs::write(p, body)?;
            Ok(())
        };
        let run = approve(&env.store, &t.id, now, Some(&mut editor))
            .await
            .unwrap();
        let ceiling = run.cost_ceiling.map(|c| c.0);
        assert_eq!(ceiling, Some(want), "record {record:?} contract {contract}");
        let reread = env.store.get_task(&t.id).await.unwrap().unwrap();
        assert_eq!(reread.cost_ceiling.map(|c| c.0), Some(want));
    }
}

/// `ohara task stop` for the only task in `state`, run from sync code
/// (an editor or a fake agent) as a separate process would.
fn stop_the_task_in(state: TaskState) {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async {
            let s = SqliteTaskStore::open_default().await.unwrap();
            let t = s
                .list_tasks()
                .await
                .unwrap()
                .into_iter()
                .find(|t| t.state == state)
                .expect("a task in that state");
            stop(&s, &t.id, Utc::now()).await.unwrap();
        })
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_during_approve_edit_is_kept() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        now,
    )
    .await
    .unwrap();
    let mut editor = |_: &Path| -> anyhow::Result<()> {
        stop_the_task_in(TaskState::AwaitingApproval);
        Ok(())
    };
    let err = approve(&env.store, &t.id, now, Some(&mut editor))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("stopped"), "{err}");
    let stored = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TaskState::Stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_during_drafting_is_kept() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let name = RuntimeName("fake".into());
    let spec = RuntimeSpec {
        kind: RuntimeKind::Fake,
        model: None,
        command: None,
        prompt: None,
        done: None,
    };
    let cfg = HarnessConfig {
        runtimes: BTreeMap::from([(name.clone(), spec)]),
        roles: RoleMap(BTreeMap::from([(
            ohara_core::task::Role::Contract,
            vec![name.clone()],
        )])),
    };
    let outcome = AgentOutcome {
        status: AgentStatus::Completed,
        final_message: "done".into(),
        cost: None,
        exit_code: Some(0),
    };
    let fake = Arc::new(
        FakeRuntime::new(name, vec![outcome]).with_edit(|_| stop_the_task_in(TaskState::Drafting)),
    );
    let runner = RoleRunner::new(&cfg, move |_, _| fake.clone()).unwrap();
    let err = create(
        &env.store,
        &runner,
        opts(&env, Budget::For(Duration::hours(1))),
        Utc::now(),
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("stopped"), "{err:#}");
    let tasks = env.store.list_tasks().await.unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].state, TaskState::Stopped);
}

#[test]
fn show_lists_increment_branches_when_the_working_branch_is_gone() {
    let t = task_for_view();
    let incs = vec![format!("{}/1", t.branch), format!("{}/2", t.branch)];
    let gone = render_task(&t, Utc::now(), false, &incs);
    assert!(
        !gone.contains(&format!("branch:    {}\n", t.branch)),
        "{gone}"
    );
    assert!(
        gone.contains(&format!("increments: {}, {}", incs[0], incs[1])),
        "{gone}"
    );
    let kept = render_task(&t, Utc::now(), true, &[]);
    assert!(
        kept.contains(&format!("branch:    {}\n", t.branch)),
        "{kept}"
    );
    let msg = ohara_cli::commands::task::view::branch_summary(&t, false, &incs);
    assert!(
        msg.contains(&incs[1]) && !msg.contains("is at its last checkpoint"),
        "{msg}"
    );
}

fn task_for_view() -> TaskRecord {
    TaskRecord {
        id: TaskId::new(),
        outcome: ohara_core::task::Outcome("o".into()),
        workflow: "feature".into(),
        repo_root: "/r".into(),
        base_sha: "b".into(),
        branch: "ohara/abc".into(),
        state: TaskState::Succeeded,
        deadline: ohara_core::task::Deadline(Utc::now()),
        cost_ceiling: None,
        cost_spent: ohara_core::task::CostCents(0),
        contract_hash: None,
        heartbeat_at: None,
        round: 1,
        created_at: Utc::now(),
        finished_at: None,
        detail: None,
        push: false,
        source_branch: None,
    }
}

mod review {
    use super::*;
    use ohara_core::task::decision::{CostIfWrong, DecisionId, DecisionState, Evidence, Verdict};

    fn decision(
        task: &TaskRecord,
        q: &str,
        cost: CostIfWrong,
        state: DecisionState,
    ) -> DecisionRecord {
        DecisionRecord {
            id: DecisionId::new(),
            task_id: task.id,
            round: 1,
            parent_ids: Vec::new(),
            question: q.into(),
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

    async fn task_with(env: &Env, ds: &[&DecisionRecord]) -> TaskRecord {
        let t = create(
            &env.store,
            &env.runner,
            opts(env, Budget::For(Duration::hours(1))),
            Utc::now(),
        )
        .await
        .unwrap();
        let mut done = t.clone();
        done.state = TaskState::Succeeded;
        done.finished_at = Some(Utc::now());
        env.store.update_task(&done).await.unwrap();
        for d in ds {
            let mut d = (*d).clone();
            d.task_id = t.id;
            env.store.put_decision(&d).await.unwrap();
        }
        t
    }

    async fn reload(env: &Env, t: &TaskRecord, d: &DecisionRecord) -> DecisionRecord {
        env.store
            .list_decisions(&t.id)
            .await
            .unwrap()
            .into_iter()
            .find(|x| x.id == d.id)
            .unwrap()
    }

    #[tokio::test]
    async fn review_json_applies_verdicts() {
        let _g = env_lock().lock().await;
        let env = setup(true).await;
        let t0 = TaskRecord::clone(
            &create(
                &env.store,
                &env.runner,
                opts(&env, Budget::For(Duration::hours(1))),
                Utc::now(),
            )
            .await
            .unwrap(),
        );
        let a = decision(&t0, "a?", CostIfWrong::High, DecisionState::Settled);
        let b = decision(&t0, "b?", CostIfWrong::Low, DecisionState::Settled);
        let t = task_with(&env, &[&a, &b]).await;
        let json = format!(
            r#"[{{"decision_id":"{}","verdict":"overturned","note":"wrong store"}},{{"decision_id":"{}","verdict":"upheld"}}]"#,
            a.id.0, b.id.0
        );
        let n = apply_json(&env.store, &t.id, &json).await.unwrap();
        assert_eq!(n, 2);
        let a2 = reload(&env, &t, &a).await;
        assert_eq!(a2.human_verdict, Some(Verdict::Overturned));
        assert_eq!(a2.verdict_note.as_deref(), Some("wrong store"));
        assert_eq!(
            reload(&env, &t, &b).await.human_verdict,
            Some(Verdict::Upheld)
        );
    }

    #[tokio::test]
    async fn review_json_rejects_unknown_ids_and_verdicts_without_writing() {
        let _g = env_lock().lock().await;
        let env = setup(true).await;
        let t0 = create(
            &env.store,
            &env.runner,
            opts(&env, Budget::For(Duration::hours(1))),
            Utc::now(),
        )
        .await
        .unwrap();
        let a = decision(&t0, "a?", CostIfWrong::High, DecisionState::Settled);
        let rejected = decision(&t0, "r?", CostIfWrong::Low, DecisionState::Rejected);
        let t = task_with(&env, &[&a, &rejected]).await;
        let good = format!(r#"{{"decision_id":"{}","verdict":"upheld"}}"#, a.id.0);
        for bad in [
            format!(
                r#"{{"decision_id":"{}","verdict":"upheld"}}"#,
                DecisionId::new().0
            ),
            format!(
                r#"{{"decision_id":"{}","verdict":"upheld"}}"#,
                rejected.id.0
            ),
            format!(r#"{{"decision_id":"{}","verdict":"maybe"}}"#, a.id.0),
            format!(
                r#"{{"decision_id":"{}","verdict":"upheld","extra":1}}"#,
                a.id.0
            ),
        ] {
            let err = apply_json(&env.store, &t.id, &format!("[{good},{bad}]")).await;
            assert!(err.is_err(), "{bad}");
        }
        assert_eq!(
            reload(&env, &t, &a).await.human_verdict,
            None,
            "all or nothing"
        );
    }

    #[tokio::test]
    async fn review_refuses_tasks_that_have_not_finished() {
        let _g = env_lock().lock().await;
        let env = setup(true).await;
        let t = create(
            &env.store,
            &env.runner,
            opts(&env, Budget::For(Duration::hours(1))),
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(t.state, TaskState::AwaitingApproval);
        let err = apply_json(&env.store, &t.id, "[]").await.unwrap_err();
        assert!(err.to_string().contains("not finished"), "{err}");
        let mut out = Vec::new();
        let mut ask = |_: &str| -> anyhow::Result<String> { Ok(String::new()) };
        assert!(review_interactive(&env.store, &t.id, &mut out, &mut ask)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn review_strips_terminal_escapes_from_agent_text() {
        let _g = env_lock().lock().await;
        let env = setup(true).await;
        let t0 = create(
            &env.store,
            &env.runner,
            opts(&env, Budget::For(Duration::hours(1))),
            Utc::now(),
        )
        .await
        .unwrap();
        let d = decision(
            &t0,
            "pick\u{1b}]0;owned\u{7}\nnext",
            CostIfWrong::High,
            DecisionState::Settled,
        );
        let t = task_with(&env, &[&d]).await;
        let mut out = Vec::new();
        let mut ask = |_: &str| -> anyhow::Result<String> { Ok(String::new()) };
        review_interactive(&env.store, &t.id, &mut out, &mut ask)
            .await
            .unwrap();
        let shown = String::from_utf8(out).unwrap();
        assert!(
            !shown.contains('\u{1b}') && !shown.contains('\u{7}'),
            "{shown:?}"
        );
    }

    #[tokio::test]
    async fn review_regenerates_the_reports_with_the_verdicts() {
        let _g = env_lock().lock().await;
        let env = setup(true).await;
        let t0 = create(
            &env.store,
            &env.runner,
            opts(&env, Budget::For(Duration::hours(1))),
            Utc::now(),
        )
        .await
        .unwrap();
        let a = decision(
            &t0,
            "which-store?",
            CostIfWrong::High,
            DecisionState::Settled,
        );
        let t = task_with(&env, &[&a]).await;
        let json = format!(
            r#"[{{"decision_id":"{}","verdict":"overturned","note":"nope"}}]"#,
            a.id.0
        );
        apply_json(&env.store, &t.id, &json).await.unwrap();
        regenerate_reports(&env.store, &t.id).await.unwrap();
        let dir = ohara_core::paths::ohara_home()
            .unwrap()
            .join("tasks")
            .join(t.id.to_string());
        let md = std::fs::read_to_string(dir.join("summary.md")).unwrap();
        assert!(
            md.contains("which-store") && md.contains("overturned"),
            "{md}"
        );
        let html = std::fs::read_to_string(dir.join("review.html")).unwrap();
        assert!(html.contains("which-store") && html.contains("overturned"));
    }

    #[tokio::test]
    async fn review_prompts_most_consequential_first() {
        let _g = env_lock().lock().await;
        let env = setup(true).await;
        let t0 = create(
            &env.store,
            &env.runner,
            opts(&env, Budget::For(Duration::hours(1))),
            Utc::now(),
        )
        .await
        .unwrap();
        let low = decision(&t0, "low-q", CostIfWrong::Low, DecisionState::Settled);
        let high = decision(&t0, "high-q", CostIfWrong::High, DecisionState::Settled);
        let t = task_with(&env, &[&low, &high]).await;
        let mut answers = vec!["o", "Why not", "s"].into_iter();
        let mut asked = Vec::new();
        let mut ask = |q: &str| -> anyhow::Result<String> {
            asked.push(q.to_string());
            Ok(answers.next().unwrap_or("").to_string())
        };
        let mut out = Vec::new();
        let n = review_interactive(&env.store, &t.id, &mut out, &mut ask)
            .await
            .unwrap();
        assert_eq!(n, 1);
        let shown = String::from_utf8(out).unwrap();
        assert!(
            shown.find("high-q").unwrap() < shown.find("low-q").unwrap(),
            "{shown}"
        );
        let h = reload(&env, &t, &high).await;
        assert_eq!(h.human_verdict, Some(Verdict::Overturned));
        assert_eq!(h.verdict_note.as_deref(), Some("Why not"));
        assert_eq!(reload(&env, &t, &low).await.human_verdict, None, "skipped");
    }
}

// ------------------------------------------------------ lifecycle (I3)

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_during_drafting_ends_the_task_and_removes_its_worktree() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let cancel = {
        let entered = entered.clone();
        async move { entered.notified().await }
    };
    let drafter = hanging(ohara_core::task::Role::Contract, entered);
    let ran = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        create_until(
            &env.store,
            &drafter,
            opts(&env, Budget::For(Duration::hours(1))),
            Utc::now(),
            cancel,
        ),
    )
    .await
    .expect("cancel must end drafting");
    let err = ran.unwrap_err();
    assert!(format!("{err:#}").contains("interrupted"), "{err:#}");
    let tasks = env.store.list_tasks().await.unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].state, TaskState::Aborted, "terminal, not Drafting");
    let detail = tasks[0].detail.clone().unwrap_or_default();
    assert!(detail.contains("interrupted"), "{detail}");
    assert!(!worktree_of(&tasks[0]).exists(), "worktree removed");
}

#[tokio::test]
async fn resume_refuses_a_task_that_was_never_approved() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        now,
    )
    .await
    .unwrap();
    stop(&env.store, &t.id, now).await.unwrap();
    let err = prepare_resume(&env.store, &t.id, now + Duration::seconds(120))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("never approved"), "{err}");
    let stored = env.store.get_task(&t.id).await.unwrap().unwrap();
    assert_eq!(stored.state, TaskState::Stopped, "left as it was");
}

// ------------------------------------------------------ lifecycle (I4)

#[tokio::test(flavor = "multi_thread")]
async fn interrupted_task_past_its_deadline_resumes_into_hand_back() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let long_ago = Utc::now() - Duration::hours(3);
    let t = approved(&env, long_ago).await;
    assert!(t.deadline.0 < Utc::now(), "the deadline has passed");
    let resumed = prepare_resume(&env.store, &t.id, Utc::now()).await.unwrap();
    assert_eq!(resumed.state, TaskState::Running);
    let store = Arc::new(SqliteTaskStore::open_default().await.unwrap());
    let mut out = Vec::new();
    let done = supervise(store, runner(), &t.id, &mut out).await.unwrap();
    assert_eq!(done.state, TaskState::TimedOut);
    assert_eq!(done.detail.as_deref(), Some("deadline"));
    assert_eq!(done.heartbeat_at, None);
}

#[test]
fn stop_message_says_whether_a_supervisor_will_hand_back() {
    let now = Utc::now();
    let base = task_for_view();
    let live = TaskRecord {
        state: TaskState::Running,
        heartbeat_at: Some(now),
        contract_hash: Some("ab".repeat(32).parse().unwrap()),
        ..base.clone()
    };
    assert!(stop_message(&live, now).contains("hands back"));
    let dead = TaskRecord {
        heartbeat_at: Some(now - Duration::minutes(10)),
        ..live.clone()
    };
    let msg = stop_message(&dead, now);
    assert!(msg.contains("handed back here"), "{msg}");
    assert!(!msg.contains("ohara task resume"), "{msg}");
    let draft = TaskRecord {
        state: TaskState::AwaitingApproval,
        contract_hash: None,
        heartbeat_at: None,
        ..base
    };
    assert!(stop_message(&draft, now).contains("never approved"));
}

// ------------------------------------------------------ lifecycle (I5)

#[tokio::test]
async fn resume_refuses_while_an_agent_group_still_runs() {
    use std::os::unix::process::CommandExt;
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = approved(&env, now).await;
    // A supervisor killed with SIGKILL left its agent running.
    let mut orphan = Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let logs = worktree_of(&t).with_file_name("transcripts");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("round-1-seq-0.log.pgid"), orphan.id().to_string()).unwrap();
    let err = prepare_resume(&env.store, &t.id, now + Duration::seconds(120)).await;
    let _ = orphan.kill();
    let _ = orphan.wait();
    let err = err.unwrap_err();
    assert!(err.to_string().contains("still running"), "{err}");
    let resumed = prepare_resume(&env.store, &t.id, now + Duration::seconds(120)).await;
    assert!(resumed.is_ok(), "{resumed:?}");
}

// ------------------------------------------------------- cost (I6)

#[test]
fn max_cost_takes_cents_or_dollars() {
    assert_eq!(parse_cost("500").unwrap(), CostCents(500));
    assert_eq!(parse_cost("$5").unwrap(), CostCents(500));
    assert_eq!(parse_cost("$5.25").unwrap(), CostCents(525));
    assert_eq!(parse_cost("$0.5").unwrap(), CostCents(50));
    for bad in ["0", "$0", "", "$", "5.5", "$1.234", "-3", "abc", "$1e3"] {
        assert!(parse_cost(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn max_cost_flag_sets_the_ceiling_and_config_supplies_a_default() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let home = ohara_core::paths::ohara_home().unwrap();
    std::fs::write(
        home.join("config.toml"),
        "[budget]\ncost_ceiling_cents = 900\n",
    )
    .unwrap();
    let mut out = Vec::new();
    let args = parse_task(&[
        "add a retry helper",
        "--for",
        "1h",
        "--detach",
        "--repo",
        env.repo.path().to_str().unwrap(),
        "--max-cost",
        "$2.50",
    ])
    .unwrap();
    let mut never = |_: &str| -> anyhow::Result<String> { panic!("no prompt") };
    let t = create_flow(
        &env.store,
        &env.runner,
        args,
        Utc::now(),
        &mut out,
        &mut never,
    )
    .await
    .unwrap();
    assert_eq!(t.cost_ceiling, Some(CostCents(250)));
    let pending = std::fs::read_to_string(pending_file(&t)).unwrap();
    assert!(pending.contains("cost_ceiling_cents = 250"), "{pending}");

    let args = parse_task(&[
        "add a retry helper",
        "--for",
        "1h",
        "--detach",
        "--repo",
        env.repo.path().to_str().unwrap(),
    ])
    .unwrap();
    let t = create_flow(
        &env.store,
        &env.runner,
        args,
        Utc::now(),
        &mut out,
        &mut never,
    )
    .await
    .unwrap();
    assert_eq!(t.cost_ceiling, Some(CostCents(900)), "config default");
}

// ------------------------------------------- script files (I9)

#[tokio::test]
async fn approve_protects_the_files_the_scripts_run() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    std::fs::write(env.repo.path().join("check.sh"), "exit 0\n").unwrap();
    git(env.repo.path(), &["add", "check.sh"]);
    git(env.repo.path(), &["commit", "-q", "-m", "check"]);
    let now = Utc::now();
    let t = create(
        &env.store,
        &env.runner,
        opts(&env, Budget::For(Duration::hours(1))),
        now,
    )
    .await
    .unwrap();
    let pending = pending_file(&t);
    let text = std::fs::read_to_string(&pending).unwrap();
    let mut c = ohara_harness::contract::Contract::parse(&text).unwrap();
    c.scripts[0].run = vec![
        "sh".into(),
        "-c".into(),
        "./check.sh && test -f out.txt".into(),
    ];
    std::fs::write(&pending, c.to_toml()).unwrap();
    std::fs::write(
        pending.with_file_name("contract.shown"),
        c.hash().to_string(),
    )
    .unwrap();
    let approved = approve(&env.store, &t.id, now, None).await.unwrap();
    let frozen = load_frozen_contract(&approved).await.unwrap();
    assert!(
        frozen.protected_paths.iter().any(|p| p == "check.sh"),
        "{:?}",
        frozen.protected_paths
    );
    assert!(!frozen.protected_paths.iter().any(|p| p == "out.txt"));
}

// ------------------------------------------- interrupted prompt (N1)

#[tokio::test]
async fn an_interrupted_approval_prompt_leaves_the_task_awaiting_approval() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let mut out = Vec::new();
    let args = parse_task(&[
        "add a retry helper",
        "--for",
        "1h",
        "--repo",
        env.repo.path().to_str().unwrap(),
    ])
    .unwrap();
    let mut interrupted = |_: &str| -> anyhow::Result<String> { Err(Interrupted.into()) };
    let err = create_flow(
        &env.store,
        &env.runner,
        args,
        Utc::now(),
        &mut out,
        &mut interrupted,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("ohara task approve"), "{err}");
    let tasks = env.store.list_tasks().await.unwrap();
    let t = tasks.last().unwrap();
    assert_eq!(t.state, TaskState::AwaitingApproval);
    let detail = t.detail.clone().unwrap_or_default();
    assert!(detail.contains("approval prompt interrupted"), "{detail}");
    let (budget, _) = ohara_cli::commands::task::clock::split_detail(Some(&detail));
    assert_eq!(
        budget,
        Some(Duration::hours(1)),
        "the --for budget survives"
    );
}

// ------------------------------------------- stop hands back (N2)

/// A runner whose contract and builder roles both use one fake with no
/// scripted outcomes, so every agent call is visible in its `calls()`.
fn watching_runner() -> (RoleRunner, Arc<FakeRuntime>) {
    let name = RuntimeName("watch".into());
    let spec = RuntimeSpec {
        kind: RuntimeKind::Fake,
        model: None,
        command: None,
        prompt: None,
        done: None,
    };
    let roles = [
        ohara_core::task::Role::Contract,
        ohara_core::task::Role::Builder,
    ]
    .into_iter()
    .map(|r| (r, vec![name.clone()]))
    .collect();
    let cfg = HarnessConfig {
        runtimes: BTreeMap::from([(name.clone(), spec)]),
        roles: RoleMap(roles),
    };
    let fake = Arc::new(FakeRuntime::new(name, vec![]));
    let handle = fake.clone();
    let runner = RoleRunner::new(&cfg, move |_, _| fake.clone()).unwrap();
    (runner, handle)
}

#[tokio::test]
async fn stop_with_no_supervisor_hands_back_without_running_an_agent() {
    let _g = env_lock().lock().await;
    let env = setup(true).await;
    let now = Utc::now();
    let t = approved(&env, now).await;
    // Two minutes without a heartbeat: nobody supervises it.
    let later = now + Duration::seconds(120);
    let (runner, fake) = watching_runner();
    let store = Arc::new(SqliteTaskStore::open_default().await.unwrap());
    let mut out = Vec::new();
    let done = stop_and_hand_back(store.clone(), runner, &t.id, later, &mut out)
        .await
        .unwrap();
    assert_eq!(done.state, TaskState::Stopped);
    assert!(fake.calls().is_empty(), "no agent may run");
    let dir = ohara_core::paths::ohara_home()
        .unwrap()
        .join("tasks")
        .join(t.id.to_string());
    assert!(
        dir.join("summary.md").exists(),
        "hand-back wrote its reports"
    );
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("handed back here"), "{text}");

    let (runner, _) = watching_runner();
    let err = stop_and_hand_back(store, runner, &t.id, later, &mut Vec::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already stopped"), "{err}");
}
