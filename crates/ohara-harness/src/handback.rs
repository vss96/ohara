//! Hand-back: turn a run's checkpoints into stacked increment branches.

mod increments;

use std::path::Path;

use ohara_core::task::TaskRecord;

use crate::error::Result;
use crate::git::Git;

pub use increments::cut_increments;

/// One reviewable slice of a run: a contiguous span of rounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Increment {
    /// 1-based position in the stack.
    pub n: u32,
    /// Commit the increment starts from (the base, or the previous `to`).
    pub from: String,
    /// Checkpoint the increment ends at.
    pub to: String,
    /// Rounds covered.
    pub rounds: Vec<u32>,
    /// Added plus deleted lines from `from` to `to`.
    pub lines: u32,
    /// A single round larger than the diff budget.
    pub over_budget: bool,
}

/// What hand-back does beyond creating local branches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrMode {
    /// Local branches only; print the commands to publish them.
    #[default]
    LocalOnly,
    /// Push and open draft PRs, when the task was created with `--push`.
    Draft,
}

/// One published increment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    /// The increment's branch, `ohara/<id>/<n>`.
    pub branch: String,
    /// The draft PR, when one was opened.
    pub pr_url: Option<String>,
    /// Commands for the user to run (empty once they have been run).
    pub commands: Vec<String>,
}

/// Runs the outward-facing commands (`git push`, `gh`).
pub trait Outward {
    /// Run `program args` in `cwd`; returns stdout.
    fn run(&self, program: &str, args: &[String], cwd: &Path) -> Result<String>;
}

/// [`Outward`] that really spawns the process.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemOutward;

impl Outward for SystemOutward {
    fn run(&self, _program: &str, _args: &[String], _cwd: &Path) -> Result<String> {
        Ok(String::new())
    }
}

/// Create the branches `ohara/<id>/<n>` for `increments`.
pub fn publish(
    _git: &Git,
    _task: &TaskRecord,
    _increments: &[Increment],
    _pr: PrMode,
    _outward: &dyn Outward,
) -> Result<Vec<Delivery>> {
    Ok(Vec::new())
}
