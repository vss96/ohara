//! The supervisor: drives an approved task through build rounds to its
//! outcome.

use std::sync::Arc;
use std::time::Duration;

use ohara_core::task::{TaskId, TaskState, TaskStore};

use crate::agent::roles::RoleRunner;
use crate::error::{Error, Result};
use crate::git::Git;

/// Phases of the phase-1 supervisor (spec §13 subset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The builder agent works on the task worktree.
    Build,
    /// The round's changes are checked against protected paths and tests.
    Guard,
    /// The round becomes a checkpoint commit.
    Commit,
    /// Contract scripts run against the checkpoint.
    CheckContract,
    /// The task ends and its branch is left at the last checkpoint.
    HandBack,
}

/// Runs one task's round loop.
pub struct Supervisor {
    store: Arc<dyn TaskStore>,
    runner: RoleRunner,
    git: Git,
    heartbeat_every: Duration,
}

impl Supervisor {
    /// A supervisor over `store`, running agents through `runner` in the task
    /// worktree `git` is rooted at.
    pub fn new(store: Arc<dyn TaskStore>, runner: RoleRunner, git: Git) -> Self {
        Self {
            store,
            runner,
            git,
            heartbeat_every: Duration::from_secs(10),
        }
    }

    /// Override the heartbeat interval (tests).
    pub fn with_heartbeat_every(mut self, every: Duration) -> Self {
        self.heartbeat_every = every;
        self
    }

    /// Drive task `id` until it hands back; returns its final state.
    pub async fn run(&self, id: &TaskId) -> Result<TaskState> {
        let _ = (&self.store, &self.runner, &self.git, self.heartbeat_every);
        Err(Error::Runtime(format!(
            "supervisor not implemented for {id}"
        )))
    }
}
