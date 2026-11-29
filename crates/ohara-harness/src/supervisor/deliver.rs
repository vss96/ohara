//! Hand-back delivery: cut the run's checkpoints into increments and publish
//! them as stacked branches.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use ohara_core::task::decision::DecisionRecord;
use ohara_core::task::{StepRecord, StepState, TaskRecord};

use super::{blocking, Run, Supervisor};
use crate::contract::check::CheckReport;
use crate::error::Result;
use crate::handback::review_html::write_review_html;
use crate::handback::summary::summary;
use crate::handback::{cut_increments, publish_with, Delivery, PrMode};

/// Where hand-back leaves what it did (and what the user may still run),
/// under the task directory. The CLI prints it.
pub const HANDBACK_NOTE: &str = "handback.txt";

/// The increment branch names hand-back created, one per line, so `task
/// show` can say where the work went once the working branch is replaced.
pub const HANDBACK_BRANCHES: &str = "branches.txt";

/// The newest check report, saved at every CheckContract.
pub const LAST_CHECK: &str = "last-check.json";

/// The Markdown hand-back summary (also the draft PR body's tail).
pub const SUMMARY: &str = "summary.md";

/// The self-contained review page.
pub const REVIEW_HTML: &str = "review.html";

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

/// The task dir's newest saved check report; empty when none was saved.
pub fn load_last_check(task_dir: &std::path::Path) -> CheckReport {
    let read = std::fs::read_to_string(task_dir.join(LAST_CHECK));
    match read {
        Ok(json) => serde_json::from_str(&json).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "ignoring an unreadable saved check report");
            CheckReport::default()
        }),
        Err(_) => CheckReport::default(),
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
        let check = load_last_check(&run.task_dir);
        let rubrics = &run.contract.rubrics;
        let draft = summary(&task, &steps, &decisions, &check, rubrics, &[]);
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
        let final_summary = summary(&task, &steps, &decisions, &check, rubrics, &deliveries);
        write_report(run, SUMMARY, &final_summary);
        if let Err(e) = write_review_html(
            &run.task_dir.join(REVIEW_HTML),
            &task,
            &steps,
            &decisions,
            &check,
        ) {
            tracing::warn!(task = %run.id, error = %e, "could not write review.html");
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

fn write_report(run: &Run, name: &str, text: &str) {
    if let Err(e) = std::fs::write(run.task_dir.join(name), text) {
        tracing::warn!(task = %run.id, file = name, error = %e, "could not write a hand-back report");
    }
}
