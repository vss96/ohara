//! `RoleRunner`: run a role's configured runtimes in order with failover.

use crate::handback::summary::Costless;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use ohara_core::task::{Role, RuntimeName, StepRecord, StepState, TaskStore};

use super::{AgentOutcome, AgentRequest, AgentRuntime, AgentStatus};
use crate::config::{HarnessConfig, RoleMap, RuntimeSpec};
use crate::error::{Error, Result};

/// Runs a role's runtimes in configured order, failing over on
/// `RateLimited`, `AuthFailed` and `Crashed`.
pub struct RoleRunner {
    runtimes: BTreeMap<Role, Vec<Arc<dyn AgentRuntime>>>,
    /// Every configured runtime, so [`RoleRunner::with_roles`] can re-assign.
    by_name: BTreeMap<RuntimeName, Arc<dyn AgentRuntime>>,
    /// The configured runtimes whose kind reports no cost.
    costless: Costless,
}

fn step_state(status: AgentStatus) -> StepState {
    match status {
        AgentStatus::Completed => StepState::Passed,
        AgentStatus::TimedOut => StepState::Aborted,
        AgentStatus::RateLimited | AgentStatus::AuthFailed | AgentStatus::Crashed => {
            StepState::Failed
        }
    }
}

/// `<dir>/<stem>.<attempt>.<runtime>.log`, so attempts never share a file.
fn attempt_transcript(base: &Path, attempt: u32, runtime: &RuntimeName) -> PathBuf {
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    base.with_file_name(format!("{stem}.{attempt}.{}.log", runtime.0))
}

/// A timeout means the clock ran out; a completion needs no retry.
fn should_fail_over(status: AgentStatus) -> bool {
    !matches!(status, AgentStatus::Completed | AgentStatus::TimedOut)
}

impl RoleRunner {
    /// Build a runner, resolving each configured runtime through `factory`.
    pub fn new(
        config: &HarnessConfig,
        factory: impl Fn(&RuntimeName, &RuntimeSpec) -> Arc<dyn AgentRuntime>,
    ) -> Result<Self> {
        let by_name: BTreeMap<RuntimeName, Arc<dyn AgentRuntime>> = config
            .runtimes
            .iter()
            .map(|(n, spec)| (n.clone(), factory(n, spec)))
            .collect();
        let runner = Self {
            runtimes: BTreeMap::new(),
            by_name,
            costless: config.costless_runtimes(),
        };
        runner.with_roles(&config.roles)
    }

    /// A runner with the same runtimes where each role in `roles` is
    /// re-assigned to the listed runtimes (a workflow's per-role override);
    /// other roles keep their assignment.
    pub fn with_roles(&self, roles: &RoleMap) -> Result<Self> {
        let mut runtimes = self.runtimes.clone();
        for (role, names) in &roles.0 {
            let mut built = Vec::with_capacity(names.len());
            for n in names {
                let rt = self.by_name.get(n).ok_or_else(|| {
                    Error::Config(format!("role {role:?} names unknown runtime {}", n.0))
                })?;
                built.push(rt.clone());
            }
            runtimes.insert(*role, built);
        }
        Ok(Self {
            runtimes,
            by_name: self.by_name.clone(),
            costless: self.costless.clone(),
        })
    }

    /// The configured runtimes whose kind reports no cost.
    pub fn costless(&self) -> &Costless {
        &self.costless
    }

    /// Try each runtime for `role` in order. Each attempt is recorded as its
    /// own step with `seq = step.seq + attempt_index`; retries carry
    /// `failover_from` and are preceded by `reset`. An `Err` from a runtime
    /// is recorded and treated as `Crashed`. Each attempt gets its own transcript
    /// path (`<stem>.<attempt>.<runtime>.log`) in both the request and the
    /// step row. Returns the final attempt's outcome and step record; the next
    /// free seq for a following run is `returned_step.seq + 1`.
    pub async fn run(
        &self,
        role: Role,
        req: AgentRequest,
        step: StepRecord,
        store: &dyn TaskStore,
        reset: impl Fn() -> Result<()>,
    ) -> Result<(AgentOutcome, StepRecord)> {
        let runtimes = self
            .runtimes
            .get(&role)
            .filter(|r| !r.is_empty())
            .ok_or_else(|| Error::Config(format!("no runtimes configured for role {role:?}")))?;
        let mut previous: Option<RuntimeName> = None;
        let mut last: Option<(AgentOutcome, StepRecord)> = None;
        for (attempt, rt) in (0u32..).zip(runtimes) {
            if previous.is_some() {
                reset()?;
            }
            let transcript = attempt_transcript(&req.transcript, attempt, rt.name());
            let attempt_req = AgentRequest {
                transcript: transcript.clone(),
                ..req.clone()
            };
            let started_at = Utc::now();
            let running = StepRecord {
                seq: step.seq + attempt,
                runtime: rt.name().clone(),
                state: StepState::Running,
                started_at,
                finished_at: None,
                cost: None,
                failover_from: previous.clone(),
                transcript: transcript.clone(),
                ..step.clone()
            };
            store.record_step(&running).await?;
            let outcome = match rt.run(attempt_req).await {
                Ok(o) => o,
                Err(e) => {
                    tracing::warn!(runtime = %rt.name().0, error = %e, "runtime errored; treating as crashed");
                    AgentOutcome {
                        status: AgentStatus::Crashed,
                        final_message: e.to_string(),
                        cost: None,
                        exit_code: None,
                    }
                }
            };
            let record = StepRecord {
                state: step_state(outcome.status),
                finished_at: Some(Utc::now()),
                cost: outcome.cost,
                ..running
            };
            store.record_step(&record).await?;
            previous = Some(rt.name().clone());
            let done = !should_fail_over(outcome.status);
            last = Some((outcome, record));
            if done {
                break;
            }
        }
        last.ok_or_else(|| Error::Runtime("role runner made no attempt".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::fake::FakeRuntime;
    use crate::config::{RoleMap, RuntimeKind};
    use chrono::Utc;
    use ohara_core::task::decision::DecisionRecord;
    use ohara_core::task::{Deadline, StepState, TaskId, TaskRecord, TaskStore};
    use ohara_core::Result as CoreResult;
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MemStore {
        steps: Mutex<Vec<StepRecord>>,
    }

    #[async_trait::async_trait]
    impl TaskStore for MemStore {
        async fn update_task_if(
            &self,
            _: &TaskRecord,
            _: ohara_core::task::TaskState,
        ) -> ohara_core::Result<bool> {
            Ok(true)
        }
        async fn set_state_if(
            &self,
            _: &ohara_core::task::TaskId,
            _: &[ohara_core::task::TaskState],
            _: &ohara_core::task::StateChange,
        ) -> ohara_core::Result<bool> {
            Ok(true)
        }
        async fn add_cost(
            &self,
            _: &ohara_core::task::TaskId,
            _: ohara_core::task::CostCents,
        ) -> ohara_core::Result<()> {
            Ok(())
        }
        async fn set_round(&self, _: &ohara_core::task::TaskId, _: u32) -> ohara_core::Result<()> {
            Ok(())
        }
        async fn clear_heartbeat(&self, _: &ohara_core::task::TaskId) -> ohara_core::Result<()> {
            Ok(())
        }
        async fn set_verdict(
            &self,
            _: &ohara_core::task::decision::DecisionId,
            _: ohara_core::task::decision::Verdict,
            _: Option<String>,
        ) -> ohara_core::Result<()> {
            Ok(())
        }
        async fn create_task(&self, _t: &TaskRecord) -> CoreResult<()> {
            Ok(())
        }
        async fn update_task(&self, _t: &TaskRecord) -> CoreResult<()> {
            Ok(())
        }
        async fn get_task(&self, _id: &TaskId) -> CoreResult<Option<TaskRecord>> {
            Ok(None)
        }
        async fn list_tasks(&self) -> CoreResult<Vec<TaskRecord>> {
            Ok(vec![])
        }
        async fn heartbeat(&self, _id: &TaskId, _at: chrono::DateTime<Utc>) -> CoreResult<()> {
            Ok(())
        }
        async fn record_step(&self, s: &StepRecord) -> CoreResult<()> {
            let mut steps = self.steps.lock().unwrap();
            steps.retain(|x| (x.round, x.seq) != (s.round, s.seq));
            steps.push(s.clone());
            Ok(())
        }
        async fn list_steps(&self, _id: &TaskId) -> CoreResult<Vec<StepRecord>> {
            Ok(self.steps.lock().unwrap().clone())
        }
        async fn put_decision(&self, _d: &DecisionRecord) -> CoreResult<()> {
            Ok(())
        }
        async fn list_decisions(&self, _id: &TaskId) -> CoreResult<Vec<DecisionRecord>> {
            Ok(vec![])
        }
    }

    fn name(s: &str) -> RuntimeName {
        RuntimeName(s.into())
    }

    fn outcome(status: AgentStatus) -> AgentOutcome {
        AgentOutcome {
            status,
            final_message: format!("{status:?}"),
            cost: None,
            exit_code: None,
        }
    }

    fn config(names: &[&str]) -> HarnessConfig {
        let spec = RuntimeSpec {
            kind: RuntimeKind::Fake,
            model: None,
            command: None,
            prompt: None,
            done: None,
        };
        HarnessConfig {
            runtimes: names.iter().map(|n| (name(n), spec.clone())).collect(),
            roles: RoleMap(BTreeMap::from([(
                Role::Builder,
                names.iter().map(|n| name(n)).collect(),
            )])),
        }
    }

    fn request() -> AgentRequest {
        AgentRequest {
            cwd: "/tmp".into(),
            prompt: "p".into(),
            mcp_config: None,
            deadline: Deadline(Utc::now()),
            transcript: "/tmp/t".into(),
            model: None,
            writable_dirs: Vec::new(),
        }
    }

    fn step() -> StepRecord {
        StepRecord {
            task_id: TaskId::new(),
            round: 1,
            seq: 10,
            role: Role::Builder,
            runtime: name("placeholder"),
            model: None,
            state: StepState::Running,
            started_at: Utc::now(),
            finished_at: None,
            head_sha: Some("abc123".into()),
            cost: None,
            failover_from: None,
            transcript: "/tmp/t".into(),
            summary: None,
        }
    }

    /// Runner over fakes scripted per runtime name.
    fn runner(scripts: Vec<(&str, Vec<AgentOutcome>)>) -> (RoleRunner, Vec<Arc<FakeRuntime>>) {
        let names: Vec<&str> = scripts.iter().map(|(n, _)| *n).collect();
        let fakes: Vec<Arc<FakeRuntime>> = scripts
            .into_iter()
            .map(|(n, o)| Arc::new(FakeRuntime::new(name(n), o)))
            .collect();
        let by_name = fakes.clone();
        let r = RoleRunner::new(&config(&names), move |n, _| {
            by_name
                .iter()
                .find(|f| f.name() == n)
                .cloned()
                .map(|f| f as Arc<dyn AgentRuntime>)
                .expect("test runtime")
        })
        .unwrap();
        (r, fakes)
    }

    #[tokio::test]
    async fn with_roles_reassigns_only_the_named_roles() {
        let (r, fakes) = runner(vec![
            ("claude", vec![outcome(AgentStatus::Completed)]),
            ("codex", vec![outcome(AgentStatus::Completed)]),
        ]);
        let over = RoleMap(BTreeMap::from([(Role::Contract, vec![name("codex")])]));
        let r = r.with_roles(&over).unwrap();
        let store = MemStore::default();
        let mut contract_step = step();
        contract_step.role = Role::Contract;
        r.run(Role::Contract, request(), contract_step, &store, || Ok(()))
            .await
            .unwrap();
        assert_eq!(fakes[1].calls().len(), 1, "override picks codex");
        assert!(fakes[0].calls().is_empty());
        r.run(Role::Builder, request(), step(), &store, || Ok(()))
            .await
            .unwrap();
        assert_eq!(fakes[0].calls().len(), 1, "builder keeps claude");

        let ghost = RoleMap(BTreeMap::from([(Role::Judge, vec![name("ghost")])]));
        assert!(r.with_roles(&ghost).is_err());
    }

    #[tokio::test]
    async fn rate_limited_primary_fails_over_and_records_it() {
        let (r, fakes) = runner(vec![
            ("claude", vec![outcome(AgentStatus::RateLimited)]),
            ("codex", vec![outcome(AgentStatus::Completed)]),
        ]);
        let store = MemStore::default();
        let s = step();
        let resets = Cell::new(0);
        let (out, last) = r
            .run(Role::Builder, request(), s.clone(), &store, || {
                resets.set(resets.get() + 1);
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(out.status, AgentStatus::Completed);
        assert_eq!(resets.get(), 1);
        assert_eq!(fakes[1].calls().len(), 1);
        let steps = store.list_steps(&s.task_id).await.unwrap();
        assert_eq!(steps.len(), 2);
        let mut steps = steps;
        steps.sort_by_key(|x| x.seq);
        assert_eq!(steps[0].runtime, name("claude"));
        assert_eq!(steps[0].state, StepState::Failed);
        assert_eq!(steps[0].failover_from, None);
        assert_eq!(steps[1].runtime, name("codex"));
        assert_eq!(steps[1].state, StepState::Passed);
        assert_eq!(steps[1].failover_from, Some(name("claude")));
        assert_eq!(steps[1].seq, s.seq + 1);
        assert_ne!(steps[0].transcript, steps[1].transcript);
        assert_eq!(steps[0].transcript, fakes[0].calls()[0].transcript);
        assert_eq!(steps[1].transcript, fakes[1].calls()[0].transcript);
        assert_eq!(
            steps[1].transcript,
            std::path::PathBuf::from("/tmp/t.1.codex.log")
        );
        assert_eq!(last, steps[1]);
    }

    #[tokio::test]
    async fn timed_out_does_not_fail_over() {
        let (r, fakes) = runner(vec![
            ("claude", vec![outcome(AgentStatus::TimedOut)]),
            ("codex", vec![outcome(AgentStatus::Completed)]),
        ]);
        let store = MemStore::default();
        let s = step();
        let (out, last) = r
            .run(Role::Builder, request(), s.clone(), &store, || Ok(()))
            .await
            .unwrap();
        assert_eq!(out.status, AgentStatus::TimedOut);
        assert_eq!(last.state, StepState::Aborted);
        assert!(fakes[1].calls().is_empty());
        assert_eq!(store.list_steps(&s.task_id).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn all_fail_returns_last_outcome() {
        let (r, _) = runner(vec![
            ("claude", vec![outcome(AgentStatus::RateLimited)]),
            ("codex", vec![outcome(AgentStatus::AuthFailed)]),
            ("agy", vec![outcome(AgentStatus::Crashed)]),
        ]);
        let store = MemStore::default();
        let s = step();
        let (out, last) = r
            .run(Role::Builder, request(), s.clone(), &store, || Ok(()))
            .await
            .unwrap();
        assert_eq!(out.status, AgentStatus::Crashed);
        assert_eq!(last.runtime, name("agy"));
        assert_eq!(last.failover_from, Some(name("codex")));
        assert_eq!(store.list_steps(&s.task_id).await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn runtime_error_counts_as_crash_and_fails_over() {
        // First fake has an empty script, so `run` returns Err.
        let (r, _) = runner(vec![
            ("claude", vec![]),
            ("codex", vec![outcome(AgentStatus::Completed)]),
        ]);
        let store = MemStore::default();
        let s = step();
        let (out, _) = r
            .run(Role::Builder, request(), s.clone(), &store, || Ok(()))
            .await
            .unwrap();
        assert_eq!(out.status, AgentStatus::Completed);
        let steps = store.list_steps(&s.task_id).await.unwrap();
        assert_eq!(steps.len(), 2);
        assert!(steps.iter().any(|x| x.state == StepState::Failed));
    }

    #[tokio::test]
    async fn chained_runs_do_not_overwrite_failover_rows() {
        let (r, _) = runner(vec![
            (
                "claude",
                vec![
                    outcome(AgentStatus::RateLimited),
                    outcome(AgentStatus::Completed),
                ],
            ),
            ("codex", vec![outcome(AgentStatus::Completed)]),
        ]);
        let store = MemStore::default();
        let s = step();
        let (_, first) = r
            .run(Role::Builder, request(), s.clone(), &store, || Ok(()))
            .await
            .unwrap();
        let mut next = s.clone();
        next.seq = first.seq + 1;
        r.run(Role::Builder, request(), next, &store, || Ok(()))
            .await
            .unwrap();
        let mut seqs: Vec<u32> = store
            .list_steps(&s.task_id)
            .await
            .unwrap()
            .iter()
            .map(|x| x.seq)
            .collect();
        seqs.sort();
        seqs.dedup();
        assert_eq!(seqs.len(), 3);
    }

    #[test]
    fn unknown_runtime_name_is_a_config_error() {
        let mut cfg = config(&["claude"]);
        cfg.roles.0.insert(Role::Judge, vec![name("ghost")]);
        let res = RoleRunner::new(&cfg, |_, _| -> Arc<dyn AgentRuntime> {
            Arc::new(FakeRuntime::new(name("claude"), vec![]))
        });
        match res {
            Err(Error::Config(m)) => assert!(m.contains("ghost")),
            _ => panic!("expected config error"),
        }
    }

    #[tokio::test]
    async fn running_row_is_recorded_before_runtime_returns() {
        let store = Arc::new(MemStore::default());
        let seen: Arc<Mutex<Vec<StepRecord>>> = Arc::default();
        let fake = Arc::new(
            FakeRuntime::new(name("claude"), vec![outcome(AgentStatus::Completed)]).with_edit({
                let (store, seen) = (store.clone(), seen.clone());
                move |_| {
                    *seen.lock().unwrap() = store.steps.lock().unwrap().clone();
                }
            }),
        );
        let by = fake.clone();
        let r = RoleRunner::new(&config(&["claude"]), move |_, _| {
            by.clone() as Arc<dyn AgentRuntime>
        })
        .unwrap();
        let s = step();
        let (_, last) = r
            .run(Role::Builder, request(), s.clone(), &*store, || Ok(()))
            .await
            .unwrap();
        let during = seen.lock().unwrap().clone();
        assert_eq!(during.len(), 1);
        assert_eq!(during[0].state, StepState::Running);
        assert_eq!(during[0].finished_at, None);
        assert_eq!(during[0].seq, s.seq);
        assert_eq!(during[0].runtime, name("claude"));
        assert_eq!(during[0].transcript, fake.calls()[0].transcript);
        let after = store.list_steps(&s.task_id).await.unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].state, StepState::Passed);
        assert_eq!(after[0], last);
    }
}
