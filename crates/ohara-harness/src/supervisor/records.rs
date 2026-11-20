//! Task-log reads and writes the supervisor shares across phases.

use chrono::Utc;
use ohara_core::task::decision::{DecisionRecord, DecisionState};
use ohara_core::task::{StepRecord, StepState, TaskId, TaskRecord};

use super::Supervisor;
use crate::error::{Error, Result};

impl Supervisor {
    /// The task as stored now.
    pub(super) async fn task(&self, id: &TaskId) -> Result<TaskRecord> {
        self.store
            .get_task(id)
            .await?
            .ok_or_else(|| Error::Runtime(format!("no task {id}")))
    }

    /// Read the latest task, apply `f`, write it back. Always starts from
    /// the stored row so fields written by others (a `stop`, the heartbeat)
    /// are not overwritten with stale values.
    pub(super) async fn mutate(
        &self,
        id: &TaskId,
        f: impl FnOnce(&mut TaskRecord),
    ) -> Result<TaskRecord> {
        let mut task = self.task(id).await?;
        f(&mut task);
        self.store.update_task(&task).await?;
        Ok(task)
    }

    /// Reject every `Proposed` decision of the task matching `which`.
    pub(super) async fn reject_proposed(
        &self,
        id: &TaskId,
        which: impl Fn(&DecisionRecord) -> bool,
        reason: &str,
    ) -> Result<u32> {
        let mut rejected = 0;
        for d in self.store.list_decisions(id).await? {
            if d.state != DecisionState::Proposed || !which(&d) {
                continue;
            }
            let next = DecisionRecord {
                state: DecisionState::Rejected,
                rejected_reason: Some(reason.to_string()),
                ..d
            };
            self.store.put_decision(&next).await?;
            rejected += 1;
        }
        Ok(rejected)
    }

    /// Mark every step matching `which` that is still `Running` as `Aborted`.
    pub(super) async fn abort_running(
        &self,
        id: &TaskId,
        which: impl Fn(&StepRecord) -> bool,
        summary: &str,
    ) -> Result<()> {
        for s in self.store.list_steps(id).await? {
            if s.state != StepState::Running || !which(&s) {
                continue;
            }
            let aborted = StepRecord {
                state: StepState::Aborted,
                finished_at: Some(Utc::now()),
                summary: Some(summary.to_string()),
                ..s
            };
            self.store.record_step(&aborted).await?;
        }
        Ok(())
    }
}
