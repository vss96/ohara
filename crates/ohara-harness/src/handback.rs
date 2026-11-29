//! Hand-back: turn a run's checkpoints into stacked increment branches.

mod increments;

use std::path::Path;
use std::process::{Command, Stdio};

use ohara_core::task::TaskRecord;

use crate::error::{Error, Result};
use crate::git::{Git, SAFE_CONFIG};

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
    /// Why the usual naming or publishing was not used, if it was not.
    pub note: Option<String>,
}

/// Runs the outward-facing commands (`git push`, `gh`).
pub trait Outward: Send + Sync {
    /// Run `program args` in `cwd`; returns stdout.
    fn run(&self, program: &str, args: &[String], cwd: &Path) -> Result<String>;
}

/// [`Outward`] that really spawns the process.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemOutward;

impl Outward for SystemOutward {
    fn run(&self, program: &str, args: &[String], cwd: &Path) -> Result<String> {
        let out = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| Error::Spawn(format!("{program}: {e}")))?;
        if !out.status.success() {
            return Err(Error::Runtime(format!(
                "{program} {} failed ({}): {}",
                args.join(" "),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// The task's increment branch `ohara/<id, lowercase>/<n>`.
fn increment_branch(task: &TaskRecord, n: u32) -> String {
    format!("ohara/{}/{n}", task.id.to_string().to_lowercase())
}

/// git cannot hold both `ohara/<id>` and `ohara/<id>/<n>`: when the task's
/// working branch sits exactly at the last increment, detach the worktree
/// and drop the branch (the increment branches carry its commits).
fn free_branch_namespace(git: &Git, task: &TaskRecord, last: &Increment) -> Result<()> {
    let Some(tip) = git.resolve(&task.branch) else {
        return Ok(());
    };
    if tip != last.to {
        return Err(Error::Git(format!(
            "branch {} is at {tip}, not at the last checkpoint {}; refusing to replace it",
            task.branch, last.to
        )));
    }
    git.detach_head()?;
    git.branch_delete(&task.branch)
}

/// The publish commands for one increment, as `(program, args)` pairs.
fn commands(branch: &str, base: &str) -> [(&'static str, Vec<String>); 2] {
    let owned = |a: &[&str]| a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    [
        ("git", owned(&["push", "-u", "origin", branch])),
        (
            "gh",
            owned(&[
                "pr", "create", "--draft", "--base", base, "--head", branch, "--fill",
            ]),
        ),
    ]
}

fn render((program, args): &(&str, Vec<String>)) -> String {
    format!("{program} {}", args.join(" "))
}

/// Create the branches `ohara/<id>/<n>` at each increment's end, stacked in
/// order, and publish them.
///
/// With [`PrMode::LocalOnly`], or a task created without `--push`, or no
/// GitHub `origin`, nothing leaves the machine: each [`Delivery`] carries the
/// exact `git push` / `gh pr create --draft` commands to run. Otherwise each
/// branch is pushed and a draft PR is opened against the previous branch (the
/// first against the remote's default branch). A failed push or `gh` call is
/// logged and leaves that delivery's commands for the user.
pub fn publish(
    git: &Git,
    task: &TaskRecord,
    increments: &[Increment],
    pr: PrMode,
    outward: &dyn Outward,
) -> Result<Vec<Delivery>> {
    let Some(last) = increments.last() else {
        return Ok(Vec::new());
    };
    free_branch_namespace(git, task, last)?;
    let github = pr == PrMode::Draft
        && task.push
        && git
            .remote_url("origin")
            .is_some_and(|url| url.contains("github.com"));
    let mut base = git.default_branch().unwrap_or_else(|| "main".to_string());
    let mut out = Vec::new();
    let mut pushing = github;
    for inc in increments {
        let branch = increment_branch(task, inc.n);
        git.branch_force(&branch, &inc.to)?;
        let cmds = commands(&branch, &base);
        let mut delivery = Delivery {
            branch: branch.clone(),
            pr_url: None,
            commands: cmds.iter().map(render).collect(),
            note: None,
        };
        if pushing {
            match open_pr(git, outward, &cmds) {
                Ok(url) => {
                    delivery.pr_url = Some(url);
                    delivery.commands.clear();
                }
                Err(e) => {
                    tracing::warn!(branch = %branch, error = %e, "publishing failed; commands left for the user");
                    pushing = false;
                }
            }
        }
        base = branch;
        out.push(delivery);
    }
    Ok(out)
}

/// Push, then open the draft PR; returns its URL.
fn open_pr(git: &Git, outward: &dyn Outward, cmds: &[(&str, Vec<String>); 2]) -> Result<String> {
    let [(push, push_args), (gh, gh_args)] = cmds;
    // Hooks and fsmonitor are agent-writable: never let `git push` run them.
    let mut safe: Vec<String> = SAFE_CONFIG.iter().map(|s| (*s).to_string()).collect();
    safe.extend(push_args.iter().cloned());
    outward.run(push, &safe, git.cwd())?;
    let out = outward.run(gh, gh_args, git.cwd())?;
    Ok(out.lines().last().unwrap_or_default().trim().to_string())
}
