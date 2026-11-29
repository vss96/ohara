//! The task's clock: deadline, cost ceiling and the heartbeat task.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use ohara_core::task::{CostCents, Deadline, TaskId, TaskRecord, TaskStore};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::contract::Contract;

/// `detail` of a task timed out by its deadline.
pub(super) const DEADLINE: &str = "deadline";
/// `detail` of a task timed out by its cost ceiling.
pub(super) const COST_CEILING: &str = "cost ceiling";

/// How long past the deadline a builder that ignores it may run before the
/// supervisor drops it (R11: hand back within 5 s of the deadline).
const KILL_GRACE: Duration = Duration::from_secs(2);
/// Longest decision settlement may take after a check.
const SETTLE_BUDGET: chrono::Duration = chrono::Duration::minutes(5);

/// Deadline and cost limits of one task.
#[derive(Debug, Clone, Copy)]
pub(super) struct Clock {
    /// The task deadline; every agent request gets it.
    pub(super) deadline: Deadline,
    /// The cost ceiling, if any.
    ceiling: Option<CostCents>,
}

impl Clock {
    /// The task's deadline, and the tighter of the task's and the frozen
    /// contract's cost ceilings.
    pub(super) fn new(task: &TaskRecord, contract: &Contract) -> Self {
        let from_contract = contract.budget.cost_ceiling_cents.map(CostCents);
        let ceiling = match (task.cost_ceiling, from_contract) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        Self {
            deadline: task.deadline,
            ceiling,
        }
    }

    /// Why the task must stop now, if it must. Only runtimes that report
    /// cost add to `spent`.
    pub(super) fn expired(&self, now: DateTime<Utc>, spent: CostCents) -> Option<&'static str> {
        if now >= self.deadline.0 {
            return Some(DEADLINE);
        }
        match self.ceiling {
            Some(ceiling) if spent >= ceiling => Some(COST_CEILING),
            _ => None,
        }
    }

    /// How long a builder run may take before it is dropped.
    pub(super) fn build_limit(&self, now: DateTime<Utc>) -> Duration {
        (self.deadline.0 - now).to_std().unwrap_or_default() + KILL_GRACE
    }

    /// Settlement deadline: the remaining task time, capped by the settle
    /// budget.
    pub(super) fn settle_deadline(&self, now: DateTime<Utc>) -> Deadline {
        Deadline(self.deadline.0.min(now + SETTLE_BUDGET))
    }
}

/// Writes the task heartbeat every interval until stopped or dropped.
pub(super) struct Heartbeat {
    task: Option<JoinHandle<()>>,
    stop: Option<oneshot::Sender<()>>,
}

impl Heartbeat {
    /// Start beating now, then every `every`.
    pub(super) fn start(store: Arc<dyn TaskStore>, id: TaskId, every: Duration) -> Self {
        let (stop, mut stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    _ = &mut stopped => return,
                }
                if let Err(e) = store.heartbeat(&id, Utc::now()).await {
                    tracing::warn!(task = %id, error = %e, "heartbeat write failed");
                }
            }
        });
        Self {
            task: Some(task),
            stop: Some(stop),
        }
    }

    /// Stop beating and wait until no heartbeat write is in flight, so a
    /// following `clear_heartbeat` cannot be overwritten.
    pub(super) async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let Some(task) = self.task.take() else {
            return;
        };
        if let Err(e) = task.await {
            tracing::warn!(error = %e, "heartbeat task ended abnormally");
        }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;
    use ohara_core::task::{Outcome, TaskState};

    fn task(ceiling: Option<u64>) -> TaskRecord {
        TaskRecord {
            id: TaskId::new(),
            outcome: Outcome("o".into()),
            workflow: "feature".into(),
            repo_root: "/tmp".into(),
            base_sha: "abc".into(),
            branch: "b".into(),
            state: TaskState::Running,
            deadline: Deadline(Utc::now() + ChronoDuration::hours(1)),
            cost_ceiling: ceiling.map(CostCents),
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

    fn contract(ceiling: Option<u64>) -> Contract {
        Contract {
            outcome: "o".into(),
            protected_paths: vec![],
            allow_manifest_edits: vec![],
            budget: crate::contract::Budget {
                deadline: Deadline(Utc::now()),
                cost_ceiling_cents: ceiling,
            },
            scripts: vec![],
            rubrics: vec![],
        }
    }

    #[test]
    fn deadline_then_cost_ceiling() {
        let t = task(Some(100));
        let clock = Clock::new(&t, &contract(None));
        let now = Utc::now();
        assert_eq!(clock.expired(now, CostCents(99)), None);
        assert_eq!(clock.expired(now, CostCents(100)), Some(COST_CEILING));
        assert_eq!(clock.expired(t.deadline.0, CostCents(0)), Some(DEADLINE));
    }

    #[test]
    fn tighter_ceiling_wins_and_none_means_unlimited() {
        let clock = Clock::new(&task(Some(100)), &contract(Some(50)));
        assert_eq!(clock.expired(Utc::now(), CostCents(50)), Some(COST_CEILING));
        let clock = Clock::new(&task(None), &contract(Some(50)));
        assert_eq!(clock.expired(Utc::now(), CostCents(50)), Some(COST_CEILING));
        let clock = Clock::new(&task(None), &contract(None));
        assert_eq!(clock.expired(Utc::now(), CostCents(u64::MAX)), None);
    }

    #[test]
    fn settle_deadline_is_capped_by_task_deadline() {
        let t = task(None);
        let clock = Clock::new(&t, &contract(None));
        let now = Utc::now();
        assert_eq!(clock.settle_deadline(now).0, now + SETTLE_BUDGET);
        let late = t.deadline.0 - ChronoDuration::minutes(1);
        assert_eq!(clock.settle_deadline(late), t.deadline);
        assert_eq!(
            clock.build_limit(t.deadline.0 + ChronoDuration::hours(1)),
            KILL_GRACE
        );
    }
}
