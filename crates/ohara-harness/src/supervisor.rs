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
mod phases;
mod prompt;
mod records;
mod resume;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use ohara_core::task::{ContractHash, StepRecord, TaskId, TaskState, TaskStore};

use crate::agent::roles::RoleRunner;
use crate::contract::check::CheckReport;
use crate::contract::freeze::load_frozen;
use crate::contract::Contract;
use crate::decisions::mcp_config_for;
use crate::error::{Error, Result};
use crate::git::Git;

use clock::{Clock, Heartbeat};

/// How often a running supervisor writes the task heartbeat.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(10);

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
    /// Last guarded, committed checkpoint (or the task's base commit).
    checkpoint: String,
    /// The previous round's check, fed to the next builder prompt.
    last_check: Option<CheckReport>,
    /// The final builder step of the current round.
    builder: Option<StepRecord>,
    /// Tree the guard approved this round.
    tree: Option<String>,
    /// Consecutive rounds whose builder never completed.
    failed_builds: u32,
}

impl Run {
    fn next_round(&mut self) {
        self.round += 1;
        self.builder = None;
        self.tree = None;
    }
}

/// Runs one task's round loop.
pub struct Supervisor {
    store: Arc<dyn TaskStore>,
    runner: RoleRunner,
    git: Git,
    heartbeat_every: Duration,
}

/// Run blocking `git`/process work off the async runtime.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Runtime(format!("blocking task failed: {e}")))?
}

/// Put the worktree back at `sha`: clear index flags that hide files from
/// git, reset hard, and remove untracked files (ignored files are kept).
fn reset_to(git: &Git, sha: &str) -> Result<()> {
    let hidden = git.hidden_files()?;
    // `update-index` honours only the last mark flag, so one call per flag.
    for flag in ["--no-skip-worktree", "--no-assume-unchanged"] {
        if hidden.is_empty() {
            break;
        }
        let mut args = vec!["update-index", flag, "--"];
        args.extend(hidden.iter().map(String::as_str));
        git.run(&args)?;
    }
    git.reset_hard(sha)?;
    git.clean()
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
        }
    }

    /// Override the heartbeat interval (default 10 s).
    pub fn with_heartbeat_every(mut self, every: Duration) -> Self {
        self.heartbeat_every = every;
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
        let task = self.task(id).await?;
        if task.state != TaskState::Running {
            return Ok(task.state);
        }
        let hash = task
            .contract_hash
            .ok_or_else(|| Error::Contract(format!("task {id} has no frozen contract")))?;
        let (git, tid) = (self.git.clone(), *id);
        let (contract, _) = blocking(move || load_frozen(&git, &tid, &hash)).await?;
        let task_dir = self
            .git
            .cwd()
            .parent()
            .ok_or_else(|| Error::Config("task worktree has no parent directory".into()))?
            .to_path_buf();
        let _heartbeat = Heartbeat::start(self.store.clone(), *id, self.heartbeat_every);
        let (round, checkpoint) = self.prepare(&task).await?;
        let mut run = Run {
            id: *id,
            clock: Clock::new(&task, &contract),
            contract,
            hash,
            mcp_config: Some(mcp_config_for(id, &task_dir)?),
            task_dir,
            round,
            checkpoint,
            last_check: None,
            builder: None,
            tree: None,
            failed_builds: 0,
        };
        tracing::info!(task = %id, round, checkpoint = %run.checkpoint, "supervisor starting");
        let end = self.drive(&mut run).await?;
        self.hand_back(&run, end).await
    }

    /// The round loop. Stop and the clock are checked before every phase but
    /// `HandBack`, so a satisfied contract is never turned into a timeout.
    async fn drive(&self, run: &mut Run) -> Result<End> {
        let mut phase = Phase::Build;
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

    /// Leave the branch at the last checkpoint, reject what the unfinished
    /// round proposed, and record the final state.
    async fn hand_back(&self, run: &Run, end: End) -> Result<TaskState> {
        let (git, sha) = (self.git.clone(), run.checkpoint.clone());
        blocking(move || reset_to(&git, &sha)).await?;
        let reason = format!("round abandoned: {}", end.reason());
        self.reject_proposed(&run.id, |_| true, &reason).await?;
        let now = Utc::now();
        let task = self
            .mutate(&run.id, |t| {
                match &end {
                    End::Succeeded => t.state = TaskState::Succeeded,
                    End::TimedOut(why) => {
                        t.state = TaskState::TimedOut;
                        t.detail = Some((*why).to_string());
                    }
                    End::Aborted(why) => {
                        t.state = TaskState::Aborted;
                        t.detail = Some(why.clone());
                    }
                    End::Halted(_) => {}
                }
                t.finished_at = t.finished_at.or(Some(now));
            })
            .await?;
        tracing::info!(
            task = %run.id,
            state = task.state.as_str(),
            checkpoint = %run.checkpoint,
            "handed back"
        );
        Ok(task.state)
    }
}
