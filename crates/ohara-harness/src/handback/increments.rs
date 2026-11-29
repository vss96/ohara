//! Cutting a run's checkpoints into reviewable increments.

use super::Increment;
use crate::error::Result;
use crate::git::Git;

/// Group consecutive `rounds` (round number, checkpoint sha) into increments
/// whose cumulative diff from the previous increment stays within
/// `diff_budget_lines` (0 means no budget: one increment for the run).
///
/// A single round that alone exceeds the budget becomes its own increment,
/// flagged `over_budget`.
pub fn cut_increments(
    _git: &Git,
    _base: &str,
    _rounds: &[(u32, String)],
    _diff_budget_lines: u32,
) -> Result<Vec<Increment>> {
    Ok(Vec::new())
}
