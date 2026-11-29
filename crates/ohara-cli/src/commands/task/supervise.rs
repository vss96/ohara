//! Running the supervisor in the foreground (`approve`, `resume`) and
//! `ohara task stop`.

use std::io::Write;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use ohara_core::task::{StateChange, TaskId, TaskRecord, TaskState, TaskStore};
use ohara_harness::agent::roles::RoleRunner;
use ohara_harness::git::Git;
use ohara_harness::supervisor::{Supervisor, HANDBACK_NOTE, SUMMARY};
use ohara_harness::workflow::Workflow;

use super::view::heartbeat_is_fresh;
use super::{task_dir, worktree_path};

async fn get(store: &dyn TaskStore, id: &TaskId) -> Result<TaskRecord> {
    store
        .get_task(id)
        .await?
        .with_context(|| format!("no task {id}"))
}

/// Resolves when the CLI is told to end: Ctrl-C (SIGINT), SIGTERM (`kill`)
/// or SIGHUP (the terminal closed). Callers then drop their work, which
/// kills the agent's process group, instead of dying with an orphaned agent
/// still editing the worktree. A signal that cannot be listened for is
/// skipped with a warning.
pub async fn shutdown() {
    use tokio::signal::unix::{signal, SignalKind};
    let listen = |kind: SignalKind, name: &'static str| async move {
        match signal(kind) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::warn!("cannot listen for {name}: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        _ = listen(SignalKind::interrupt(), "SIGINT") => {}
        _ = listen(SignalKind::terminate(), "SIGTERM") => {}
        _ = listen(SignalKind::hangup(), "SIGHUP") => {}
    }
}

/// Run the supervisor for `id` until it hands back, then report the result.
/// Ctrl-C, SIGTERM or SIGHUP stops the task (see [`supervise_until`]).
pub async fn supervise(
    store: Arc<dyn TaskStore>,
    runner: RoleRunner,
    id: &TaskId,
    out: &mut dyn Write,
) -> Result<TaskRecord> {
    supervise_until(store, runner, id, out, shutdown()).await
}

/// `runner` with the task's workflow role overrides applied. A workflow that
/// has since been deleted is skipped with a warning rather than blocking the
/// task; one that exists but cannot be parsed is an error, so a typo never
/// silently drops an override.
async fn apply_workflow_roles(
    store: &dyn TaskStore,
    runner: RoleRunner,
    id: &TaskId,
) -> Result<RoleRunner> {
    let task = store
        .get_task(id)
        .await?
        .with_context(|| format!("no task {id}"))?;
    let workflow = match Workflow::load(&task.workflow) {
        Ok(w) => w,
        Err(ohara_harness::Error::NotFound(e)) => {
            tracing::warn!(task = %id, error = %e, "workflow unavailable; using global roles");
            return Ok(runner);
        }
        Err(e) => return Err(e).with_context(|| format!("task {id}'s workflow")),
    };
    match &workflow.roles {
        Some(roles) => Ok(runner.with_roles(roles)?),
        None => Ok(runner),
    }
}

/// [`supervise`], ending early when `cancel` resolves: the supervisor is
/// dropped (its agent's process group is killed by the runner's drop guard)
/// and the task is marked `Stopped` with its heartbeat cleared, so
/// `ohara task resume` can pick it up at once.
pub async fn supervise_until(
    store: Arc<dyn TaskStore>,
    runner: RoleRunner,
    id: &TaskId,
    out: &mut dyn Write,
    cancel: impl std::future::Future<Output = ()>,
) -> Result<TaskRecord> {
    let git = Git::new(worktree_path(id)?);
    let runner = match apply_workflow_roles(&*store, runner, id).await {
        Ok(r) => r,
        Err(e) => {
            // The task is already Running with an approval heartbeat; with no
            // supervisor coming it would look interrupted. Stop it cleanly.
            let change = StateChange {
                to: TaskState::Stopped,
                finished_at: Some(Utc::now()),
                detail: Some(format!("workflow unusable: {e:#}")),
                heartbeat_at: None,
            };
            store
                .set_state_if(id, &[TaskState::Running], &change)
                .await?;
            store.clear_heartbeat(id).await?;
            return Err(e);
        }
    };
    writeln!(
        out,
        "task {id}: supervising (Ctrl-C or `ohara task stop {id}` to stop)"
    )?;
    let task = get(&*store, id).await?;
    let budget = match Workflow::load(&task.workflow) {
        Ok(w) => w.diff_budget_lines,
        Err(e) => {
            tracing::warn!(task = %id, error = %e, "workflow unavailable; one increment per run");
            0
        }
    };
    let supervisor = Supervisor::new(store.clone(), runner, git).with_diff_budget(budget);
    let finished = tokio::select! {
        ran = supervisor.run(id) => Some(ran),
        _ = cancel => None,
    };
    match finished {
        Some(ran) => {
            ran.with_context(|| format!("supervising task {id}"))?;
        }
        None => {
            let change = StateChange {
                to: TaskState::Stopped,
                finished_at: Some(Utc::now()),
                detail: Some("interrupted".to_string()),
                heartbeat_at: None,
            };
            store
                .set_state_if(id, &[TaskState::Running], &change)
                .await?;
            store.clear_heartbeat(id).await?;
            writeln!(
                out,
                "task {id}: interrupted; stopped (`ohara task stop {id}` hands back its last checkpoint)"
            )?;
        }
    }
    report(&*store, id, out).await
}

/// Print where task `id` ended up and what hand-back left for the user.
async fn report(store: &dyn TaskStore, id: &TaskId, out: &mut dyn Write) -> Result<TaskRecord> {
    let t = get(store, id).await?;
    let detail = t
        .detail
        .as_deref()
        .map(|d| format!(" ({d})"))
        .unwrap_or_default();
    let (working_exists, increments) = super::view::branch_state(&t);
    writeln!(
        out,
        "task {id} {}{detail}; {} (round {})",
        t.state.as_str(),
        super::view::branch_summary(&t, working_exists, &increments),
        t.round
    )?;
    // What hand-back published, and the commands left for the user.
    let note = task_dir(id)?.join(HANDBACK_NOTE);
    if let Ok(text) = std::fs::read_to_string(note) {
        write!(out, "{text}")?;
    }
    Ok(t)
}

/// `ohara task stop`: mark the task `Stopped`. A running supervisor sees it
/// between phases, discards the unfinished round and hands back.
pub async fn stop(store: &dyn TaskStore, id: &TaskId, now: DateTime<Utc>) -> Result<TaskRecord> {
    let change = StateChange {
        to: TaskState::Stopped,
        finished_at: Some(now),
        detail: None,
        heartbeat_at: None,
    };
    let stoppable = [
        TaskState::Running,
        TaskState::AwaitingApproval,
        TaskState::Drafting,
    ];
    if !store.set_state_if(id, &stoppable, &change).await? {
        let task = get(store, id).await?;
        bail!("task {id} is already {}", task.state.as_str());
    }
    get(store, id).await
}

/// What `ohara task stop` reports for `before`, the task as it was just
/// before it was stopped.
pub fn stop_message(before: &TaskRecord, now: DateTime<Utc>) -> String {
    let id = before.id;
    if before.contract_hash.is_none() {
        return format!(
            "task {id} stopped; it was never approved, so there is nothing to hand back"
        );
    }
    if before.state == TaskState::Running && heartbeat_is_fresh(before, now) {
        return format!(
            "task {id} stopped; its supervisor hands back at the last checkpoint once the current step ends (seconds while an agent works)"
        );
    }
    format!(
        "task {id} stopped; no supervisor was running it, so its last checkpoint was handed back here"
    )
}

/// `ohara task stop`: mark the task `Stopped` and make sure it is handed
/// back. A live supervisor (fresh heartbeat) hands back itself. When none
/// runs it (it died, or a Ctrl-C ended it before hand-back), the hand-back
/// happens here: the interrupted round is undone and the last checkpoint
/// delivered, with no new round and no agent. A `Stopped` task left in that
/// state (no `summary.md` yet) can be stopped again to retry.
pub async fn stop_and_hand_back(
    store: Arc<dyn TaskStore>,
    runner: RoleRunner,
    id: &TaskId,
    now: DateTime<Utc>,
    out: &mut dyn Write,
) -> Result<TaskRecord> {
    let before = get(&*store, id).await?;
    let handed_back = task_dir(id)?.join(SUMMARY).exists();
    let retry = before.state == TaskState::Stopped
        && before.contract_hash.is_some()
        && !handed_back
        && !heartbeat_is_fresh(&before, now);
    let t = match retry {
        true => before.clone(),
        false => stop(&*store, id, now).await?,
    };
    let supervised = before.state == TaskState::Running && heartbeat_is_fresh(&before, now);
    if t.contract_hash.is_none() || supervised {
        writeln!(out, "{}", stop_message(&before, now))?;
        return Ok(t);
    }
    // A supervisor killed outright may have left its agent running in the
    // worktree; handing back under it would race its edits.
    let groups = ohara_harness::agent::process::live_agent_groups(&task_dir(id)?);
    if let Some(pgid) = groups.first() {
        bail!(
            "task {id} stopped, but an agent process group from its dead supervisor is still running (pgid {pgid}); \
             kill it (kill -- -{pgid}), then run `ohara task stop {id}` again to hand back"
        );
    }
    let budget = Workflow::load(&t.workflow)
        .map(|w| w.diff_budget_lines)
        .unwrap_or_default();
    let git = Git::new(worktree_path(id)?);
    let supervisor = Supervisor::new(store.clone(), runner, git).with_diff_budget(budget);
    supervisor
        .hand_back_stopped(id)
        .await
        .with_context(|| format!("handing back task {id}"))?;
    writeln!(out, "{}", stop_message(&before, now))?;
    report(&*store, id, out).await
}

/// Make `id` resumable: an approved running or stopped task whose heartbeat
/// is stale or cleared and none of whose agent process groups is alive. A task past its deadline resumes too: its supervisor
/// unwinds the interrupted round and goes straight to hand-back. A task whose supervisor is
/// still heartbeating is refused, whatever its state.
pub async fn prepare_resume(
    store: &dyn TaskStore,
    id: &TaskId,
    now: DateTime<Utc>,
) -> Result<TaskRecord> {
    let task = get(store, id).await?;
    // Whatever the state, a fresh heartbeat means a supervisor may still be
    // working in the worktree (a stopped one notices only between phases).
    if let Some(at) = task.heartbeat_at.filter(|_| heartbeat_is_fresh(&task, now)) {
        bail!(
            "task {id}'s supervisor is alive (heartbeat {}s ago); wait for it to hand back, or stop it: ohara task stop {id}",
            (now - at).num_seconds()
        );
    }
    // A supervisor killed outright (SIGKILL, a crash) leaves its agent's
    // group running in the worktree: a second agent must not join it.
    let groups = ohara_harness::agent::process::live_agent_groups(&task_dir(id)?);
    if let Some(pgid) = groups.first() {
        bail!(
            "task {id}: an agent process group from an earlier supervisor is still running (pgid {pgid}); stop it first: kill -- -{pgid}"
        );
    }
    if task.contract_hash.is_none() {
        bail!(
            "task {id} was never approved (stopped before its contract was frozen); start a new task instead"
        );
    }
    match task.state {
        TaskState::Running | TaskState::Stopped => {}
        other => bail!(
            "task {id} is {}; only interrupted or stopped tasks resume",
            other.as_str()
        ),
    }
    let change = StateChange {
        to: TaskState::Running,
        finished_at: None,
        detail: None,
        heartbeat_at: Some(now),
    };
    if !store.set_state_if(id, &[task.state], &change).await? {
        bail!("task {id} changed state while resuming; try again");
    }
    Ok(TaskRecord {
        state: TaskState::Running,
        heartbeat_at: Some(now),
        finished_at: None,
        ..task
    })
}
