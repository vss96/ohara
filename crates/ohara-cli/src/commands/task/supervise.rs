//! Running the supervisor in the foreground (`approve`, `resume`) and
//! `ohara task stop`.

use std::io::Write;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use ohara_core::task::{TaskId, TaskRecord, TaskState, TaskStore};
use ohara_harness::agent::roles::RoleRunner;
use ohara_harness::git::Git;
use ohara_harness::supervisor::Supervisor;

use super::view::display_state;
use super::worktree_path;

async fn get(store: &dyn TaskStore, id: &TaskId) -> Result<TaskRecord> {
    store
        .get_task(id)
        .await?
        .with_context(|| format!("no task {id}"))
}

/// Run the supervisor for `id` until it hands back, then report the result.
pub async fn supervise(
    store: Arc<dyn TaskStore>,
    runner: RoleRunner,
    id: &TaskId,
    out: &mut dyn Write,
) -> Result<TaskRecord> {
    let git = Git::new(worktree_path(id)?);
    writeln!(
        out,
        "task {id}: supervising (stop with `ohara task stop {id}`)"
    )?;
    Supervisor::new(store.clone(), runner, git)
        .run(id)
        .await
        .with_context(|| format!("supervising task {id}"))?;
    let t = get(&*store, id).await?;
    let detail = t
        .detail
        .as_deref()
        .map(|d| format!(" ({d})"))
        .unwrap_or_default();
    writeln!(
        out,
        "task {id} {}{detail}; branch {} is at its last checkpoint (round {})",
        t.state.as_str(),
        t.branch,
        t.round
    )?;
    Ok(t)
}

/// `ohara task stop`: mark the task `Stopped`. A running supervisor sees it
/// between phases, discards the unfinished round and hands back.
pub async fn stop(store: &dyn TaskStore, id: &TaskId, now: DateTime<Utc>) -> Result<TaskRecord> {
    let task = get(store, id).await?;
    match task.state {
        TaskState::Running | TaskState::AwaitingApproval | TaskState::Drafting => {}
        other => bail!("task {id} is already {}", other.as_str()),
    }
    let stopped = TaskRecord {
        state: TaskState::Stopped,
        finished_at: Some(now),
        ..task
    };
    store.update_task(&stopped).await?;
    Ok(stopped)
}

/// Make `id` resumable: an `interrupted` task (running, heartbeat stale) or
/// a stopped one whose deadline is still ahead. A task whose supervisor is
/// still heartbeating is refused.
pub async fn prepare_resume(
    store: &dyn TaskStore,
    id: &TaskId,
    now: DateTime<Utc>,
) -> Result<TaskRecord> {
    let task = get(store, id).await?;
    match (task.state, display_state(&task, now)) {
        (TaskState::Running, "interrupted") => {}
        (TaskState::Running, _) => bail!(
            "task {id} is running and its supervisor is alive; stop it first: ohara task stop {id}"
        ),
        (TaskState::Stopped, _) => {}
        (other, _) => bail!(
            "task {id} is {}; only interrupted or stopped tasks resume",
            other.as_str()
        ),
    }
    if task.deadline.0 <= now {
        bail!(
            "task {id}: its deadline {} has passed",
            task.deadline.0.to_rfc3339()
        );
    }
    let resumed = TaskRecord {
        state: TaskState::Running,
        heartbeat_at: Some(now),
        finished_at: None,
        ..task
    };
    store.update_task(&resumed).await?;
    Ok(resumed)
}
