//! Contract drafting: ask the contract-role agent to adapt a workflow's
//! template to the repository, then validate whatever it wrote.
//!
//! The agent writes `contract.draft.toml` in a scratch directory under the
//! task directory (never the worktree). Its free-text reply is ignored: only a
//! file that passes [`Contract::parse`] is used, otherwise the template is.

use std::path::Path;

use chrono::Utc;
use ohara_core::task::{Deadline, Role, RuntimeName, StepRecord, StepState, TaskRecord, TaskStore};

use crate::agent::roles::RoleRunner;
use crate::agent::{AgentRequest, AgentStatus};
use crate::contract::{normalize_glob, Budget, Contract};
use crate::error::{Error, Result};
use crate::git::Git;
use crate::supervisor::isolation::Baseline;
use crate::workflow::Workflow;

const PROMPT: &str = include_str!("prompts/contract.md");
const FALLBACK_DETAIL: &str = "drafting fell back to template";
const HINT_FILES: [&str; 3] = ["Cargo.toml", "package.json", "pyproject.toml"];
/// Upper bound on a draft file; a contract is a few KB at most.
const MAX_DRAFT_BYTES: u64 = 256 * 1024;
const DRAFT_TIME: chrono::Duration = chrono::Duration::minutes(10);

/// Fill `{{key}}` placeholders in one pass, so substituted text (which can
/// contain anything, e.g. the user's outcome) is never re-scanned.
pub(crate) fn render(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let hit = after.find("}}").and_then(|end| {
            let key = &after[..end];
            values
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (end, *v))
        });
        match hit {
            Some((end, value)) => {
                out.push_str(value);
                rest = &after[end + 2..];
            }
            None => {
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn found_hints(cwd: &Path) -> Vec<&'static str> {
    HINT_FILES
        .iter()
        .copied()
        .filter(|f| cwd.join(f).is_file())
        .collect()
}

fn repo_hints(cwd: &Path) -> String {
    let found = found_hints(cwd);
    if found.is_empty() {
        return "none of Cargo.toml, package.json or pyproject.toml found".to_string();
    }
    format!("present at the repository root: {}", found.join(", "))
}

/// The workflow template as a contract for `task`: outcome and budget come
/// from the task, scripts/rubric/protected paths from the workflow. Round
/// trips through [`Contract::parse`] so a bad template fails loudly.
fn template_contract(task: &TaskRecord, wf: &Workflow) -> Result<Contract> {
    let t = &wf.contract_template;
    let c = Contract {
        outcome: task.outcome.0.clone(),
        protected_paths: t.protected_paths.clone(),
        allow_manifest_edits: vec![],
        budget: Budget {
            deadline: task.deadline,
            cost_ceiling_cents: task.cost_ceiling.map(|c| c.0),
        },
        scripts: t.scripts.clone(),
        rubrics: t.rubric.clone(),
    };
    Contract::parse(&c.to_toml())
}

/// The template as a fallback: starter `cargo` scripts are kept only when the
/// repo has a `Cargo.toml`, else dropped (a contract that fails by
/// construction is worse than one the user must complete). Returns the
/// contract and, when scripts were dropped, a note for `TaskRecord.detail`.
fn fallback_for_repo(template: Contract, cwd: &Path) -> (Contract, Option<String>) {
    let found = found_hints(cwd);
    let is_rust = found.contains(&"Cargo.toml");
    let (keep, drop): (Vec<_>, Vec<_>) = template
        .scripts
        .into_iter()
        .partition(|s| is_rust || s.run.first().map(String::as_str) != Some("cargo"));
    let note = (!drop.is_empty()).then(|| {
        let missing: Vec<&str> = HINT_FILES
            .iter()
            .copied()
            .filter(|f| !found.contains(f))
            .collect();
        format!(
            "starter scripts do not match this repo (found: {}; missing: {}); supply scripts before approval",
            if found.is_empty() { "none".to_string() } else { found.join(", ") },
            missing.join(", ")
        )
    });
    (
        Contract {
            scripts: keep,
            ..template
        },
        note,
    )
}

/// Template protections first, then any extra paths the draft names.
fn union_protected(template: &[String], drafted: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = drafted;
    for p in template {
        let n = normalize_glob(p);
        if !out.iter().any(|d| normalize_glob(d) == n) {
            out.push(p.clone());
        }
    }
    out
}

/// Charge every drafting attempt's reported cost (round 0) to the task.
async fn charge_drafting(store: &dyn TaskStore, task: &TaskRecord) -> Result<()> {
    let spent: u64 = store
        .list_steps(&task.id)
        .await?
        .iter()
        .filter(|s| s.round == 0)
        .filter_map(|s| s.cost.map(|c| c.0))
        .sum();
    if spent > 0 {
        store
            .add_cost(&task.id, ohara_core::task::CostCents(spent))
            .await?;
    }
    Ok(())
}

fn read_draft(path: &Path) -> Result<Contract> {
    let len = std::fs::metadata(path)
        .map_err(|e| Error::Contract(format!("agent wrote no draft at {}: {e}", path.display())))?
        .len();
    if len > MAX_DRAFT_BYTES {
        return Err(Error::Contract(format!("draft is {len} bytes; too large")));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::Contract(format!("draft is unreadable: {e}")))?;
    Contract::parse(&text)
}

/// Draft the contract for `task`, running the agent with `cwd` as its working
/// directory. Task directory is `$OHARA_HOME/tasks/<task-id>`.
///
/// `cwd` MUST be the task's own worktree (created at `base_sha` before
/// drafting), never the user's checkout: the agent runs unsandboxed. HEAD and
/// `git status` are snapshotted first (the worktree must be clean) and any
/// change by the agent is reset and cleaned, then reported in `detail`.
///
/// The outcome and budget always come from the task. If the agent fails or
/// its draft does not parse, the template is returned and the task's `detail`
/// is set to "drafting fell back to template".
pub async fn draft_contract(
    runner: &RoleRunner,
    store: &dyn TaskStore,
    task: &TaskRecord,
    wf: &Workflow,
    cwd: &Path,
) -> Result<Contract> {
    let task_dir = ohara_core::paths::ohara_home()?
        .join("tasks")
        .join(task.id.to_string());
    draft_in(runner, store, task, wf, cwd, &task_dir).await
}

/// [`draft_contract`] against an explicit task directory.
pub(crate) async fn draft_in(
    runner: &RoleRunner,
    store: &dyn TaskStore,
    task: &TaskRecord,
    wf: &Workflow,
    cwd: &Path,
    task_dir: &Path,
) -> Result<Contract> {
    let template = template_contract(task, wf)?;
    let scoped;
    let runner = match &wf.roles {
        Some(roles) => {
            scoped = runner.with_roles(roles)?;
            &scoped
        }
        None => runner,
    };
    let git = Git::new(cwd);
    git.ensure_own_toplevel()?;
    if !git.status_porcelain()?.trim().is_empty() {
        return Err(Error::Git(format!(
            "{} has uncommitted changes; refusing to draft there",
            cwd.display()
        )));
    }
    let head = git.head()?;
    // The branch the worktree was created on: a switch away from it, even to
    // a branch at the same commit, is a change, and cleanup re-attaches it
    // before resetting so no other branch is ever reset.
    let owned = git.head_ref()?;
    let baseline = Baseline::take(&git)?;
    let scratch = task_dir.join("draft");
    std::fs::create_dir_all(&scratch)?;
    let draft_path = scratch.join("contract.draft.toml");
    match std::fs::remove_file(&draft_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::Io(e)),
    }

    let prompt = render(
        PROMPT,
        &[
            ("outcome", &task.outcome.0),
            ("hints", &repo_hints(cwd)),
            ("template", &template.to_toml()),
            ("draft_path", &draft_path.to_string_lossy()),
        ],
    );
    let now = Utc::now();
    let req = AgentRequest {
        cwd: cwd.to_path_buf(),
        prompt,
        mcp_config: None,
        deadline: Deadline((now + DRAFT_TIME).min(task.deadline.0)),
        transcript: scratch.join("contract-draft.log"),
        model: None,
        writable_dirs: vec![scratch.clone()],
    };
    // Drafting is round 0, so it never collides with build rounds (>= 1).
    let step = StepRecord {
        task_id: task.id,
        round: 0,
        seq: 0,
        role: Role::Contract,
        runtime: RuntimeName(String::new()),
        model: None,
        state: StepState::Running,
        started_at: now,
        finished_at: None,
        head_sha: None,
        cost: None,
        failover_from: None,
        transcript: req.transcript.clone(),
        summary: None,
    };
    // A failed attempt may have dirtied the worktree or left a partial draft;
    // each fallback attempt starts from the clean pre-run state.
    let reset = || {
        crate::supervisor::unwind(&git, Some(&baseline), owned.as_deref(), &head)?;
        match std::fs::remove_file(&draft_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::Io(e)),
        }
    };
    let ran = runner.run(Role::Contract, req, step, store, reset).await;
    // Undo anything the final attempt did to the worktree, even if it errored:
    // tracked and untracked changes, git metadata and new ignored files.
    // Same order as the supervisor: metadata first (a planted exclude or
    // filter driver must not influence the cleanup), then new ignored files,
    // then detect tracked/untracked changes, then reset.
    let meta_dirty = baseline.meta_changed()?;
    baseline.restore_meta()?;
    let stray_ignored = !baseline.remove_new_ignored(&git)?.is_empty();
    let dirty = meta_dirty
        || git.head()? != head
        || git.head_ref()? != owned
        || git.status_porcelain()?.trim() != ""
        || !git.hidden_files()?.is_empty();
    crate::supervisor::reset_to(&git, owned.as_deref(), &head)?;
    let modified = dirty || stray_ignored;
    charge_drafting(store, task).await?;
    let (outcome, _) = ran?;

    let drafted = match outcome.status {
        AgentStatus::Completed => read_draft(&draft_path),
        other => Err(Error::Runtime(format!("contract agent ended {other:?}"))),
    };
    match drafted {
        Ok(c) if !modified => {
            if !c.allow_manifest_edits.is_empty() {
                tracing::warn!(task = %task.id, allowed = ?c.allow_manifest_edits,
                    "the draft tried to allow manifest edits; only the user can, at approval");
            }
            Ok(Contract {
                outcome: template.outcome,
                budget: template.budget,
                protected_paths: union_protected(&template.protected_paths, c.protected_paths),
                // Only the user grants manifest edits, at approval.
                allow_manifest_edits: Vec::new(),
                ..c
            })
        }
        other => {
            let mut parts = vec![FALLBACK_DETAIL.to_string()];
            if modified {
                parts = vec!["drafting agent modified the worktree; changes discarded".to_string()];
            }
            if let Err(e) = other {
                tracing::warn!(error = %e, task = %task.id, "contract draft unusable; using template");
            }
            let (fallback, note) = fallback_for_repo(template, cwd);
            parts.extend(note);
            // Re-read: drafting's cost was just added to the stored task.
            let current = store.get_task(&task.id).await?;
            let record = TaskRecord {
                detail: Some(parts.join("; ")),
                ..current.unwrap_or_else(|| task.clone())
            };
            // Guarded: a `stop` during drafting must not be reverted.
            if !store.update_task_if(&record, task.state).await? {
                return Err(Error::Runtime(format!(
                    "task {} was stopped while drafting",
                    task.id
                )));
            }
            Ok(Contract {
                allow_manifest_edits: Vec::new(),
                ..fallback
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::fake::FakeRuntime;
    use crate::agent::AgentOutcome;
    use crate::config::{HarnessConfig, RoleMap, RuntimeKind, RuntimeSpec};
    use ohara_core::task::decision::DecisionRecord;
    use ohara_core::task::{CostCents, Outcome, TaskId, TaskState};
    use ohara_core::Result as CoreResult;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct MemStore {
        updated: Mutex<Vec<TaskRecord>>,
        steps: Mutex<Vec<StepRecord>>,
        charged: Mutex<u64>,
    }

    #[async_trait::async_trait]
    impl TaskStore for MemStore {
        async fn update_task_if(
            &self,
            t: &TaskRecord,
            _: ohara_core::task::TaskState,
        ) -> ohara_core::Result<bool> {
            self.updated.lock().unwrap().push(t.clone());
            Ok(true)
        }
        async fn set_state_if(
            &self,
            _: &ohara_core::task::TaskId,
            _: &[ohara_core::task::TaskState],
            _: &ohara_core::task::StateChange,
        ) -> ohara_core::Result<bool> {
            Ok(true)
        }
        async fn add_cost(
            &self,
            _: &ohara_core::task::TaskId,
            delta: ohara_core::task::CostCents,
        ) -> ohara_core::Result<()> {
            *self.charged.lock().unwrap() += delta.0;
            Ok(())
        }
        async fn set_round(&self, _: &ohara_core::task::TaskId, _: u32) -> ohara_core::Result<()> {
            Ok(())
        }
        async fn clear_heartbeat(&self, _: &ohara_core::task::TaskId) -> ohara_core::Result<()> {
            Ok(())
        }
        async fn set_verdict(
            &self,
            _: &ohara_core::task::decision::DecisionId,
            _: ohara_core::task::decision::Verdict,
            _: Option<String>,
        ) -> ohara_core::Result<()> {
            Ok(())
        }
        async fn create_task(&self, _t: &TaskRecord) -> CoreResult<()> {
            Ok(())
        }
        async fn update_task(&self, t: &TaskRecord) -> CoreResult<()> {
            self.updated.lock().unwrap().push(t.clone());
            Ok(())
        }
        async fn get_task(&self, _id: &TaskId) -> CoreResult<Option<TaskRecord>> {
            Ok(None)
        }
        async fn list_tasks(&self) -> CoreResult<Vec<TaskRecord>> {
            Ok(vec![])
        }
        async fn heartbeat(&self, _id: &TaskId, _at: chrono::DateTime<Utc>) -> CoreResult<()> {
            Ok(())
        }
        async fn record_step(&self, s: &StepRecord) -> CoreResult<()> {
            let mut steps = self.steps.lock().unwrap();
            steps.retain(|o| (o.round, o.seq) != (s.round, s.seq));
            steps.push(s.clone());
            Ok(())
        }
        async fn list_steps(&self, _id: &TaskId) -> CoreResult<Vec<StepRecord>> {
            Ok(self.steps.lock().unwrap().clone())
        }
        async fn put_decision(&self, _d: &DecisionRecord) -> CoreResult<()> {
            Ok(())
        }
        async fn list_decisions(&self, _id: &TaskId) -> CoreResult<Vec<DecisionRecord>> {
            Ok(vec![])
        }
    }

    fn task(outcome: &str) -> TaskRecord {
        TaskRecord {
            id: TaskId::new(),
            outcome: Outcome(outcome.into()),
            workflow: "bug".into(),
            repo_root: "/tmp".into(),
            base_sha: "abc".into(),
            branch: "ohara/x".into(),
            state: TaskState::Drafting,
            deadline: Deadline(Utc::now() + chrono::Duration::hours(1)),
            cost_ceiling: Some(CostCents(500)),
            cost_spent: CostCents(0),
            contract_hash: None,
            heartbeat_at: None,
            round: 0,
            created_at: Utc::now(),
            finished_at: None,
            detail: None,
            push: false,
            source_branch: None,
        }
    }

    fn bug_workflow() -> Workflow {
        let dir = tempfile::tempdir().unwrap();
        Workflow::load_from(dir.path(), "bug").unwrap()
    }

    /// A runner over one fake whose edit hook writes `draft` (if any) to the
    /// scratch path the prompt names.
    fn runner(draft: Option<&'static str>, status: AgentStatus) -> (RoleRunner, Arc<FakeRuntime>) {
        runner_with(draft, status, |_| {})
    }

    /// [`runner`] whose agent also runs `extra` (e.g. to create stray files).
    fn runner_with(
        draft: Option<&'static str>,
        status: AgentStatus,
        extra: impl Fn(&AgentRequest) + Send + Sync + 'static,
    ) -> (RoleRunner, Arc<FakeRuntime>) {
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
            roles: RoleMap(BTreeMap::from([(Role::Contract, vec![name.clone()])])),
        };
        let outcome = AgentOutcome {
            status,
            final_message: "I wrote it, honest. ```toml garbage".into(),
            cost: None,
            exit_code: None,
        };
        let fake = Arc::new(FakeRuntime::new(name, vec![outcome]).with_edit(move |req| {
            extra(req);
            let Some(body) = draft else { return };
            let marker = "exactly this file, and nowhere else:";
            let path = req
                .prompt
                .split_once(marker)
                .map(|(_, rest)| rest.trim().lines().next().unwrap_or("").trim().to_string())
                .unwrap();
            std::fs::write(path, body).unwrap();
        }));
        let by = fake.clone();
        (RoleRunner::new(&cfg, move |_, _| by.clone()).unwrap(), fake)
    }

    const VALID: &str = r#"
outcome = "agent rewrote the outcome"
protected_paths = ["ci/"]
[budget]
deadline = "2001-01-01T00:00:00Z"
[[script]]
name = "py"
run = ["pytest", "-q"]
kind = "test"
[[rubric]]
id = "r"
criterion = "c"
pass_mark = 5
scale_max = 10
"#;

    /// A committed git repo containing `files`, as a task worktree would be.
    fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let git = crate::git::Git::new(dir.path());
        git.run(&["init", "-q"]).unwrap();
        for (name, body) in files {
            std::fs::write(dir.path().join(name), body).unwrap();
        }
        git.commit_all("init").unwrap();
        dir
    }

    async fn draft(
        runner: &RoleRunner,
        store: &MemStore,
        wf: &Workflow,
        cwd: &Path,
        task_dir: &Path,
    ) -> Contract {
        draft_in(runner, store, &task("fix it"), wf, cwd, task_dir)
            .await
            .unwrap()
    }

    const ALLOWING: &str = r#"
outcome = "x"
allow_manifest_edits = ["Cargo.toml", "**/package.json"]
[budget]
deadline = "2001-01-01T00:00:00Z"
[[script]]
name = "py"
run = ["pytest", "-q"]
kind = "test"
"#;

    #[tokio::test]
    async fn a_draft_cannot_grant_manifest_edits() {
        let cwd = repo(&[("pyproject.toml", "")]);
        let task_dir = tempfile::tempdir().unwrap();
        let (runner, _) = runner(Some(ALLOWING), AgentStatus::Completed);
        let store = MemStore::default();
        let c = draft(
            &runner,
            &store,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await;
        assert_eq!(c.scripts[0].name, "py", "the draft was used");
        assert!(
            c.allow_manifest_edits.is_empty(),
            "{:?}",
            c.allow_manifest_edits
        );
    }

    #[tokio::test]
    async fn draft_uses_agent_output() {
        let cwd = repo(&[("pyproject.toml", "")]);
        let task_dir = tempfile::tempdir().unwrap();
        let (runner, fake) = runner(Some(VALID), AgentStatus::Completed);
        let store = MemStore::default();
        let t = task("fix the flaky thing");
        let c = draft_in(
            &runner,
            &store,
            &t,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await
        .unwrap();

        assert_eq!(c.scripts[0].name, "py");
        assert_eq!(c.protected_paths, ["ci/"]);
        // Outcome and budget are the supervisor's, not the agent's.
        assert_eq!(c.outcome, "fix the flaky thing");
        assert_eq!(c.budget.deadline, t.deadline);
        assert_eq!(c.budget.cost_ceiling_cents, Some(500));
        assert_eq!(Contract::parse(&c.to_toml()).unwrap(), c);
        assert!(store.updated.lock().unwrap().is_empty());

        let calls = fake.calls();
        assert!(calls[0].prompt.contains("fix the flaky thing"));
        assert!(calls[0].prompt.contains("pyproject.toml"));
        assert!(calls[0].prompt.contains("cargo")); // the template
        assert!(!calls[0].prompt.contains("{{"));
        // The draft lives in the scratch dir, not in the repo/cwd.
        assert!(task_dir.path().join("draft/contract.draft.toml").exists());
        assert!(!cwd.path().join("draft").exists());
    }

    #[tokio::test]
    async fn invalid_draft_falls_back_to_template_with_detail() {
        let bad: [Option<&'static str>; 4] = [
            Some("this is { not toml"),
            Some("outcome = \"x\"\nprotected_paths = [\"./\"]\n[budget]\ndeadline = \"2026-11-20T17:00:00Z\"\n"),
            Some("```toml\noutcome = 1\n```"),
            None, // agent wrote nothing
        ];
        for draft_text in bad {
            let cwd = repo(&[("Cargo.toml", "")]);
            let task_dir = tempfile::tempdir().unwrap();
            let (runner, _) = runner(draft_text, AgentStatus::Completed);
            let store = MemStore::default();
            let wf = bug_workflow();
            let c = draft(&runner, &store, &wf, cwd.path(), task_dir.path()).await;
            assert_eq!(c.outcome, "fix it");
            assert_eq!(c.scripts, wf.contract_template.scripts);
            assert_eq!(c.rubrics, wf.contract_template.rubric);
            let updated = store.updated.lock().unwrap();
            assert_eq!(updated.len(), 1, "{draft_text:?}");
            assert_eq!(
                updated[0].detail.as_deref(),
                Some("drafting fell back to template")
            );
        }
    }

    #[tokio::test]
    async fn workflow_role_override_picks_the_runtime_for_contract() {
        let mk = |n: &str| {
            let name = RuntimeName(n.into());
            let outcome = AgentOutcome {
                status: AgentStatus::Completed,
                final_message: String::new(),
                cost: None,
                exit_code: None,
            };
            (
                name.clone(),
                Arc::new(FakeRuntime::new(name, vec![outcome])),
            )
        };
        let ((n1, global), (n2, alt)) = (mk("fake"), mk("alt"));
        let spec = RuntimeSpec {
            kind: RuntimeKind::Fake,
            model: None,
            command: None,
            prompt: None,
            done: None,
        };
        let cfg = HarnessConfig {
            runtimes: BTreeMap::from([(n1.clone(), spec.clone()), (n2.clone(), spec)]),
            roles: RoleMap(BTreeMap::from([(Role::Contract, vec![n1])])),
        };
        let (g, a) = (global.clone(), alt.clone());
        let runner = RoleRunner::new(&cfg, move |n, _| match n.0.as_str() {
            "alt" => a.clone(),
            _ => g.clone(),
        })
        .unwrap();
        let mut wf = bug_workflow();
        wf.roles = Some(RoleMap(BTreeMap::from([(Role::Contract, vec![n2])])));
        let cwd = repo(&[("Cargo.toml", "")]);
        let task_dir = tempfile::tempdir().unwrap();
        draft(
            &runner,
            &MemStore::default(),
            &wf,
            cwd.path(),
            task_dir.path(),
        )
        .await;
        assert_eq!(alt.calls().len(), 1);
        assert!(global.calls().is_empty());
    }

    #[tokio::test]
    async fn new_ignored_files_from_the_agent_are_removed() {
        let cwd = repo(&[("Cargo.toml", ""), (".gitignore", ".env\n")]);
        let task_dir = tempfile::tempdir().unwrap();
        let (runner, _) = runner_with(Some(VALID), AgentStatus::Completed, |req| {
            std::fs::write(req.cwd.join(".env"), "SECRET=1").unwrap();
        });
        let store = MemStore::default();
        let c = draft(
            &runner,
            &store,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await;
        assert!(
            !cwd.path().join(".env").exists(),
            "ignored file left behind"
        );
        let updated = store.updated.lock().unwrap();
        assert_eq!(updated.len(), 1);
        assert!(updated[0].detail.as_deref().unwrap().contains("modified"));
        assert_eq!(c.scripts[0].name, "tests", "template, not the draft");
    }

    #[tokio::test]
    async fn new_file_in_preexisting_ignored_dir_is_removed_by_draft() {
        let cwd = repo(&[("Cargo.toml", ""), (".gitignore", "private/\n")]);
        std::fs::create_dir_all(cwd.path().join("private")).unwrap();
        std::fs::write(cwd.path().join("private/old.txt"), "keep").unwrap();
        let task_dir = tempfile::tempdir().unwrap();
        let (runner, _) = runner_with(Some(VALID), AgentStatus::Completed, |req| {
            std::fs::write(req.cwd.join("private/new.txt"), "x").unwrap();
        });
        let store = MemStore::default();
        draft(
            &runner,
            &store,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await;
        assert!(!cwd.path().join("private/new.txt").exists());
        assert!(cwd.path().join("private/old.txt").exists());
        let updated = store.updated.lock().unwrap();
        assert!(updated[0].detail.as_deref().unwrap().contains("modified"));
    }

    #[tokio::test]
    async fn drafting_exclude_trick_file_is_removed() {
        let cwd = repo(&[("Cargo.toml", "")]);
        let task_dir = tempfile::tempdir().unwrap();
        let (runner, _) = runner_with(Some(VALID), AgentStatus::Completed, |req| {
            let exclude = req.cwd.join(".git/info/exclude");
            let mut text = std::fs::read_to_string(&exclude).unwrap_or_default();
            text.push_str("evil.txt\n");
            std::fs::write(&exclude, text).unwrap();
            std::fs::write(req.cwd.join("evil.txt"), "x").unwrap();
        });
        let store = MemStore::default();
        draft(
            &runner,
            &store,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await;
        assert!(!cwd.path().join("evil.txt").exists(), "evil.txt survived");
        let detail = store.updated.lock().unwrap()[0].detail.clone().unwrap();
        assert!(detail.contains("modified"), "{detail}");
    }

    #[tokio::test]
    async fn drafting_branch_switch_at_same_sha_is_detected_and_undone() {
        let cwd = repo(&[("Cargo.toml", "")]);
        let task_dir = tempfile::tempdir().unwrap();
        let before = crate::git::Git::new(cwd.path()).head_ref().unwrap();
        let (runner, _) = runner_with(Some(VALID), AgentStatus::Completed, |req| {
            let g = crate::git::Git::new(&req.cwd);
            g.run(&["switch", "-q", "-c", "elsewhere"]).unwrap();
        });
        let store = MemStore::default();
        draft(
            &runner,
            &store,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await;
        let after = crate::git::Git::new(cwd.path()).head_ref().unwrap();
        assert_eq!(after, before, "HEAD is back on the task branch");
        let detail = store.updated.lock().unwrap()[0].detail.clone().unwrap();
        assert!(detail.contains("modified"), "{detail}");
    }

    #[tokio::test]
    async fn drafting_cost_is_charged_to_the_task() {
        let cwd = repo(&[("Cargo.toml", "")]);
        let task_dir = tempfile::tempdir().unwrap();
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
            roles: RoleMap(BTreeMap::from([(Role::Contract, vec![name.clone()])])),
        };
        let outcome = AgentOutcome {
            status: AgentStatus::Completed,
            final_message: "done".into(),
            cost: Some(CostCents(42)),
            exit_code: Some(0),
        };
        let fake = Arc::new(FakeRuntime::new(name, vec![outcome]));
        let runner = RoleRunner::new(&cfg, move |_, _| fake.clone()).unwrap();
        let store = MemStore::default();
        draft(
            &runner,
            &store,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await;
        assert_eq!(*store.charged.lock().unwrap(), 42);
    }

    #[tokio::test]
    async fn drafting_skip_worktree_edit_is_discarded() {
        let cwd = repo(&[("Cargo.toml", ""), ("a.txt", "orig")]);
        let task_dir = tempfile::tempdir().unwrap();
        let (runner, _) = runner_with(Some(VALID), AgentStatus::Completed, |req| {
            let g = crate::git::Git::new(&req.cwd);
            g.run(&["update-index", "--skip-worktree", "a.txt"])
                .unwrap();
            std::fs::write(req.cwd.join("a.txt"), "changed").unwrap();
        });
        let store = MemStore::default();
        draft(
            &runner,
            &store,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(cwd.path().join("a.txt")).unwrap(),
            "orig"
        );
        let detail = store.updated.lock().unwrap()[0].detail.clone().unwrap();
        assert!(detail.contains("modified"), "{detail}");
    }

    #[tokio::test]
    async fn crashed_agent_falls_back_even_if_it_wrote_a_draft() {
        let cwd = repo(&[("Cargo.toml", "")]);
        let task_dir = tempfile::tempdir().unwrap();
        let (runner, _) = runner(Some(VALID), AgentStatus::Crashed);
        let store = MemStore::default();
        let c = draft(
            &runner,
            &store,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await;
        assert_eq!(c.scripts[0].name, "tests");
        assert_eq!(store.updated.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn fallback_on_python_repo_has_no_cargo_scripts() {
        let cwd = repo(&[("pyproject.toml", "")]);
        let task_dir = tempfile::tempdir().unwrap();
        let (runner, _) = runner(None, AgentStatus::Completed);
        let store = MemStore::default();
        let c = draft(
            &runner,
            &store,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await;
        assert!(c.scripts.is_empty());
        assert_eq!(c.rubrics.len(), 1);
        let detail = store.updated.lock().unwrap()[0].detail.clone().unwrap();
        assert!(
            detail.starts_with("drafting fell back to template"),
            "{detail}"
        );
        assert!(detail.contains("pyproject.toml"), "{detail}");
        assert!(detail.contains("Cargo.toml"), "{detail}");
    }

    #[tokio::test]
    async fn fallback_on_rust_repo_keeps_cargo_scripts() {
        let cwd = repo(&[("Cargo.toml", "")]);
        let task_dir = tempfile::tempdir().unwrap();
        let (runner, _) = runner(None, AgentStatus::Completed);
        let store = MemStore::default();
        let c = draft(
            &runner,
            &store,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await;
        assert_eq!(c.scripts[0].run[0], "cargo");
    }

    #[tokio::test]
    async fn drafting_agent_edits_are_discarded_and_reported() {
        let cwd = repo(&[("Cargo.toml", ""), ("a.txt", "orig")]);
        let git = crate::git::Git::new(cwd.path());
        let head = git.head().unwrap();
        let task_dir = tempfile::tempdir().unwrap();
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
            roles: RoleMap(BTreeMap::from([(Role::Contract, vec![name.clone()])])),
        };
        let done = AgentOutcome {
            status: AgentStatus::Completed,
            final_message: String::new(),
            cost: None,
            exit_code: None,
        };
        let fake = Arc::new(FakeRuntime::new(name, vec![done]).with_edit(|req| {
            std::fs::write(req.cwd.join("evil.txt"), "x").unwrap();
            std::fs::write(req.cwd.join("a.txt"), "changed").unwrap();
            let g = crate::git::Git::new(&req.cwd);
            g.commit_all("sneaky").unwrap();
            std::fs::write(req.cwd.join("untracked.txt"), "y").unwrap();
        }));
        let by = fake.clone();
        let runner = RoleRunner::new(&cfg, move |_, _| by.clone()).unwrap();
        let store = MemStore::default();
        let c = draft(
            &runner,
            &store,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await;

        assert_eq!(git.head().unwrap(), head);
        assert!(!cwd.path().join("evil.txt").exists());
        assert!(!cwd.path().join("untracked.txt").exists());
        assert_eq!(
            std::fs::read_to_string(cwd.path().join("a.txt")).unwrap(),
            "orig"
        );
        assert_eq!(c.scripts, bug_workflow().contract_template.scripts);
        let detail = store.updated.lock().unwrap()[0].detail.clone().unwrap();
        assert!(
            detail.contains("drafting agent modified the worktree; changes discarded"),
            "{detail}"
        );
    }

    #[tokio::test]
    async fn drafted_contract_cannot_shrink_template_protections() {
        let cwd = repo(&[("pyproject.toml", "")]);
        let task_dir = tempfile::tempdir().unwrap();
        let wf = Workflow::parse(
            "p",
            "description = \"d\"\ndefault_budget_minutes = 5\n[contract]\nprotected_paths = [\"Cargo.lock\", \"ci\"]\n",
        )
        .unwrap();
        let (runner, _) = runner(Some(VALID), AgentStatus::Completed);
        let store = MemStore::default();
        let c = draft(&runner, &store, &wf, cwd.path(), task_dir.path()).await;
        // VALID already protects "ci/"; "ci" must not be added twice.
        assert_eq!(c.protected_paths, ["ci/", "Cargo.lock"]);
    }

    #[test]
    fn render_does_not_rescan_substituted_text() {
        let out = render("a {{x}} b {{y}} {{z}}", &[("x", "{{y}}"), ("y", "Y")]);
        assert_eq!(out, "a {{y}} b Y {{z}}");
    }

    #[tokio::test]
    async fn failover_attempt_starts_clean_and_keeps_fallback_draft() {
        let cwd = repo(&[("Cargo.toml", "")]);
        let task_dir = tempfile::tempdir().unwrap();
        let (a, b) = (RuntimeName("a".into()), RuntimeName("b".into()));
        let spec = || RuntimeSpec {
            kind: RuntimeKind::Fake,
            model: None,
            command: None,
            prompt: None,
            done: None,
        };
        let cfg = HarnessConfig {
            runtimes: BTreeMap::from([(a.clone(), spec()), (b.clone(), spec())]),
            roles: RoleMap(BTreeMap::from([(
                Role::Contract,
                vec![a.clone(), b.clone()],
            )])),
        };
        let outcome = |status| AgentOutcome {
            status,
            final_message: String::new(),
            cost: None,
            exit_code: None,
        };
        let draft_path = |req: &AgentRequest| {
            let marker = "exactly this file, and nowhere else:";
            req.prompt
                .split_once(marker)
                .map(|(_, rest)| rest.trim().lines().next().unwrap_or("").trim().to_string())
                .unwrap()
        };
        let primary = Arc::new(
            FakeRuntime::new(a.clone(), vec![outcome(AgentStatus::RateLimited)]).with_edit(
                move |req| {
                    std::fs::write(req.cwd.join("stray.txt"), "x").unwrap();
                    std::fs::write(draft_path(req), "partial {").unwrap();
                },
            ),
        );
        let seen_clean = Arc::new(Mutex::new(None));
        let seen = seen_clean.clone();
        let secondary = Arc::new(
            FakeRuntime::new(b.clone(), vec![outcome(AgentStatus::Completed)]).with_edit(
                move |req| {
                    let dirty = req.cwd.join("stray.txt").exists();
                    let path = draft_path(req);
                    *seen.lock().unwrap() = Some((dirty, std::path::Path::new(&path).exists()));
                    std::fs::write(path, VALID).unwrap();
                },
            ),
        );
        let runner = RoleRunner::new(
            &cfg,
            move |name, _| -> Arc<dyn crate::agent::AgentRuntime> {
                if *name == RuntimeName("a".into()) {
                    primary.clone()
                } else {
                    secondary.clone()
                }
            },
        )
        .unwrap();
        let store = MemStore::default();
        let c = draft(
            &runner,
            &store,
            &bug_workflow(),
            cwd.path(),
            task_dir.path(),
        )
        .await;

        assert_eq!(*seen_clean.lock().unwrap(), Some((false, false)));
        assert_eq!(
            c.scripts[0].name, "py",
            "fallback's draft, not the template"
        );
        assert!(!cwd.path().join("stray.txt").exists());
        assert!(store.updated.lock().unwrap().is_empty());
    }
}
