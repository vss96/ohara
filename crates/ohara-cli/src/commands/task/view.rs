//! `ohara task list` / `show`: read-only views over the `TaskStore`.

use chrono::{DateTime, Duration, Utc};
use ohara_core::task::{TaskRecord, TaskState};

/// A running task silent for longer than this is shown as `interrupted`.
const STALE_AFTER: Duration = Duration::seconds(60);

/// State as shown to users: a `Running` task with a stale (or missing)
/// heartbeat is `interrupted`.
pub fn display_state(t: &TaskRecord, now: DateTime<Utc>) -> &'static str {
    if t.state != TaskState::Running {
        return t.state.as_str();
    }
    let last = t.heartbeat_at.unwrap_or(t.created_at);
    if now - last > STALE_AFTER {
        return "interrupted";
    }
    t.state.as_str()
}

/// True while a supervisor's heartbeat for `t` is younger than the
/// staleness window: some process may still be working on the task.
pub fn heartbeat_is_fresh(t: &TaskRecord, now: DateTime<Utc>) -> bool {
    t.heartbeat_at.is_some_and(|h| now - h <= STALE_AFTER)
}

fn one_line(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// One line per task: id, state, workflow, deadline, outcome.
pub fn render_list(tasks: &[TaskRecord], now: DateTime<Utc>) -> String {
    if tasks.is_empty() {
        return "no tasks\n".to_string();
    }
    let mut out = String::new();
    for t in tasks {
        out.push_str(&format!(
            "{}  {:<17} {:<9} {}  {}\n",
            t.id,
            display_state(t, now),
            t.workflow,
            t.deadline.0.format("%Y-%m-%d %H:%M"),
            one_line(&t.outcome.0, 60),
        ));
    }
    out
}

/// Multi-line detail for one task.
///
/// `working_exists`: the task's own branch still resolves (hand-back
/// replaces it with `increments`, the stacked increment branches).
pub fn render_task(
    t: &TaskRecord,
    now: DateTime<Utc>,
    working_exists: bool,
    increments: &[String],
) -> String {
    let mut out = format!(
        "task:      {}\nstate:     {}\noutcome:   {}\nworkflow:  {}\nrepo:      {}\n{}base:      {}\ndeadline:  {}\nround:     {}\ncost:      {} cents\n",
        t.id,
        display_state(t, now),
        t.outcome.0,
        t.workflow,
        t.repo_root.display(),
        branch_lines(t, working_exists, increments),
        t.base_sha,
        t.deadline.0.to_rfc3339(),
        t.round,
        t.cost_spent.0,
    );
    if let Some(h) = &t.contract_hash {
        out.push_str(&format!("contract:  {h}\n"));
    }
    if let Some(hb) = t.heartbeat_at {
        out.push_str(&format!("heartbeat: {}\n", hb.to_rfc3339()));
    }
    if let Some(d) = &t.detail {
        out.push_str(&format!("detail:    {d}\n"));
    }
    out
}

fn branch_lines(t: &TaskRecord, working_exists: bool, increments: &[String]) -> String {
    let mut out = String::new();
    if working_exists {
        out.push_str(&format!("branch:    {}\n", t.branch));
    }
    if !increments.is_empty() {
        out.push_str(&format!("increments: {}\n", increments.join(", ")));
    }
    out
}

/// Where a handed-back task's work lives: its own branch at the last
/// checkpoint, or (once hand-back replaced it) the increment branches.
pub fn branch_summary(t: &TaskRecord, working_exists: bool, increments: &[String]) -> String {
    match (increments.is_empty(), working_exists) {
        (true, _) => format!("branch {} is at its last checkpoint", t.branch),
        (false, true) => format!(
            "work is on {} (and kept branch {})",
            increments.join(", "),
            t.branch
        ),
        (false, false) => format!("work is on {}", increments.join(", ")),
    }
}

/// Whether the task's own branch still exists in its repo, and the
/// increment branches hand-back recorded (empty before any hand-back).
pub fn branch_state(t: &TaskRecord) -> (bool, Vec<String>) {
    let exists = ohara_harness::git::Git::new(&t.repo_root)
        .resolve(&t.branch)
        .is_some();
    let listed = super::task_dir(&t.id)
        .ok()
        .and_then(|d| {
            std::fs::read_to_string(d.join(ohara_harness::supervisor::HANDBACK_BRANCHES)).ok()
        })
        .unwrap_or_default();
    (exists, listed.lines().map(str::to_string).collect())
}
