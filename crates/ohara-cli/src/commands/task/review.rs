//! `ohara task review`: rule on a finished task's settled decisions.

use std::io::Write;

use anyhow::Result;
use ohara_core::task::decision::{DecisionId, Verdict};
use ohara_core::task::{TaskId, TaskStore};

/// Apply verdicts from JSON.
pub async fn apply_json(_store: &dyn TaskStore, _id: &TaskId, _json: &str) -> Result<usize> {
    Ok(0)
}

/// Prompt for each settled decision.
pub async fn review_interactive(
    _store: &dyn TaskStore,
    _id: &TaskId,
    _out: &mut dyn Write,
    _ask: &mut dyn FnMut(&str) -> Result<String>,
) -> Result<usize> {
    let _ = (DecisionId::new(), Verdict::Upheld);
    Ok(0)
}
