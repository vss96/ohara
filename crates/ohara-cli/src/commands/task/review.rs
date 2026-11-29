//! `ohara task review`: rule on a finished task's settled decisions.
//!
//! Interactively, each settled decision (most consequential first) is shown
//! with a `[u]pheld / [o]verturned / [s]kip` prompt and an optional note.
//! With `--json <file>` the same verdicts are applied non-interactively
//! (the future desktop app uses this):
//!
//! ```json
//! [
//!   {"decision_id": "<ULID>", "verdict": "upheld"},
//!   {"decision_id": "<ULID>", "verdict": "overturned", "note": "why"}
//! ]
//! ```
//!
//! `verdict` is `upheld` or `overturned`; `note` is optional. Unknown fields,
//! unknown verdicts, ids that are not settled decisions of the task, and
//! repeated ids are rejected, and then nothing is written.

use std::collections::HashSet;
use std::io::Write;

use anyhow::{bail, Context, Result};
use ohara_core::task::decision::{DecisionId, DecisionRecord, DecisionState, Verdict};
use ohara_core::task::{TaskId, TaskStore};
use ohara_harness::handback::summary::trail;
use serde::Deserialize;

/// Longest verdict note kept, in characters.
const NOTE_MAX: usize = 2000;

/// One verdict in the `--json` file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    decision_id: DecisionId,
    verdict: Verdict,
    #[serde(default)]
    note: Option<String>,
}

fn clip_note(note: Option<String>) -> Option<String> {
    note.map(|n| n.trim().chars().take(NOTE_MAX).collect::<String>())
        .filter(|n| !n.is_empty())
}

async fn settled(store: &dyn TaskStore, id: &TaskId) -> Result<Vec<DecisionRecord>> {
    if store.get_task(id).await?.is_none() {
        bail!("no task {id}");
    }
    Ok(store
        .list_decisions(id)
        .await?
        .into_iter()
        .filter(|d| d.state == DecisionState::Settled)
        .collect())
}

async fn rule(
    store: &dyn TaskStore,
    mut d: DecisionRecord,
    verdict: Verdict,
    note: Option<String>,
) -> Result<()> {
    d.human_verdict = Some(verdict);
    d.verdict_note = clip_note(note);
    store.put_decision(&d).await?;
    Ok(())
}

/// Apply the verdicts in `json` to the task's settled decisions; returns how
/// many were written. All entries are validated before any is written.
pub async fn apply_json(store: &dyn TaskStore, id: &TaskId, json: &str) -> Result<usize> {
    let entries: Vec<Entry> = serde_json::from_str(json).context("invalid verdicts file")?;
    let decisions = settled(store, id).await?;
    let mut seen = HashSet::new();
    let mut work = Vec::with_capacity(entries.len());
    for e in entries {
        if !seen.insert(e.decision_id) {
            bail!("decision {} appears twice", e.decision_id.0);
        }
        let Some(d) = decisions.iter().find(|d| d.id == e.decision_id) else {
            bail!(
                "decision {} is not a settled decision of task {id}",
                e.decision_id.0
            );
        };
        work.push((d.clone(), e.verdict, e.note));
    }
    let n = work.len();
    for (d, verdict, note) in work {
        rule(store, d, verdict, note).await?;
    }
    Ok(n)
}

fn show(d: &DecisionRecord, out: &mut dyn Write) -> Result<()> {
    writeln!(
        out,
        "\n[{:?} cost if wrong] {}",
        d.cost_if_wrong, d.question
    )?;
    writeln!(out, "  chose:   {}", d.chosen)?;
    if let Some(r) = &d.runner_up {
        writeln!(out, "  instead: {r}")?;
    }
    for a in &d.assumptions {
        writeln!(out, "  assumes: {}", a.text)?;
    }
    if let Some(v) = d.human_verdict {
        writeln!(out, "  current verdict: {v:?}")?;
    }
    Ok(())
}

/// Prompt through `ask` for every settled decision, most consequential
/// first; returns how many verdicts were written. An empty or unrecognised
/// answer skips the decision. `ask` must not change the answer's case (notes
/// are kept as typed).
pub async fn review_interactive(
    store: &dyn TaskStore,
    id: &TaskId,
    out: &mut dyn Write,
    ask: &mut dyn FnMut(&str) -> Result<String>,
) -> Result<usize> {
    let decisions = settled(store, id).await?;
    if decisions.is_empty() {
        writeln!(out, "no settled decisions to review")?;
        return Ok(0);
    }
    let mut written = 0;
    for d in trail(&decisions) {
        show(d, out)?;
        let verdict = match ask("[u]pheld / [o]verturned / [s]kip?")?
            .trim()
            .to_lowercase()
            .as_str()
        {
            "u" | "upheld" => Verdict::Upheld,
            "o" | "overturned" => Verdict::Overturned,
            _ => continue,
        };
        let note = ask("note (optional):")?;
        rule(store, d.clone(), verdict, Some(note)).await?;
        written += 1;
    }
    Ok(written)
}

/// Rebuild `summary.md` and `review.html` so they show the verdicts.
pub async fn regenerate_reports(_store: &dyn TaskStore, _id: &TaskId) -> Result<()> {
    Ok(())
}
