//! The hand-back reports under the task directory: `summary.md`,
//! `review.html`, and the record of what was delivered.

use std::collections::BTreeMap;
use std::path::Path;

use ohara_core::task::decision::DecisionRecord;
use ohara_core::task::{StepRecord, StepState, TaskRecord};

use super::review_html::write_review_html;
use super::summary::{summary, Costless};
use super::Delivery;
use crate::contract::check::SavedCheck;
use crate::contract::Rubric;
use crate::error::Result;

/// The Markdown hand-back summary (also the draft PR body's tail).
pub const SUMMARY: &str = "summary.md";

/// The self-contained review page.
pub const REVIEW_HTML: &str = "review.html";

/// The newest check, saved (bound to its round and checkpoint) at every
/// CheckContract.
pub const LAST_CHECK: &str = "last-check.json";

/// What hand-back delivered, so reports can be regenerated later.
pub const DELIVERIES: &str = "deliveries.json";

/// Committed checkpoints as `(round, sha)`, oldest first: the newest
/// `Passed` build step of each round that carries a `head_sha`.
pub(crate) fn checkpoints(steps: &[StepRecord]) -> Vec<(u32, String)> {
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

/// The commit the task was handed back at: its newest checkpoint, or the
/// base when no round committed.
pub fn final_checkpoint(task: &TaskRecord, steps: &[StepRecord]) -> String {
    checkpoints(steps)
        .pop()
        .map(|(_, sha)| sha)
        .unwrap_or_else(|| task.base_sha.clone())
}

/// Record what was delivered (best effort).
pub fn save_deliveries(dir: &Path, deliveries: &[Delivery]) {
    let saved = serde_json::to_string_pretty(deliveries)
        .map_err(std::io::Error::other)
        .and_then(|json| std::fs::write(dir.join(DELIVERIES), json));
    if let Err(e) = saved {
        tracing::warn!(error = %e, "could not save the deliveries");
    }
}

fn load_deliveries(dir: &Path) -> Vec<Delivery> {
    match std::fs::read_to_string(dir.join(DELIVERIES)) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "ignoring malformed deliveries.json");
            Vec::new()
        }),
        Err(_) => Vec::new(),
    }
}

/// Write `summary.md` and `review.html` into `dir`. `costless` names the
/// runtimes that report no cost (see [`Costless`]).
#[allow(clippy::too_many_arguments)]
pub fn write_reports(
    dir: &Path,
    task: &TaskRecord,
    steps: &[StepRecord],
    decisions: &[DecisionRecord],
    check: Option<&SavedCheck>,
    rubrics: &[Rubric],
    deliveries: &[Delivery],
    costless: &Costless,
) -> Result<()> {
    let md = summary(task, steps, decisions, check, rubrics, deliveries, costless);
    std::fs::write(dir.join(SUMMARY), md)?;
    write_review_html(&dir.join(REVIEW_HTML), task, steps, decisions, check)
}

/// Rebuild the reports from the task log, the saved check (when it matches
/// the final checkpoint) and the saved deliveries. Used after `ohara task
/// review` records verdicts.
pub fn regenerate_reports(
    dir: &Path,
    task: &TaskRecord,
    steps: &[StepRecord],
    decisions: &[DecisionRecord],
    rubrics: &[Rubric],
    costless: &Costless,
) -> Result<()> {
    let checkpoint = final_checkpoint(task, steps);
    let check = SavedCheck::load(&dir.join(LAST_CHECK), &checkpoint);
    let deliveries = load_deliveries(dir);
    write_reports(
        dir,
        task,
        steps,
        decisions,
        check.as_ref(),
        rubrics,
        &deliveries,
        costless,
    )
}
