//! The supervisor: drives an approved task through build rounds to its
//! outcome.
//!
//! Each round runs `Build → Guard → Commit → CheckContract` from the last
//! checkpoint. Between phases the supervisor re-reads the task: a `stop`, a
//! passed deadline or a spent cost ceiling ends the run at `HandBack`, which
//! leaves the task branch at the last checkpoint. Every run starts by
//! resuming: the worktree is reset to the newest checkpoint and any step left
//! `Running` by a crashed supervisor is marked `Aborted`.

mod clock;
mod deliver;
mod git_config;
pub(crate) mod isolation;
mod phases;
mod prompt;
mod records;
mod resume;

pub use deliver::{HANDBACK_BRANCHES, HANDBACK_NOTE, LAST_CHECK, REVIEW_HTML, SUMMARY};

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use ohara_core::task::{ContractHash, StepRecord, TaskId, TaskState, TaskStore};

use crate::agent::roles::RoleRunner;
use crate::contract::check::SavedCheck;
use crate::contract::freeze::load_frozen;
use crate::contract::Contract;
use crate::decisions::mcp_config_for;
use crate::error::{Error, Result};
use crate::git::Git;
use crate::handback::{Outward, SystemOutward};

use clock::{Clock, Heartbeat};
use isolation::Baseline;

/// How often a running supervisor writes the task heartbeat.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(10);
/// How often a running build checks for `ohara task stop`.
const STOP_POLL: Duration = Duration::from_secs(5);

/// Phases of the phase-1 supervisor (the spec §13 subset; later phases
/// extend this additively).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The builder agent works in the task worktree.
    Build,
    /// The round's changes are checked against protected paths and tests.
    Guard,
    /// The round becomes a checkpoint commit.
    Commit,
    /// Contract scripts run against the checkpoint; decisions settle.
    CheckContract,
    /// The task ends with its branch at the last checkpoint.
    HandBack,
}

/// Why a run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    /// The contract is satisfied.
    Succeeded,
    /// The clock ran out: `"deadline"` or `"cost ceiling"`.
    TimedOut(&'static str),
    /// The supervisor gave up (e.g. the builder keeps failing).
    Aborted(String),
    /// Something outside the supervisor (`ohara task stop`) moved the task
    /// out of `Running`; that state is kept.
    Halted(TaskState),
}

impl End {
    fn reason(&self) -> String {
        match self {
            End::Succeeded => "succeeded".to_string(),
            End::TimedOut(why) => (*why).to_string(),
            End::Aborted(why) => why.clone(),
            End::Halted(state) => state.as_str().to_string(),
        }
    }
}

/// Where the state machine goes next.
enum Next {
    To(Phase),
    Done(End),
}

/// State of one supervisor run of one task.
struct Run {
    id: TaskId,
    contract: Contract,
    hash: ContractHash,
    task_dir: PathBuf,
    clock: Clock,
    mcp_config: Option<PathBuf>,
    /// Current build round (>= 1; round 0 is contract drafting).
    round: u32,
    /// Highest round number used before this run started; new rounds go
    /// past it.
    used: u32,
    /// Last guarded, committed checkpoint (or the task's base commit).
    checkpoint: String,
    /// The ref `HEAD` must be attached to (the task branch), or `None` when
    /// the harness works detached (the branch made way for increments at an
    /// earlier hand-back). Checkpoints only ever advance this.
    head: Option<String>,
    /// The previous round's check, fed to the next builder prompt.
    last_check: Option<SavedCheck>,
    /// The final builder step of the current round.
    builder: Option<StepRecord>,
    /// Tree the guard approved this round.
    tree: Option<String>,
    /// Consecutive rounds whose builder never completed.
    failed_builds: u32,
    /// Git metadata and ignored files as they were before this round's build.
    baseline: Option<Baseline>,
}

impl Run {
    fn next_round(&mut self) {
        self.round = self.round.max(self.used) + 1;
        self.builder = None;
        self.tree = None;
        self.baseline = None;
    }
}

/// Runs one task's round loop.
pub struct Supervisor {
    store: Arc<dyn TaskStore>,
    runner: RoleRunner,
    git: Git,
    heartbeat_every: Duration,
    stop_poll: Duration,
    outward: Arc<dyn Outward>,
    diff_budget: u32,
}

/// Run blocking `git`/process work off the async runtime.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Runtime(format!("blocking task failed: {e}")))?
}

/// Put the worktree back at `sha`: re-point `HEAD` at what the harness owns
/// (`head`, see [`Git::set_head`]) so an agent's `git switch` can never make
/// the reset move someone else's branch, clear index flags that hide files
/// from git, reset hard, and remove untracked files (ignored files are kept).
pub(crate) fn reset_to(git: &Git, head: Option<&str>, sha: &str) -> Result<()> {
    git.set_head(head, sha)?;
    let hidden = git.hidden_files()?;
    // `update-index` honours only the last mark flag, so one call per flag.
    let flags: &[&str] = match hidden.is_empty() {
        true => &[],
        false => &["--no-skip-worktree", "--no-assume-unchanged"],
    };
    for flag in flags {
        let mut args = vec!["update-index", flag, "--"];
        args.extend(hidden.iter().map(String::as_str));
        git.run(&args)?;
    }
    git.reset_hard(sha)?;
    git.clean()
}

/// Undo a round: restore git metadata and drop new ignored files (when a
/// pre-build baseline exists), then [`reset_to`] the checkpoint.
pub(crate) fn unwind(
    git: &Git,
    baseline: Option<&Baseline>,
    head: Option<&str>,
    sha: &str,
) -> Result<()> {
    if let Some(b) = baseline {
        b.restore_meta()?;
        b.remove_new_ignored(git)?;
    }
    reset_to(git, head, sha)
}

impl Supervisor {
    /// A supervisor over `store`, running agents through `runner` in the task
    /// worktree `git` is rooted at (`$OHARA_HOME/tasks/<id>/worktree`; its
    /// parent directory holds transcripts and logs).
    pub fn new(store: Arc<dyn TaskStore>, runner: RoleRunner, git: Git) -> Self {
        Self {
            store,
            runner,
            git,
            heartbeat_every: HEARTBEAT_EVERY,
            stop_poll: STOP_POLL,
            outward: Arc::new(SystemOutward),
            diff_budget: 0,
        }
    }

    /// Override the heartbeat interval (default 10 s).
    pub fn with_heartbeat_every(mut self, every: Duration) -> Self {
        self.heartbeat_every = every;
        self
    }

    /// Maximum diff size per increment in lines (the workflow's
    /// `diff_budget_lines`); 0, the default, means one increment per run.
    pub fn with_diff_budget(mut self, lines: u32) -> Self {
        self.diff_budget = lines;
        self
    }

    /// How often a running build checks whether the task was stopped
    /// (default 5 s).
    pub fn with_stop_poll(mut self, every: Duration) -> Self {
        self.stop_poll = every;
        self
    }

    /// Replace the runner of outward commands (`git push`, `gh`).
    pub fn with_outward(mut self, outward: Arc<dyn Outward>) -> Self {
        self.outward = outward;
        self
    }

    /// Drive task `id` until it hands back and return its final state.
    ///
    /// A task that is not `Running` is returned as is. Otherwise the run
    /// resumes from the last checkpoint (see the module docs), heartbeats
    /// while it works, and ends `Succeeded`, `TimedOut` (`detail` is
    /// `"deadline"` or `"cost ceiling"`), `Aborted`, or in whatever state
    /// `stop` set.
    pub async fn run(&self, id: &TaskId) -> Result<TaskState> {
        self.supervise(id, TaskState::Running).await
    }

    /// Hand back a `Stopped` task that no supervisor runs (its supervisor
    /// died, or was interrupted before handing back): undo the interrupted
    /// round and deliver the last checkpoint. No agent runs and no check is
    /// started, since `drive` sees the stop before its first phase. A task in
    /// any other state is returned as is.
    pub async fn hand_back_stopped(&self, id: &TaskId) -> Result<TaskState> {
        self.supervise(id, TaskState::Stopped).await
    }

    /// [`Self::run`] for a task in state `from`.
    async fn supervise(&self, id: &TaskId, from: TaskState) -> Result<TaskState> {
        let task = self.task(id).await?;
        if task.state != from {
            return Ok(task.state);
        }
        let frozen = match task.contract_hash {
            Some(hash) => {
                let (git, tid) = (self.git.clone(), *id);
                blocking(move || load_frozen(&git, &tid, &hash).map(|(c, _)| (c, hash))).await
            }
            None => Err(Error::Contract(format!(
                "task {id} has no frozen contract (never approved)"
            ))),
        };
        let (contract, hash) = match frozen {
            Ok(frozen) => frozen,
            Err(e @ Error::Contract(_)) => {
                // A missing or altered frozen contract: never run agents.
                tracing::warn!(task = %id, error = %e, "frozen contract unusable; aborting");
                let state = self
                    .finish(id, TaskState::Aborted, Some(e.to_string()))
                    .await?;
                self.store.clear_heartbeat(id).await?;
                return Ok(state);
            }
            Err(e) => return Err(e),
        };
        let task_dir = self
            .git
            .cwd()
            .parent()
            .ok_or_else(|| Error::Config("task worktree has no parent directory".into()))?
            .to_path_buf();
        let heartbeat = Heartbeat::start(self.store.clone(), *id, self.heartbeat_every);
        let start = self.prepare(&task, &task_dir).await?;
        let first = match start.recheck {
            Some(_) => Phase::CheckContract,
            None => Phase::Build,
        };
        let (round, checkpoint) = (start.round, start.checkpoint);
        let mut run = Run {
            id: *id,
            clock: Clock::new(&task, &contract),
            contract,
            hash,
            mcp_config: Some(mcp_config_for(id, &task_dir)?),
            task_dir,
            round,
            used: start.used,
            checkpoint,
            head: start.head,
            last_check: None,
            builder: start.recheck,
            tree: None,
            failed_builds: 0,
            baseline: start.baseline,
        };
        tracing::info!(task = %id, round, checkpoint = %run.checkpoint, "supervisor starting");
        let end = self.drive(&mut run, first).await?;
        let state = self.hand_back(&run, end).await?;
        // No supervisor runs the task any more: `resume` may start at once.
        heartbeat.stop().await;
        self.store.clear_heartbeat(id).await?;
        Ok(state)
    }

    /// The round loop. Stop and the clock are checked before every phase but
    /// `HandBack`, so a satisfied contract is never turned into a timeout.
    async fn drive(&self, run: &mut Run, first: Phase) -> Result<End> {
        let mut phase = first;
        loop {
            if phase == Phase::HandBack {
                return Ok(End::Succeeded);
            }
            if let Some(end) = self.interrupted(run).await? {
                return Ok(end);
            }
            tracing::debug!(task = %run.id, round = run.round, ?phase, "phase");
            let next = match phase {
                Phase::Build => self.build(run).await?,
                Phase::Guard => self.guard_round(run).await?,
                Phase::Commit => self.commit_round(run).await?,
                Phase::CheckContract => self.check_round(run).await?,
                Phase::HandBack => Next::To(Phase::HandBack),
            };
            phase = match next {
                Next::To(p) => p,
                Next::Done(end) => return Ok(end),
            };
        }
    }

    /// `Some` when the run must hand back now: the task left `Running`, the
    /// deadline passed, or the cost ceiling is spent.
    async fn interrupted(&self, run: &Run) -> Result<Option<End>> {
        let task = self.task(&run.id).await?;
        if task.state != TaskState::Running {
            return Ok(Some(End::Halted(task.state)));
        }
        Ok(run
            .clock
            .expired(Utc::now(), task.cost_spent)
            .map(End::TimedOut))
    }

    /// [`unwind`] the current round back to the run's checkpoint.
    async fn unwind_round(&self, run: &Run) -> Result<()> {
        let (git, sha, base, head) = (
            self.git.clone(),
            run.checkpoint.clone(),
            run.baseline.clone(),
            run.head.clone(),
        );
        blocking(move || unwind(&git, base.as_ref(), head.as_deref(), &sha)).await
    }

    /// Leave the branch at the last checkpoint, reject what the unfinished
    /// round proposed, and record the final state.
    async fn hand_back(&self, run: &Run, end: End) -> Result<TaskState> {
        self.unwind_round(run).await?;
        let reason = format!("round abandoned: {}", end.reason());
        self.reject_proposed(&run.id, |_| true, &reason).await?;
        let state = match end {
            End::Succeeded => self.finish(&run.id, TaskState::Succeeded, None).await?,
            End::TimedOut(why) => {
                self.finish(&run.id, TaskState::TimedOut, Some(why.to_string()))
                    .await?
            }
            End::Aborted(why) => self.finish(&run.id, TaskState::Aborted, Some(why)).await?,
            End::Halted(state) => self.stamp_finished(&run.id, state).await?,
        };
        self.deliver(run).await;
        tracing::info!(
            task = %run.id,
            state = state.as_str(),
            checkpoint = %run.checkpoint,
            "handed back"
        );
        Ok(state)
    }
}
