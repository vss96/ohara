//! The round's phases: Build, Guard, Commit and CheckContract.

use chrono::Utc;
use ohara_core::task::{CostCents, Role, RuntimeName, StepRecord, StepState};

use super::clock::{COST_CEILING, DEADLINE};
use super::deliver::LAST_CHECK;
use super::isolation::Baseline;
use super::resume::BASELINE_FILE;
use super::{blocking, prompt, unwind, End, Next, Phase, Run, Supervisor};
use crate::agent::{AgentRequest, AgentStatus};
use crate::contract::check::{check, SavedCheck};
use crate::decisions::{settle_round, Settlement};
use crate::error::Result;
use crate::git::Git;
use crate::guard::{guard, Violation};

/// Consecutive rounds whose builder never completes (every runtime failed)
/// before the task is aborted.
const MAX_FAILED_BUILDS: u32 = 3;

fn describe(v: &Violation) -> String {
    match v {
        Violation::ProtectedPathChanged(p) => format!("protected path changed: {}", p.display()),
        Violation::TestFileDeleted(p) => format!("test file deleted: {}", p.display()),
        Violation::TestsIgnored { file, added } => {
            format!("{added} ignore marker(s) added in {}", file.display())
        }
        Violation::TestCountDropped {
            file,
            before,
            after,
        } => format!(
            "tests in {} dropped from {before} to {after}",
            file.display()
        ),
        Violation::AssertionsDropped {
            file,
            before,
            after,
        } => format!(
            "assertions in {} dropped from {before} to {after}",
            file.display()
        ),
    }
}

/// Why the committed checkpoint `sha` cannot be trusted, if it cannot: the
/// worktree must be clean, no file may be hidden from git by index flags, and
/// the commit must hold exactly the tree the guard inspected.
fn untrusted_commit(git: &Git, sha: &str, guarded: &str) -> Result<Option<String>> {
    let status = git.status_porcelain()?;
    if !status.trim().is_empty() {
        let first: Vec<&str> = status.lines().take(5).collect();
        return Ok(Some(format!(
            "worktree not clean after commit: {}",
            first.join("; ")
        )));
    }
    let hidden = git.hidden_files()?;
    if !hidden.is_empty() {
        return Ok(Some(format!(
            "files hidden by skip-worktree/assume-unchanged: {}",
            hidden.join(", ")
        )));
    }
    if git.tree_of(sha)? != guarded {
        return Ok(Some("committed tree differs from the guarded tree".into()));
    }
    Ok(None)
}

impl Supervisor {
    /// Build: run the builder with the round prompt from the checkpoint. A
    /// builder that outlives the deadline (plus a short grace) is dropped and
    /// its step marked `Aborted`.
    pub(super) async fn build(&self, run: &mut Run) -> Result<Next> {
        let round = run.round;
        self.store.set_round(&run.id, round).await?;
        let (git, saved) = (self.git.clone(), run.task_dir.join(BASELINE_FILE));
        run.baseline = Some(
            blocking(move || {
                let b = Baseline::take(&git)?;
                b.save(&saved)?;
                Ok(b)
            })
            .await?,
        );
        let task = self.task(&run.id).await?;
        let decisions = self.store.list_decisions(&run.id).await?;
        let prompt = prompt::builder(
            &task.outcome.0,
            &run.contract,
            run.last_check.as_ref().map(|c| &c.report),
            &decisions,
        )
        .await;
        let seq = 0;
        let dir = run.task_dir.join("transcripts");
        tokio::fs::create_dir_all(&dir).await?;
        let transcript = dir.join(format!("round-{round}-seq-{seq}.log"));
        let req = AgentRequest {
            cwd: self.git.cwd().to_path_buf(),
            prompt,
            mcp_config: run.mcp_config.clone(),
            deadline: run.clock.deadline,
            transcript: transcript.clone(),
            model: None,
            writable_dirs: Vec::new(),
        };
        let step = StepRecord {
            task_id: run.id,
            round,
            seq,
            role: Role::Builder,
            runtime: RuntimeName(String::new()),
            model: None,
            state: StepState::Running,
            started_at: Utc::now(),
            finished_at: None,
            head_sha: None,
            cost: None,
            failover_from: None,
            transcript,
            summary: None,
        };
        let (git, checkpoint, base, head) = (
            self.git.clone(),
            run.checkpoint.clone(),
            run.baseline.clone(),
            run.head.clone(),
        );
        // A failover attempt starts from the unwound round, never from the
        // previous attempt's metadata or ignored files.
        let reset = move || unwind(&git, base.as_ref(), head.as_deref(), &checkpoint);
        let limit = run.clock.build_limit(Utc::now());
        let building = tokio::time::timeout(
            limit,
            self.runner
                .run(Role::Builder, req, step, &*self.store, reset),
        );
        // A build may take until the deadline: watch for `stop` and a spent
        // cost ceiling meanwhile. Dropping the build kills the builder's
        // process group.
        let ran = tokio::select! {
            ran = building => ran,
            ended = self.watch(run) => {
                let end = ended?;
                self.charge_round(run).await?;
                let why = format!("build ended early: {}", end.reason());
                tracing::info!(task = %run.id, round, why, "builder dropped");
                self.abort_running(&run.id, |s| s.round == round, &why)
                    .await?;
                return Ok(Next::Done(end));
            }
        };
        self.charge_round(run).await?;
        let Ok(ran) = ran else {
            tracing::warn!(task = %run.id, round, "builder outlived the deadline; dropped");
            self.abort_running(&run.id, |s| s.round == round, "killed at the deadline")
                .await?;
            return Ok(Next::Done(End::TimedOut(DEADLINE)));
        };
        let (outcome, last) = ran?;
        if last.failover_from.is_some() {
            // Earlier attempts' work was reset away; their proposals must
            // not be settled against the backup's checkpoint.
            let started = last.started_at.timestamp_millis();
            let before = |d: &ohara_core::task::decision::DecisionRecord| {
                d.round == round
                    && i64::try_from(d.id.0.timestamp_ms()).unwrap_or(i64::MAX) < started
            };
            self.reject_proposed(&run.id, before, "attempt failed over")
                .await?;
        }
        match outcome.status {
            AgentStatus::Completed => {
                run.failed_builds = 0;
                run.builder = Some(last);
                Ok(Next::To(Phase::Guard))
            }
            AgentStatus::TimedOut => Ok(Next::Done(End::TimedOut(DEADLINE))),
            other => {
                run.failed_builds += 1;
                run.builder = Some(last);
                let reason = format!("build: builder ended {other:?}");
                self.discard_round(run, &reason).await?;
                if run.failed_builds >= MAX_FAILED_BUILDS {
                    return Ok(Next::Done(End::Aborted(format!(
                        "builder failed {MAX_FAILED_BUILDS} rounds in a row (last: {other:?})"
                    ))));
                }
                run.next_round();
                Ok(Next::To(Phase::Build))
            }
        }
    }

    /// Resolves, checking every `stop_poll`, once the build must end: the
    /// task left `Running` (`ohara task stop`), or the cost spent plus what
    /// this round's finished steps reported reaches the ceiling.
    async fn watch(&self, run: &Run) -> Result<End> {
        loop {
            tokio::time::sleep(self.stop_poll).await;
            let task = self.task(&run.id).await?;
            if task.state != ohara_core::task::TaskState::Running {
                return Ok(End::Halted(task.state));
            }
            let pending: u64 = self
                .store
                .list_steps(&run.id)
                .await?
                .iter()
                .filter(|s| s.round == run.round)
                .filter_map(|s| s.cost.map(|c| c.0))
                .sum();
            let spent = CostCents(task.cost_spent.0.saturating_add(pending));
            if run.clock.expired(Utc::now(), spent) == Some(COST_CEILING) {
                return Ok(End::TimedOut(COST_CEILING));
            }
        }
    }

    /// Add the cost every attempt of this round reported to the task.
    async fn charge_round(&self, run: &Run) -> Result<()> {
        let spent: u64 = self
            .store
            .list_steps(&run.id)
            .await?
            .iter()
            .filter(|s| s.round == run.round)
            .filter_map(|s| s.cost.map(|c| c.0))
            .sum();
        if spent > 0 {
            self.store.add_cost(&run.id, CostCents(spent)).await?;
        }
        Ok(())
    }

    /// Reset to the checkpoint, reject the round's proposals with `reason`
    /// and note it on the builder step.
    async fn discard_round(&self, run: &Run, reason: &str) -> Result<()> {
        tracing::info!(task = %run.id, round = run.round, reason, "round discarded");
        self.unwind_round(run).await?;
        let round = run.round;
        self.reject_proposed(&run.id, |d| d.round == round, reason)
            .await?;
        if let Some(step) = &run.builder {
            let noted = StepRecord {
                summary: Some(reason.to_string()),
                ..step.clone()
            };
            self.store.record_step(&noted).await?;
        }
        Ok(())
    }

    /// Guard: stage the round's work as a tree and check it against the
    /// checkpoint. A violation discards the round.
    pub(super) async fn guard_round(&self, run: &mut Run) -> Result<Next> {
        let base = run.baseline.clone();
        let meta_changed = blocking(move || match &base {
            Some(b) => b.meta_changed(),
            None => Ok(false),
        })
        .await?;
        if meta_changed {
            self.discard_round(run, "guard: git metadata changed")
                .await?;
            run.next_round();
            return Ok(Next::To(Phase::Build));
        }
        // A `git switch` / `checkout` moved HEAD off the harness's own ref:
        // committing there would write to a branch the harness does not own.
        let git = self.git.clone();
        let now = blocking(move || git.head_ref()).await?;
        if now != run.head {
            let at = now.unwrap_or_else(|| "a detached commit".into());
            self.discard_round(run, &format!("guard: HEAD left the task branch (now {at})"))
                .await?;
            run.next_round();
            return Ok(Next::To(Phase::Build));
        }
        let (git, contract, from) = (
            self.git.clone(),
            run.contract.clone(),
            run.checkpoint.clone(),
        );
        let (tree, report) = blocking(move || {
            let tree = git.stage_tree()?;
            let report = guard(&git, &contract, &from, &tree)?;
            Ok((tree, report))
        })
        .await?;
        if report.violations.is_empty() {
            run.tree = Some(tree);
            return Ok(Next::To(Phase::Commit));
        }
        let all: Vec<String> = report.violations.iter().map(describe).collect();
        self.discard_round(run, &format!("guard: {}", all.join("; ")))
            .await?;
        run.next_round();
        Ok(Next::To(Phase::Build))
    }

    /// Commit: make the checkpoint a harness commit of the guarded tree on
    /// top of the previous checkpoint (`commit-tree`), so commits the agent
    /// made itself never become checkpoint history, and advance the task
    /// branch to it with a compare-and-set `update-ref`. Then verify it holds
    /// exactly the guarded work and record it on the builder step
    /// (`head_sha`), which is where resume finds it.
    pub(super) async fn commit_round(&self, run: &mut Run) -> Result<Next> {
        let message = format!("ohara: round {}", run.round);
        let git = self.git.clone();
        let guarded = run.tree.clone().unwrap_or_default();
        let (parent, head) = (run.checkpoint.clone(), run.head.clone());
        let (sha, problem) = blocking(move || {
            let tip = git.resolve("HEAD");
            let sha = git.commit_tree(&guarded, &parent, &message)?;
            git.advance(head.as_deref(), &sha, tip.as_deref())?;
            let problem = untrusted_commit(&git, &sha, &guarded)?;
            Ok((sha, problem))
        })
        .await?;
        if let Some(problem) = problem {
            self.discard_round(run, &format!("guard: {problem}"))
                .await?;
            run.next_round();
            return Ok(Next::To(Phase::Build));
        }
        if let Some(step) = &run.builder {
            let committed = StepRecord {
                head_sha: Some(sha.clone()),
                ..step.clone()
            };
            self.store.record_step(&committed).await?;
            run.builder = Some(committed);
        }
        run.checkpoint = sha;
        Ok(Next::To(Phase::CheckContract))
    }

    /// CheckContract: run the scripts on the checkpoint, settle the round's
    /// decisions against the results, then hand back or start a new round.
    pub(super) async fn check_round(&self, run: &mut Run) -> Result<Next> {
        let round = run.round;
        // Ignored files the builder created must not influence the check.
        let (git, base) = (self.git.clone(), run.baseline.clone());
        let removed = blocking(move || match &base {
            Some(b) => b.remove_new_ignored(&git),
            None => Ok(Vec::new()),
        })
        .await?;
        if !removed.is_empty() {
            tracing::info!(task = %run.id, round, ?removed, "removed new ignored files before the check");
        }
        let logs = run.task_dir.join("checks").join(format!("round-{round}"));
        let checked = match tokio::fs::create_dir_all(&logs).await {
            Ok(()) => {
                check(
                    &run.contract,
                    &run.hash,
                    self.git.cwd(),
                    run.clock.deadline,
                    &logs,
                )
                .await
            }
            Err(e) => Err(e.into()),
        };
        let report = match checked {
            Ok(report) => report,
            // The checkpoint stands; without a check the task cannot go on.
            Err(e) => return Ok(Next::Done(End::Aborted(format!("check failed: {e}")))),
        };
        // The scripts ran builder-authored code; restore git metadata before
        // any further git call can execute a planted filter driver.
        let base = run.baseline.clone();
        let restored = blocking(move || match &base {
            Some(b) if b.meta_changed()? => b.restore_meta().map(|()| true),
            _ => Ok(false),
        })
        .await?;
        if restored {
            tracing::warn!(task = %run.id, round, "contract scripts changed git metadata (config/exclude); restored it");
        }
        let saved = SavedCheck {
            round,
            checkpoint_sha: run.checkpoint.clone(),
            report: report.clone(),
        };
        saved.save(&run.task_dir.join(LAST_CHECK));
        let task = self.task(&run.id).await?;
        let runtime = run
            .builder
            .as_ref()
            .map(|s| s.runtime.clone())
            .unwrap_or_else(|| RuntimeName(String::new()));
        let settle_logs = run.task_dir.join("settle").join(format!("round-{round}"));
        let settled = settle_round(
            &*self.store,
            &self.git,
            &task,
            &Settlement {
                round,
                checkpoint_sha: &run.checkpoint,
                scripts: &report.scripts,
                runtime: &runtime,
                logs: &settle_logs,
                deadline: run.clock.settle_deadline(Utc::now()),
            },
        )
        .await?;
        tracing::info!(
            task = %run.id,
            round,
            satisfied = report.satisfied,
            settled = settled.settled,
            rejected = settled.rejected,
            "contract checked"
        );
        // Scripts and assumption checks ran builder-authored code: undo
        // metadata edits and new ignored files, so the next round (and its
        // baseline) starts clean.
        self.unwind_round(run).await?;
        run.last_check = Some(saved);
        if report.satisfied {
            return Ok(Next::To(Phase::HandBack));
        }
        run.next_round();
        Ok(Next::To(Phase::Build))
    }
}
