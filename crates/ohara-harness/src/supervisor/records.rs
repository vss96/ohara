//! Task-log reads and writes the supervisor shares across phases.

use chrono::Utc;
use ohara_core::task::decision::{DecisionRecord, DecisionState};
use ohara_core::task::{StateChange, StepRecord, StepState, TaskId, TaskRecord, TaskState};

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

    /// Move a `Running` task to the terminal state `to` (compare-and-set). If
    /// something else (a `stop`) changed the state first, that state is
    /// kept. Returns the state the task ends in.
    pub(super) async fn finish(
        &self,
        id: &TaskId,
        to: TaskState,
        detail: Option<String>,
    ) -> Result<TaskState> {
        let change = StateChange {
            to,
            finished_at: Some(Utc::now()),
            detail,
            heartbeat_at: None,
        };
        if self
            .store
            .set_state_if(id, &[TaskState::Running], &change)
            .await?
        {
            return Ok(to);
        }
        Ok(self.task(id).await?.state)
    }

    /// Give a task that something else halted (in `state`) a
    /// `finished_at`, if it has none, without changing its state.
    pub(super) async fn stamp_finished(&self, id: &TaskId, state: TaskState) -> Result<TaskState> {
        let task = self.task(id).await?;
        if task.state != state || task.finished_at.is_some() {
            return Ok(task.state);
        }
        let change = StateChange {
            to: state,
            finished_at: Some(Utc::now()),
            detail: None,
            heartbeat_at: None,
        };
        self.store.set_state_if(id, &[state], &change).await?;
        Ok(state)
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
