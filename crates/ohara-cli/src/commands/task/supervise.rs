//! Running the supervisor in the foreground (`approve`, `resume`) and
//! `ohara task stop`.

use std::io::Write;
use std::sync::Arc;

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use ohara_core::task::{TaskId, TaskRecord, TaskStore};
use ohara_harness::agent::roles::RoleRunner;

/// Run the supervisor for `id` until it hands back, then report the result.
pub async fn supervise(
    _store: Arc<dyn TaskStore>,
    _runner: RoleRunner,
    id: &TaskId,
    _out: &mut dyn Write,
) -> Result<TaskRecord> {
    bail!("not implemented: supervise {id}")
}

/// `ohara task stop`.
pub async fn stop(_store: &dyn TaskStore, id: &TaskId, _now: DateTime<Utc>) -> Result<TaskRecord> {
    bail!("not implemented: stop {id}")
}

/// Make `id` resumable.
pub async fn prepare_resume(
    _store: &dyn TaskStore,
    id: &TaskId,
    _now: DateTime<Utc>,
) -> Result<TaskRecord> {
    bail!("not implemented: resume {id}")
}
