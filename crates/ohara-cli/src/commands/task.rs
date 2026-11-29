//! `ohara task`: run an outcome-driven harness task (plan-34, phase 1).
//!
//! `ohara task "<outcome>" --for 2h` drafts a contract in the task's own
//! worktree and asks for approval; once approved, the supervisor runs the
//! task in the foreground. `stop`, `resume`, `list`, `show` and `review` manage
//! tasks afterwards.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use approve::SANDBOX_WARNING;
use chrono::Utc;
use clap::{Args as ClapArgs, Subcommand};
use ohara_core::task::{TaskId, TaskStore};
use ohara_harness::agent::build::runner_from_config;
use ohara_harness::agent::roles::RoleRunner;
use ohara_harness::config::HarnessConfig;
use ohara_storage::harness::SqliteTaskStore;

/// `ohara task approve`.
pub mod approve;
/// Budget parsing (`--for`, `--until`).
pub mod clock;
/// `ohara task "<outcome>"`.
pub mod create;
/// `ohara task review`.
pub mod review;
/// Foreground supervision, `stop` and `resume`.
pub mod supervise;
/// `ohara task list` / `show`.
pub mod view;

use clock::{parse_duration, parse_until, Budget};
use create::CreateOpts;

/// Arguments for `ohara task`.
#[derive(ClapArgs, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Args {
    /// What the task should achieve.
    pub outcome: Option<String>,
    /// Time budget counted from approval, e.g. `2h`, `90m`, `1h30m`.
    #[arg(long = "for", value_name = "DURATION", conflicts_with = "until")]
    pub for_duration: Option<String>,
    /// Absolute deadline: an RFC 3339 timestamp or `HH:MM` today.
    #[arg(long, value_name = "TIME")]
    pub until: Option<String>,
    /// Workflow to follow.
    #[arg(long, default_value = "feature")]
    pub workflow: String,
    /// Repository to work on.
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,
    /// Draft the contract and exit; approve later with `ohara task approve`.
    #[arg(long)]
    pub detach: bool,
    /// Let hand-back push increment branches and open draft PRs (needs `git`
    /// and `gh` credentials). Without it, only local branches are created.
    #[arg(long)]
    pub push: bool,
    /// Cost ceiling: cents (`500`) or dollars (`$5`, `$5.25`). Defaults to
    /// `[budget] cost_ceiling_cents` in `$OHARA_HOME/config.toml`.
    #[arg(long, value_name = "CENTS|$DOLLARS")]
    pub max_cost: Option<String>,
    /// Manage existing tasks.
    #[command(subcommand)]
    pub command: Option<TaskCmd>,
}

/// `ohara task <subcommand>`.
#[derive(Subcommand, Debug)]
pub enum TaskCmd {
    /// Approve a drafted contract and start the task.
    Approve {
        /// Task id.
        id: String,
        /// Edit the contract in `$EDITOR` before approving.
        #[arg(long)]
        edit: bool,
    },
    /// Stop a task; a running supervisor hands back at the last checkpoint
    /// (an interrupted one hands back on `resume`).
    Stop {
        /// Task id.
        id: String,
    },
    /// Resume an interrupted or stopped task from its last checkpoint (past
    /// its deadline: hand back at once).
    Resume {
        /// Task id.
        id: String,
    },
    /// List tasks.
    List {
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Rule on a finished task's settled decisions (upheld / overturned).
    Review {
        /// Task id.
        id: String,
        /// Apply verdicts from a JSON file instead of prompting: a list of
        /// `{"decision_id": ..., "verdict": "upheld"|"overturned", "note": ...}`.
        #[arg(long, value_name = "FILE")]
        json: Option<PathBuf>,
    },
    /// Show one task.
    Show {
        /// Task id.
        id: String,
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
}

/// Runs `f` (blocking git/process work) off the async runtime.
pub(crate) async fn blocking<T, E>(f: impl FnOnce() -> Result<T, E> + Send + 'static) -> Result<T>
where
    T: Send + 'static,
    E: Into<anyhow::Error> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .context("background task panicked")?
        .map_err(Into::into)
}

/// `$OHARA_HOME/tasks/<id>`, always absolute: git runs from the repo while
/// file operations resolve against the CLI's cwd, so a relative
/// `OHARA_HOME` would otherwise split the two.
pub(crate) fn task_dir(id: &TaskId) -> Result<PathBuf> {
    task_dir_in(&ohara_core::paths::ohara_home()?, id)
}

/// [`task_dir`] for an explicit `home` (pure: no environment access).
fn task_dir_in(home: &Path, id: &TaskId) -> Result<PathBuf> {
    let home =
        std::path::absolute(home).context("resolving OHARA_HOME against the current directory")?;
    Ok(home.join("tasks").join(id.to_string()))
}

/// The task's git worktree.
pub(crate) fn worktree_path(id: &TaskId) -> Result<PathBuf> {
    Ok(task_dir(id)?.join("worktree"))
}

/// Hash of the contract exactly as `create` displayed it.
pub(crate) fn shown_path(id: &TaskId) -> Result<PathBuf> {
    Ok(task_dir(id)?.join("contract.shown"))
}

/// The drafted (not yet frozen) contract.
pub(crate) fn pending_path(id: &TaskId) -> Result<PathBuf> {
    Ok(task_dir(id)?.join("contract.pending.toml"))
}

/// The budget the flags ask for; exactly one of `--for` / `--until`.
pub fn resolve_budget(args: &Args, now: chrono::DateTime<Utc>) -> Result<Budget> {
    match (&args.for_duration, &args.until) {
        (Some(d), None) => Ok(Budget::For(parse_duration(d)?)),
        (None, Some(u)) => parse_until(u, now),
        _ => bail!("give a time budget: --for <duration> or --until <time>"),
    }
}

/// Asks the user a question and returns the lowercased answer.
pub type Ask<'a> = dyn FnMut(&str) -> Result<String> + 'a;

/// What an [`Ask`] returns when a signal interrupted the prompt.
#[derive(Debug)]
pub struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted")
    }
}

impl std::error::Error for Interrupted {}

/// Ask `question` on stdin (answer trimmed and lowercased), in a way that
/// a SIGINT, SIGTERM or SIGHUP interrupts.
///
/// Drafting registered tokio handlers for these signals, and tokio never
/// restores their default action, so a plain blocking read would ignore
/// them. The line is read on its own thread while a task waits for a
/// signal; whichever comes first answers. On a signal the reader thread is
/// left blocked on stdin and ends with the process.
fn signal_ask(question: &str) -> Result<String> {
    print!("{question} ");
    std::io::stdout().flush()?;
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = tx.clone();
    std::thread::spawn(move || {
        let mut line = String::new();
        let read = std::io::stdin().lock().read_line(&mut line).map(|_| line);
        let _ = reader.send(Some(read));
    });
    let watcher = tokio::spawn(async move {
        supervise::shutdown().await;
        let _ = tx.send(None);
    });
    let got = rx.recv();
    watcher.abort();
    match got {
        Ok(Some(read)) => Ok(read?.trim().to_lowercase()),
        _ => Err(Interrupted.into()),
    }
}

/// Ask `question` on stdin and keep the answer as typed (verdict notes).
fn stdin_line(question: &str) -> Result<String> {
    print!("{question} ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

/// The create flow: draft, show the contract, then (unless `--detach`) ask
/// for approval through `ask`. Returns the task as it stands afterwards.
pub async fn create_flow(
    store: &dyn TaskStore,
    runner: &RoleRunner,
    args: Args,
    now: chrono::DateTime<Utc>,
    out: &mut dyn Write,
    ask: &mut Ask<'_>,
) -> Result<ohara_core::task::TaskRecord> {
    let Some(outcome) = args.outcome.clone() else {
        bail!("give an outcome: ohara task \"<outcome>\" --for 2h");
    };
    let budget = resolve_budget(&args, now)?;
    let max_cost = match &args.max_cost {
        Some(c) => Some(clock::parse_cost(c)?),
        None => HarnessConfig::default_cost_ceiling_default()?,
    };
    let opts = CreateOpts {
        outcome,
        budget,
        workflow: args.workflow,
        repo: args.repo,
        push: args.push,
        max_cost,
    };
    let task = create::create_until(store, runner, opts, now, supervise::shutdown()).await?;
    writeln!(out, "task {} drafted", task.id)?;
    writeln!(out, "{}", std::fs::read_to_string(pending_path(&task.id)?)?)?;
    writeln!(out, "{SANDBOX_WARNING}")?;
    if let (_, Some(note)) = clock::split_detail(task.detail.as_deref()) {
        writeln!(out, "note: {note}")?;
    }
    if args.detach {
        writeln!(out, "ohara task approve {}", task.id)?;
        return Ok(task);
    }
    let answer = match ask("Approve? [y/e(dit)/n]") {
        Err(e) if e.is::<Interrupted>() => {
            note_interrupted(store, &task).await?;
            bail!(
                "interrupted at the approval prompt; task {} is still awaiting approval: \
                 ohara task approve {}",
                task.id,
                task.id
            );
        }
        other => other?,
    };
    let edit = match answer.as_str() {
        "y" => false,
        "e" => true,
        _ => {
            writeln!(
                out,
                "not approved; run `ohara task approve {}` when ready",
                task.id
            )?;
            return Ok(task);
        }
    };
    approve_and_report(store, &task.id, edit, out).await
}

/// Note on an awaiting-approval `task` that its approval prompt was
/// interrupted, keeping a pending `--for` budget intact.
async fn note_interrupted(
    store: &dyn TaskStore,
    task: &ohara_core::task::TaskRecord,
) -> Result<()> {
    const NOTE: &str = "approval prompt interrupted";
    let (budget, note) = clock::split_detail(task.detail.as_deref());
    let note = match note {
        Some(n) => format!("{n}; {NOTE}"),
        None => NOTE.to_string(),
    };
    let detail = match budget {
        Some(d) => clock::encode_for(d, Some(&note)),
        None => note,
    };
    let mut t = task.clone();
    t.detail = Some(detail);
    store
        .update_task_if(&t, ohara_core::task::TaskState::AwaitingApproval)
        .await?;
    Ok(())
}

async fn approve_and_report(
    store: &dyn TaskStore,
    id: &TaskId,
    edit: bool,
    out: &mut dyn Write,
) -> Result<ohara_core::task::TaskRecord> {
    let mut editor = approve::run_editor;
    let ed: Option<&mut approve::Editor<'_>> = if edit { Some(&mut editor) } else { None };
    let t = approve::approve(store, id, Utc::now(), ed).await?;
    let frozen = approve::load_frozen_contract(&t).await?;
    write!(out, "{}", approve::approval_report(&t, &frozen))?;
    Ok(t)
}

async fn get(store: &SqliteTaskStore, id: &str) -> Result<ohara_core::task::TaskRecord> {
    let id: TaskId = id.parse()?;
    store
        .get_task(&id)
        .await?
        .with_context(|| format!("no task {id}"))
}

fn config_runner() -> Result<RoleRunner> {
    Ok(runner_from_config(&HarnessConfig::load_default()?)?)
}

/// Run the supervisor in the foreground when `task` is running.
async fn supervise_if_running(
    store: Arc<SqliteTaskStore>,
    task: &ohara_core::task::TaskRecord,
) -> Result<()> {
    if task.state != ohara_core::task::TaskState::Running {
        return Ok(());
    }
    let mut out = std::io::stdout();
    supervise::supervise(store, config_runner()?, &task.id, &mut out)
        .await
        .map(|_| ())
}

/// Entry point for `ohara task`.
pub async fn run(args: Args) -> Result<()> {
    let store = Arc::new(SqliteTaskStore::open_default().await?);
    let now = Utc::now();
    match args.command {
        None => {
            let runner = config_runner()?;
            let mut out = std::io::stdout();
            let t = create_flow(&*store, &runner, args, now, &mut out, &mut signal_ask).await?;
            supervise_if_running(store, &t).await
        }
        Some(TaskCmd::Approve { id, edit }) => {
            let id: TaskId = id.parse()?;
            let t = approve_and_report(&*store, &id, edit, &mut std::io::stdout()).await?;
            supervise_if_running(store, &t).await
        }
        Some(TaskCmd::Stop { id }) => {
            let id: TaskId = id.parse()?;
            let before = get(&store, &id.to_string()).await?;
            supervise::stop(&*store, &id, now).await?;
            println!("{}", supervise::stop_message(&before, now));
            Ok(())
        }
        Some(TaskCmd::Resume { id }) => {
            let id: TaskId = id.parse()?;
            let t = supervise::prepare_resume(&*store, &id, now).await?;
            supervise_if_running(store, &t).await
        }
        Some(TaskCmd::List { json }) => {
            let tasks = store.list_tasks().await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&tasks)?);
                return Ok(());
            }
            print!("{}", view::render_list(&tasks, now));
            Ok(())
        }
        Some(TaskCmd::Review { id, json }) => {
            let id: TaskId = id.parse()?;
            let n = match json {
                Some(file) => {
                    let text = std::fs::read_to_string(&file)
                        .with_context(|| format!("reading {}", file.display()))?;
                    review::apply_json(&*store, &id, &text).await?
                }
                None => {
                    let mut out = std::io::stdout();
                    review::review_interactive(&*store, &id, &mut out, &mut stdin_line).await?
                }
            };
            println!("{n} verdict(s) recorded");
            if n > 0 {
                review::regenerate_reports(&*store, &id).await?;
                println!("summary.md and review.html updated");
            }
            Ok(())
        }
        Some(TaskCmd::Show { id, json }) => {
            let t = get(&store, &id).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&t)?);
                return Ok(());
            }
            print!("{}", {
                let (exists, increments) = view::branch_state(&t);
                view::render_task(&t, now, exists, &increments)
            });
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_dir_is_absolute_for_a_relative_ohara_home() {
        let dir = task_dir_in(Path::new("relative-state"), &TaskId::new()).unwrap();
        assert!(dir.is_absolute(), "{}", dir.display());
        assert!(dir.starts_with(std::env::current_dir().unwrap()));
    }
}
