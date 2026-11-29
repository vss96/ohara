//! Resume: every run starts from the newest recorded checkpoint.

use ohara_core::task::{StepRecord, StepState, TaskRecord};

use std::path::Path;

use super::isolation::Baseline;
use super::{blocking, unwind, Supervisor};

/// The current round's baseline, under the task directory.
pub(super) const BASELINE_FILE: &str = "round-baseline.json";
use crate::error::Result;

/// The newest build step whose round was guarded and committed: `Passed`
/// with a `head_sha` (only the Commit phase sets one on a build step).
fn latest_checkpoint(steps: &[StepRecord]) -> Option<String> {
    steps
        .iter()
        .filter(|s| s.round >= 1 && s.state == StepState::Passed)
        .filter_map(|s| s.head_sha.as_ref().map(|sha| ((s.round, s.seq), sha)))
        .max_by_key(|(key, _)| *key)
        .map(|(_, sha)| sha.clone())
}

impl Supervisor {
    /// Get the task ready to (re)start and return `(round, checkpoint,
    /// head)`, `head` being the ref checkpoints advance (see `Run::head`).
    ///
    /// 1. Steps left `Running` (a crashed supervisor) become `Aborted`.
    /// 2. The checkpoint is the newest committed build step's `head_sha`,
    ///    else the task's base commit; the worktree is reset hard to it.
    ///    A saved round baseline is unwound first (metadata restored, new
    ///    ignored files removed).
    /// 3. The next round is one past every round already used (round 0 is
    ///    drafting), so an interrupted round is never re-run under its
    ///    number; proposals it left unsettled are rejected.
    pub(super) async fn prepare(
        &self,
        task: &TaskRecord,
        task_dir: &Path,
    ) -> Result<(u32, String, Option<String>)> {
        self.abort_running(&task.id, |_| true, "supervisor interrupted")
            .await?;
        let steps = self.store.list_steps(&task.id).await?;
        let checkpoint = latest_checkpoint(&steps).unwrap_or_else(|| task.base_sha.clone());
        let used = steps.iter().map(|s| s.round).max().unwrap_or(0);
        let round = used.max(task.round) + 1;
        self.reject_proposed(
            &task.id,
            |d| d.round < round,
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
        let head = blocking(move || {
            let head = git.resolve(&branch).map(|_| branch);
            unwind(
                &git,
                Baseline::load(&saved)?.as_ref(),
                head.as_deref(),
                &sha,
            )?;
            Ok(head)
        })
        .await?;
        Ok((round, checkpoint, head))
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
        assert_eq!(latest_checkpoint(&steps).as_deref(), Some("one"));
        assert_eq!(
            latest_checkpoint(&steps[..1]),
            None,
            "drafting is no checkpoint"
        );
    }
}
