//! Resume: every run starts from the newest recorded checkpoint.

use ohara_core::task::decision::DecisionState;
use ohara_core::task::{StepRecord, StepState, TaskRecord};

use std::path::Path;

use super::isolation::Baseline;
use super::{blocking, unwind, Supervisor};

/// The current round's baseline, under the task directory.
pub(super) const BASELINE_FILE: &str = "round-baseline.json";
use crate::error::Result;

/// The newest build step whose round was guarded and committed: `Passed`
/// with a `head_sha` (only the Commit phase sets one on a build step).
fn latest_checkpoint(steps: &[StepRecord]) -> Option<&StepRecord> {
    steps
        .iter()
        .filter(|s| s.round >= 1 && s.state == StepState::Passed && s.head_sha.is_some())
        .max_by_key(|s| (s.round, s.seq))
}

/// Where a (re)started run begins.
pub(super) struct Start {
    /// The round to run (or, with `recheck`, to check).
    pub(super) round: u32,
    /// Highest round number already used.
    pub(super) used: u32,
    /// The checkpoint to work from.
    pub(super) checkpoint: String,
    /// The ref checkpoints advance (see `Run::head`).
    pub(super) head: Option<String>,
    /// The committed builder step of a round whose check never finished:
    /// the run re-enters at `CheckContract` for it, so its proposals settle
    /// against the checkpoint that was kept.
    pub(super) recheck: Option<StepRecord>,
    /// With `recheck`: the round baseline taken (and saved) after the unwind.
    pub(super) baseline: Option<Baseline>,
}

impl Supervisor {
    /// Get the task ready to (re)start and return where it starts.
    ///
    /// 1. Steps left `Running` (a crashed supervisor) become `Aborted`.
    /// 2. The checkpoint is the newest committed build step's `head_sha`,
    ///    else the task's base commit; the worktree is reset hard to it.
    ///    A saved round baseline is unwound first (metadata restored, new
    ///    ignored files removed).
    /// 3. If the newest checkpoint's round still has `Proposed` decisions
    ///    (a crash between Commit and the check), the run re-enters at
    ///    `CheckContract` for that round, under a fresh round baseline. Otherwise the next round is one
    ///    past every round already used (round 0 is drafting), so an
    ///    interrupted round is never re-run under its number. Other
    ///    unsettled proposals are rejected.
    pub(super) async fn prepare(&self, task: &TaskRecord, task_dir: &Path) -> Result<Start> {
        self.abort_running(&task.id, |_| true, "supervisor interrupted")
            .await?;
        let steps = self.store.list_steps(&task.id).await?;
        let latest = latest_checkpoint(&steps).cloned();
        let checkpoint = latest
            .as_ref()
            .and_then(|s| s.head_sha.clone())
            .unwrap_or_else(|| task.base_sha.clone());
        let used = steps
            .iter()
            .map(|s| s.round)
            .max()
            .unwrap_or(0)
            .max(task.round);
        let open = self.store.list_decisions(&task.id).await?;
        let recheck = latest.filter(|s| {
            open.iter()
                .any(|d| d.round == s.round && d.state == DecisionState::Proposed)
        });
        let kept = recheck.as_ref().map(|s| s.round);
        let round = kept.unwrap_or(used + 1);
        self.reject_proposed(
            &task.id,
            |d| d.round <= used && Some(d.round) != kept,
            "round abandoned: supervisor interrupted",
        )
        .await?;
        // A round cut short (crash, Ctrl-C) never ran its unwind: restore its
        // git metadata and drop its new ignored files before resetting.
        // The harness works on the task branch while it exists; once an
        // earlier hand-back replaced it with increment branches, detached.
        let branch = format!("refs/heads/{}", task.branch);
        let (git, sha, saved) = (
            self.git.clone(),
            checkpoint.clone(),
            task_dir.join(BASELINE_FILE),
        );
        let rechecking = recheck.is_some();
        let (head, baseline) = blocking(move || {
            let head = git.resolve(&branch).map(|_| branch);
            unwind(
                &git,
                Baseline::load(&saved)?.as_ref(),
                head.as_deref(),
                &sha,
            )?;
            // A recheck runs builder-authored scripts with no build before
            // it: give it the round baseline a build would have taken, so
            // what the scripts plant is undone like any round's.
            let baseline = match rechecking {
                true => {
                    let b = Baseline::take(&git)?;
                    b.save(&saved)?;
                    Some(b)
                }
                false => None,
            };
            Ok((head, baseline))
        })
        .await?;
        Ok(Start {
            round,
            used,
            checkpoint,
            head,
            recheck,
            baseline,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use ohara_core::task::{Role, RuntimeName, TaskId};

    fn step(round: u32, seq: u32, state: StepState, sha: Option<&str>) -> StepRecord {
        StepRecord {
            task_id: TaskId::new(),
            round,
            seq,
            role: Role::Builder,
            runtime: RuntimeName("r".into()),
            model: None,
            state,
            started_at: Utc::now(),
            finished_at: None,
            head_sha: sha.map(str::to_string),
            cost: None,
            failover_from: None,
            transcript: "/tmp/t".into(),
            summary: None,
        }
    }

    #[test]
    fn newest_committed_passed_step_wins() {
        let steps = vec![
            step(0, 0, StepState::Passed, Some("draft")),
            step(1, 0, StepState::Failed, None),
            step(1, 1, StepState::Passed, Some("one")),
            step(2, 0, StepState::Passed, None),
            step(3, 0, StepState::Aborted, Some("bogus")),
        ];
        let sha = |steps: &[StepRecord]| latest_checkpoint(steps).and_then(|s| s.head_sha.clone());
        assert_eq!(sha(&steps).as_deref(), Some("one"));
        assert_eq!(sha(&steps[..1]), None, "drafting is no checkpoint");
    }
}
