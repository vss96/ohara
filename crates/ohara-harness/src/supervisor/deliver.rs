//! Hand-back delivery: cut the run's checkpoints into increments and publish
//! them as stacked branches.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use ohara_core::task::{StepState, TaskRecord};

use super::{blocking, Run, Supervisor};
use crate::error::Result;
use crate::handback::{cut_increments, publish, Delivery, PrMode};

/// Where hand-back leaves what it did (and what the user may still run),
/// under the task directory. The CLI prints it.
pub const HANDBACK_NOTE: &str = "handback.txt";

/// The increment branch names hand-back created, one per line, so `task
/// show` can say where the work went once the working branch is replaced.
pub const HANDBACK_BRANCHES: &str = "branches.txt";

/// Committed checkpoints as `(round, sha)`, oldest first: the newest
/// `Passed` build step of each round that carries a `head_sha`.
fn checkpoints(steps: &[ohara_core::task::StepRecord]) -> Vec<(u32, String)> {
    let mut by_round: BTreeMap<u32, (u32, &String)> = BTreeMap::new();
    for s in steps
        .iter()
        .filter(|s| s.round >= 1 && s.state == StepState::Passed)
    {
        let Some(sha) = s.head_sha.as_ref() else {
            continue;
        };
        let newer = by_round.get(&s.round).is_none_or(|(seq, _)| s.seq > *seq);
        if newer {
            by_round.insert(s.round, (s.seq, sha));
        }
    }
    by_round
        .into_iter()
        .map(|(round, (_, sha))| (round, sha.clone()))
        .collect()
}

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

impl Supervisor {
    /// Publish the run's increments. Best effort: the task's final state is
    /// already recorded, so a failure is logged and noted, never returned.
    pub(super) async fn deliver(&self, run: &Run) {
        let note = match self.cut_and_publish(run).await {
            Ok(note) => note,
            Err(e) => {
                tracing::warn!(task = %run.id, error = %e, "hand-back publishing failed");
                format!("hand-back could not publish increment branches: {e}\n")
            }
        };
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

    async fn cut_and_publish(&self, run: &Run) -> Result<String> {
        let branches = run.task_dir.join(HANDBACK_BRANCHES);
        let task: TaskRecord = self.task(&run.id).await?;
        let rounds = checkpoints(&self.store.list_steps(&run.id).await?);
        if rounds.is_empty() {
            return Ok(String::new());
        }
        let pr = match task.push {
            true => PrMode::Draft,
            false => PrMode::LocalOnly,
        };
        let (git, outward, budget) = (self.git.clone(), self.outward.clone(), self.diff_budget);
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
            publish(&git, &task, &increments, pr, outward.as_ref())
        })
        .await?;
        let names: Vec<&str> = deliveries.iter().map(|d| d.branch.as_str()).collect();
        std::fs::write(branches, names.join("\n") + "\n")?;
        Ok(render(&deliveries))
    }
}
