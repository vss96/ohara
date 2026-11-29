//! Hand-back delivery: cut the run's checkpoints into increments and publish
//! them as stacked branches.

use std::fmt::Write as _;

use ohara_core::task::decision::DecisionRecord;
use ohara_core::task::{StepRecord, TaskRecord};

use super::{blocking, Run, Supervisor};
use crate::contract::check::SavedCheck;
use crate::error::Result;
use crate::handback::reports::{checkpoints, save_deliveries, write_reports};
use crate::handback::{cut_increments, publish_with, Delivery, PrMode};

pub use crate::handback::reports::{LAST_CHECK, REVIEW_HTML, SUMMARY};

/// Where hand-back leaves what it did (and what the user may still run),
/// under the task directory. The CLI prints it.
pub const HANDBACK_NOTE: &str = "handback.txt";

/// The increment branch names hand-back created, one per line, so `task
/// show` can say where the work went once the working branch is replaced.
pub const HANDBACK_BRANCHES: &str = "branches.txt";

fn render(deliveries: &[Delivery]) -> String {
    let mut out = String::new();
    if let Some(why) = deliveries.iter().find_map(|d| d.note.as_ref()) {
        let _ = writeln!(out, "note: {why}");
    }
    for d in deliveries {
        match &d.pr_url {
            Some(url) => {
                let _ = writeln!(out, "{}: draft PR {url}", d.branch);
            }
            None => {
                let _ = writeln!(out, "{}: local branch; to publish it run", d.branch);
            }
        }
        for c in &d.commands {
            let _ = writeln!(out, "  {c}");
        }
    }
    out
}

/// The check of the run's final checkpoint: this run's own newest check when
/// it ran on that checkpoint, else (after a resume) the saved one if it is
/// bound to it. `None` when no check covers the final checkpoint.
fn final_check(run: &Run) -> Option<SavedCheck> {
    let live = run
        .last_check
        .as_ref()
        .filter(|c| c.checkpoint_sha == run.checkpoint);
    match live {
        Some(c) => Some(c.clone()),
        None => SavedCheck::load(&run.task_dir.join(LAST_CHECK), &run.checkpoint),
    }
}

impl Supervisor {
    /// Publish the run's increments and write the reports. Best effort: the
    /// task's final state is already recorded, so a failure is logged and
    /// noted, never returned.
    pub(super) async fn deliver(&self, run: &Run) {
        let (task, steps, decisions) = match self.records(run).await {
            Ok(records) => records,
            Err(e) => {
                tracing::warn!(task = %run.id, error = %e, "hand-back could not read the task log");
                return;
            }
        };
        let check = final_check(run);
        let rubrics = &run.contract.rubrics;
        let draft = crate::handback::summary::summary(
            &task,
            &steps,
            &decisions,
            check.as_ref(),
            rubrics,
            &[],
            self.runner.costless(),
        );
        let (note, deliveries) = match self.cut_and_publish(run, &task, &steps, &draft).await {
            Ok(done) => done,
            Err(e) => {
                tracing::warn!(task = %run.id, error = %e, "hand-back publishing failed");
                (
                    format!("hand-back could not publish increment branches: {e}\n"),
                    Vec::new(),
                )
            }
        };
        save_deliveries(&run.task_dir, &deliveries);
        if let Err(e) = write_reports(
            &run.task_dir,
            &task,
            &steps,
            &decisions,
            check.as_ref(),
            rubrics,
            &deliveries,
            self.runner.costless(),
        ) {
            tracing::warn!(task = %run.id, error = %e, "could not write the hand-back reports");
        }
        let path = run.task_dir.join(HANDBACK_NOTE);
        if note.is_empty() {
            // Nothing delivered this time: drop an earlier run's note.
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_file(run.task_dir.join(HANDBACK_BRANCHES));
            return;
        }
        if let Err(e) = std::fs::write(path, note) {
            tracing::warn!(task = %run.id, error = %e, "could not write the hand-back note");
        }
    }

    async fn records(
        &self,
        run: &Run,
    ) -> Result<(TaskRecord, Vec<StepRecord>, Vec<DecisionRecord>)> {
        let task = self.task(&run.id).await?;
        let steps = self.store.list_steps(&run.id).await?;
        let decisions = self.store.list_decisions(&run.id).await?;
        Ok((task, steps, decisions))
    }

    /// Cut the checkpoints into increments and publish them, with `draft` (the
    /// summary before any branch exists) as the draft PR body's tail. Returns
    /// the hand-back note and the deliveries.
    async fn cut_and_publish(
        &self,
        run: &Run,
        task: &TaskRecord,
        steps: &[StepRecord],
        draft: &str,
    ) -> Result<(String, Vec<Delivery>)> {
        let branches = run.task_dir.join(HANDBACK_BRANCHES);
        let rounds = checkpoints(steps);
        if rounds.is_empty() {
            return Ok((String::new(), Vec::new()));
        }
        let pr = match task.push {
            true => PrMode::Draft,
            false => PrMode::LocalOnly,
        };
        let (git, outward, budget) = (self.git.clone(), self.outward.clone(), self.diff_budget);
        let (task, draft) = (task.clone(), draft.to_string());
        let deliveries = blocking(move || {
            let increments = cut_increments(&git, &task.base_sha, &rounds, budget)?;
            for inc in increments.iter().filter(|i| i.over_budget) {
                tracing::warn!(
                    n = inc.n,
                    lines = inc.lines,
                    budget,
                    "increment over the diff budget"
                );
            }
            publish_with(&git, &task, &increments, pr, outward.as_ref(), Some(&draft))
        })
        .await?;
        let names: Vec<&str> = deliveries.iter().map(|d| d.branch.as_str()).collect();
        std::fs::write(branches, names.join("\n") + "\n")?;
        Ok((render(&deliveries), deliveries))
    }
}
