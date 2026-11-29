//! Hand-back: turn a run's checkpoints into stacked increment branches.

mod increments;
/// Writing and regenerating the hand-back reports.
pub mod reports;
/// The self-contained `review.html` page.
pub mod review_html;
/// The Markdown hand-back summary.
pub mod summary;
#[cfg(test)]
mod test_fixtures;

use std::path::Path;
use std::process::{Command, Stdio};

use ohara_core::task::TaskRecord;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::git::{Git, REDIRECT_ENV, SAFE_CONFIG};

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
        let mut cmd = Command::new(program);
        // Never let the environment redirect git/gh away from `cwd`.
        for var in REDIRECT_ENV {
            cmd.env_remove(var);
        }
        let out = cmd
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

/// How increment branches are named.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Naming {
    /// `ohara/<id>/<n>`.
    Nested,
    /// `ohara/<id>-<n>`, when the working branch `ohara/<id>` must stay.
    Flat,
}

fn increment_branch(task: &TaskRecord, n: u32, naming: Naming) -> String {
    let id = task.id.to_string().to_lowercase();
    match naming {
        Naming::Nested => format!("ohara/{id}/{n}"),
        Naming::Flat => format!("ohara/{id}-{n}"),
    }
}

/// git cannot hold both `ohara/<id>` and `ohara/<id>/<n>`. When the working
/// branch sits exactly at the last increment, detach the worktree and drop it
/// (the increment branches carry its commits). When it is elsewhere, keep it
/// and name the increments flat instead, returning why.
fn choose_naming(
    git: &Git,
    task: &TaskRecord,
    last: &Increment,
) -> Result<(Naming, Option<String>)> {
    let Some(tip) = git.resolve(&task.branch) else {
        return Ok((Naming::Nested, None));
    };
    if tip != last.to {
        let why = format!(
            "branch {} is at {tip}, not at the last checkpoint {}; it was kept and the increments are named {}-<n>",
            task.branch, last.to, task.branch
        );
        return Ok((Naming::Flat, Some(why)));
    }
    git.detach_head()?;
    git.branch_delete(&task.branch)?;
    Ok((Naming::Nested, None))
}

/// Where the first draft PR goes, or why nothing may be pushed.
///
/// `--push` publishes only work built on a commit `origin` already has:
/// otherwise pushing increment 1 would also publish the user's unpushed
/// commits below it. The PR targets the remote branch that contains the
/// base: the source branch's upstream if it has one there, else the
/// remote's default branch, else any other remote branch that does.
fn pr_base(git: &Git, task: &TaskRecord) -> std::result::Result<String, String> {
    let listed = git.run(&[
        "for-each-ref",
        "--contains",
        &task.base_sha,
        "--format=%(refname:short)",
        "refs/remotes/origin/",
    ]);
    let own = format!("origin/{}", task.branch);
    let holders: Vec<String> = listed
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty() && *r != "origin/HEAD" && !r.starts_with(&own))
        .map(str::to_string)
        .collect();
    if holders.is_empty() {
        let short = &task.base_sha[..task.base_sha.len().min(12)];
        return Err(format!(
            "not pushed: the task's base commit {short} is not on origin, so pushing would also publish your unpushed commits; push the base first, then run the commands"
        ));
    }
    let upstream = task.source_branch.as_deref().and_then(|b| {
        let spec = format!("{b}@{{upstream}}");
        git.run(&["rev-parse", "--abbrev-ref", "--symbolic-full-name", &spec])
            .ok()
    });
    let default = git.default_branch().map(|d| format!("origin/{d}"));
    let pick = [upstream.map(|u| u.trim().to_string()), default]
        .into_iter()
        .flatten()
        .find(|r| holders.contains(r))
        .unwrap_or_else(|| holders[0].clone());
    Ok(pick.strip_prefix("origin/").unwrap_or(&pick).to_string())
}

/// Only `github.com` over https, `ssh://` or scp-style (`git@github.com:o/r`)
/// counts; look-alike hosts (`evil-github.com`, `github.com.evil`) do not.
fn is_github(url: &str) -> bool {
    let url = url.trim();
    let authority = match url.split_once("://") {
        Some((scheme, rest)) if scheme == "https" || scheme == "ssh" => {
            rest.split('/').next().unwrap_or_default()
        }
        Some(_) => return false,
        None => url.split(':').next().unwrap_or_default(),
    };
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default();
    host.eq_ignore_ascii_case("github.com")
}

/// Quote `arg` for display so a pasted command means what it runs.
fn quote(arg: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:=@+,".contains(c);
    if !arg.is_empty() && arg.chars().all(plain) {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn render((program, args): &(&str, Vec<String>)) -> String {
    let args: Vec<String> = args.iter().map(|a| quote(a)).collect();
    format!("{program} {}", args.join(" "))
}

/// First line of `s`, cut to `max` characters.
fn first_line(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or_default().trim();
    match line.chars().count() > max {
        true => format!("{}...", line.chars().take(max).collect::<String>()),
        false => line.to_string(),
    }
}

/// Harness-built PR title and body: the task's outcome, the increment's
/// facts and the harness-built `summary` (when given), never agent commit
/// text.
fn pr_text(
    task: &TaskRecord,
    inc: &Increment,
    total: usize,
    note: &Path,
    summary: Option<&str>,
) -> (String, String) {
    let title = format!(
        "ohara: {} (part {}/{total})",
        first_line(&task.outcome.0, 70),
        inc.n
    );
    let rounds: Vec<String> = inc.rounds.iter().map(u32::to_string).collect();
    let mut body = format!(
        "{}\n\nRounds: {}\nDiff: {} lines\n",
        task.outcome.0,
        rounds.join(", "),
        inc.lines
    );
    if inc.over_budget {
        body.push_str("Over the diff budget: yes (a single round exceeded it)\n");
    }
    body.push_str(&format!("\nHand-back notes: {}\n", note.display()));
    if let Some(summary) = summary {
        body.push_str("\n---\n\n");
        body.push_str(summary);
    }
    (title, cap_body(body))
}

/// Longest PR body sent (GitHub's own limit is 65,536 characters).
const BODY_MAX: usize = 50_000;

/// Cut `body` to [`BODY_MAX`] bytes (at a character boundary) and point at
/// the full summary.
fn cap_body(mut body: String) -> String {
    if body.len() <= BODY_MAX {
        return body;
    }
    let mut end = BODY_MAX;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    body.truncate(end);
    body.push_str("\n\n... truncated; see summary.md in the task directory for the rest.\n");
    body
}

/// The publish commands for one increment, as `(program, args)` pairs.
fn commands(branch: &str, base: &str, title: &str, body: &str) -> [(&'static str, Vec<String>); 2] {
    let owned = |a: &[&str]| a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
    [
        ("git", owned(&["push", "-u", "origin", branch])),
        (
            "gh",
            owned(&[
                "pr", "create", "--draft", "--base", base, "--head", branch, "--title", title,
                "--body", body,
            ]),
        ),
    ]
}

/// Create a branch at each increment's end, stacked in order, and publish
/// them.
///
/// Branches are `ohara/<id>/<n>` (the working branch `ohara/<id>` makes way
/// for them) or, when that branch is not at the last increment and so is
/// kept, `ohara/<id>-<n>`; each [`Delivery::note`] says why.
///
/// With [`PrMode::LocalOnly`], or a task created without `--push`, or no
/// GitHub `origin`, or a base commit `origin` does not have yet, nothing
/// leaves the machine: each [`Delivery`] carries the exact `git push` / `gh pr
/// create --draft` commands to run (and, for an unpushed base, a note saying
/// why). Otherwise each branch is pushed and a draft PR is opened against the
/// previous branch (the first against the remote branch holding the base:
/// the source branch's upstream, else the default branch). A failed push or `gh` call is
/// logged and leaves that delivery's commands for the user. Re-running is
/// idempotent.
pub fn publish(
    git: &Git,
    task: &TaskRecord,
    increments: &[Increment],
    pr: PrMode,
    outward: &dyn Outward,
) -> Result<Vec<Delivery>> {
    publish_with(git, task, increments, pr, outward, None)
}

/// [`publish`], with the harness-built hand-back `summary` appended to every
/// draft PR body.
pub fn publish_with(
    git: &Git,
    task: &TaskRecord,
    increments: &[Increment],
    pr: PrMode,
    outward: &dyn Outward,
    summary: Option<&str>,
) -> Result<Vec<Delivery>> {
    let Some(last) = increments.last() else {
        return Ok(Vec::new());
    };
    let (naming, mut note) = choose_naming(git, task, last)?;
    let mut github = pr == PrMode::Draft
        && task.push
        && git.remote_url("origin").is_some_and(|url| is_github(&url));
    let notes = git
        .cwd()
        .parent()
        .map(|dir| dir.join("handback.txt"))
        .unwrap_or_default();
    let mut base = git.default_branch().unwrap_or_else(|| "main".to_string());
    if github {
        match pr_base(git, task) {
            Ok(b) => base = b,
            Err(why) => {
                tracing::warn!(task = %task.id, "{why}");
                github = false;
                note = Some(match note {
                    Some(n) => format!("{n}; {why}"),
                    None => why,
                });
            }
        }
    }
    let mut out = Vec::new();
    let mut pushing = github;
    for inc in increments {
        let branch = increment_branch(task, inc.n, naming);
        git.branch_force(&branch, &inc.to)?;
        let (title, body) = pr_text(task, inc, increments.len(), &notes, summary);
        let cmds = commands(&branch, &base, &title, &body);
        let mut delivery = Delivery {
            branch: branch.clone(),
            pr_url: None,
            commands: cmds.iter().map(render).collect(),
            note: note.clone(),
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
    let url = out.lines().last().unwrap_or_default().trim();
    let looks_like_url = url.starts_with("https://") && !url.contains(char::is_whitespace);
    if !looks_like_url {
        return Err(Error::Runtime(format!("gh printed no PR URL: {url:?}")));
    }
    Ok(url.to_string())
}
