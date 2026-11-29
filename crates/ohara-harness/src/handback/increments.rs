//! Cutting a run's checkpoints into reviewable increments.

use super::Increment;
use crate::error::Result;
use crate::git::Git;

/// Group consecutive `rounds` (round number, checkpoint sha) into increments
/// whose cumulative diff from the previous increment stays within
/// `diff_budget_lines` (0 means no budget: one increment for the run).
///
/// A single round that alone exceeds the budget becomes its own increment,
/// flagged `over_budget`. Increments are numbered from 1 and each starts at
/// the previous one's end (the first at `base`), so they stack.
pub fn cut_increments(
    git: &Git,
    base: &str,
    rounds: &[(u32, String)],
    diff_budget_lines: u32,
) -> Result<Vec<Increment>> {
    let budget = diff_budget_lines;
    let mut done: Vec<Increment> = Vec::new();
    let mut open: Option<Increment> = None;
    let mut start = base.to_string();
    for (round, sha) in rounds {
        if let Some(mut cur) = open.take() {
            let lines = git.diff_numstat(&cur.from, sha)?;
            if budget == 0 || lines <= budget {
                cur.to = sha.clone();
                cur.lines = lines;
                cur.rounds.push(*round);
                open = Some(cur);
                continue;
            }
            start = cur.to.clone();
            done.push(cur);
        }
        let lines = git.diff_numstat(&start, sha)?;
        open = Some(Increment {
            n: u32::try_from(done.len() + 1).unwrap_or(u32::MAX),
            from: start.clone(),
            to: sha.clone(),
            rounds: vec![*round],
            lines,
            over_budget: budget > 0 && lines > budget,
        });
    }
    done.extend(open);
    Ok(done)
}
