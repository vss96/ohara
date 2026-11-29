//! The hand-back summary: Markdown built from the task's records only.
//!
//! It becomes the body of every draft PR, so nothing an agent wrote goes in
//! unchecked: decision text is flattened to one line, markdown-escaped and
//! length-capped (see [`inline`]).

use std::collections::HashMap;
use std::fmt::Write as _;

use ohara_core::task::decision::{CostIfWrong, DecisionId, DecisionRecord, DecisionState};
use ohara_core::task::{StepRecord, TaskRecord, TaskState};

use super::Delivery;
use crate::contract::check::SavedCheck;
use crate::contract::Rubric;

/// Longest decision question / choice shown, in characters.
const FIELD_MAX: usize = 160;
/// Most decision lines shown per section.
const LINES_MAX: usize = 60;

/// Words that close an issue when followed by a reference.
const CLOSING: [&str; 9] = [
    "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
];

/// Zero-width space: invisible, but stops GitHub linking or parsing the text.
const ZWSP: char = '\u{200b}';

/// True when `token` could be an issue/PR/URL reference.
fn looks_like_ref(token: &str) -> bool {
    let t = token.trim_matches(|c: char| !c.is_alphanumeric() && c != '#');
    t.starts_with('#')
        || t.contains('#')
        || token.contains("://")
        || t.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("gh-"))
}

/// Break a closing keyword that precedes a reference, so a merged PR cannot
/// close an issue the agent named.
fn break_closing(tokens: &[&str]) -> Vec<String> {
    tokens
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let word = t.trim_end_matches(':').to_lowercase();
            let live = CLOSING.contains(&word.as_str())
                && tokens.get(i + 1).is_some_and(|next| looks_like_ref(next));
            match (live, t.chars().next()) {
                (true, Some(first)) => format!("{first}{ZWSP}{}", &t[first.len_utf8()..]),
                _ => (*t).to_string(),
            }
        })
        .collect()
}

/// Escape one character, and break `://` and `GH-<n>` as they are met.
fn push_safe(out: &mut String, chars: &[char], i: usize) {
    let c = chars[i];
    let at = |off: usize| chars.get(i + off).copied();
    match c {
        '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' | '#' | '~' | '!' | '&' => {
            out.push('\\');
            out.push(c);
        }
        // Stops GitHub turning `@name` into a mention.
        '@' => {
            out.push(c);
            out.push(ZWSP);
        }
        ':' if at(1) == Some('/') && at(2) == Some('/') => {
            out.push_str(":/");
            out.push(ZWSP);
        }
        '-' if i >= 2
            && chars[i - 2].eq_ignore_ascii_case(&'g')
            && chars[i - 1].eq_ignore_ascii_case(&'h')
            && at(1).is_some_and(|d| d.is_ascii_digit()) =>
        {
            out.push(c);
            out.push(ZWSP);
        }
        _ => out.push(c),
    }
}

/// One line of agent-authored text made safe for markdown and `gh` argv:
/// whitespace collapsed (no line breaks, so it cannot open a heading or list),
/// control characters dropped, markdown and mention syntax escaped, URLs and
/// `GH-<n>` references broken, closing keywords before a reference broken,
/// and the result capped at `max` characters.
pub(crate) fn inline(s: &str, max: usize) -> String {
    let flat: String = s
        .chars()
        .filter(|c| !c.is_control() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let cut = flat.chars().count() > max;
    let kept: String = flat.chars().take(max).collect();
    let tokens: Vec<&str> = kept.split(' ').collect();
    let chars: Vec<char> = break_closing(&tokens).join(" ").chars().collect();
    let mut out = String::new();
    for i in 0..chars.len() {
        push_safe(&mut out, &chars, i);
    }
    if cut {
        out.push_str("...");
    }
    out
}

fn rank(c: CostIfWrong) -> u8 {
    match c {
        CostIfWrong::High => 0,
        CostIfWrong::Medium => 1,
        CostIfWrong::Low => 2,
    }
}

/// Settled decisions, most consequential first: `cost_if_wrong` high to low,
/// then by how many later decisions list the decision as a parent.
pub fn trail(decisions: &[DecisionRecord]) -> Vec<&DecisionRecord> {
    let mut children: HashMap<DecisionId, usize> = HashMap::new();
    for d in decisions {
        for p in &d.parent_ids {
            *children.entry(*p).or_default() += 1;
        }
    }
    let mut settled: Vec<&DecisionRecord> = decisions
        .iter()
        .filter(|d| d.state == DecisionState::Settled)
        .collect();
    settled.sort_by_key(|d| {
        (
            rank(d.cost_if_wrong),
            std::cmp::Reverse(children.get(&d.id).copied().unwrap_or(0)),
        )
    });
    settled
}

fn cost_word(c: CostIfWrong) -> &'static str {
    match c {
        CostIfWrong::High => "high",
        CostIfWrong::Medium => "medium",
        CostIfWrong::Low => "low",
    }
}

fn duration(d: chrono::Duration) -> String {
    let secs = d.num_seconds().max(0);
    format!("{}m{:02}s", secs / 60, secs % 60)
}

/// When the run started: its first build step (approval time is not
/// recorded, and round 0 is contract drafting).
fn run_started(steps: &[StepRecord]) -> Option<chrono::DateTime<chrono::Utc>> {
    steps
        .iter()
        .filter(|s| s.round >= 1)
        .map(|s| s.started_at)
        .min()
}

fn header(task: &TaskRecord, steps: &[StepRecord], costless: &Costless, out: &mut String) {
    let _ = writeln!(out, "## Outcome\n\n{}\n", inline(&task.outcome.0, 400));
    let _ = writeln!(out, "- State: {}", task.state.as_str());
    let time = match (run_started(steps), task.finished_at) {
        (Some(start), Some(end)) => format!(
            "{} used of {} (measured from the first build step)",
            duration(end - start),
            duration(task.deadline.0 - start)
        ),
        (Some(start), None) => format!(
            "still running; budget {} (from the first build step)",
            duration(task.deadline.0 - start)
        ),
        (None, _) => "no build step ran".to_string(),
    };
    let _ = writeln!(
        out,
        "- Time: {time}; deadline {}",
        task.deadline.0.to_rfc3339()
    );
    let ceiling = match task.cost_ceiling {
        Some(c) => format!("{} cents ceiling", c.0),
        None => "no ceiling".to_string(),
    };
    let _ = writeln!(out, "- Cost: {} cents used, {ceiling}", task.cost_spent.0);
    // Keyed on the runtime's kind: a claude step killed before it reported
    // is not "unknown cost" the way every codex run is.
    let mut unknown: Vec<&str> = steps
        .iter()
        .filter(|s| costless.contains(&s.runtime))
        .map(|s| s.runtime.0.as_str())
        .collect();
    unknown.sort_unstable();
    unknown.dedup();
    if !unknown.is_empty() {
        let _ = writeln!(
            out,
            "- Cost unknown for: {} (these runtimes report no cost, so the spend above and the ceiling do not count them)",
            unknown.join(", ")
        );
    }
}

fn scripts(check: Option<&SavedCheck>, out: &mut String) {
    let Some(saved) = check else {
        let _ = writeln!(out, "\n## Script results\n");
        let _ = writeln!(out, "No check result for the final checkpoint.");
        return;
    };
    let _ = writeln!(out, "\n## Script results (round {})\n", saved.round);
    if saved.report.scripts.is_empty() {
        let _ = writeln!(out, "No scripts.");
        return;
    }
    for s in &saved.report.scripts {
        let verdict = if s.passed { "passed" } else { "failed" };
        let tests = s
            .tests_run
            .map(|n| format!(", {n} tests"))
            .unwrap_or_default();
        let _ = writeln!(out, "- {}: {verdict}{tests}", inline(&s.name, FIELD_MAX));
    }
}

fn rubric(rubrics: &[Rubric], out: &mut String) {
    let _ = writeln!(out, "\n## Rubric\n");
    if rubrics.is_empty() {
        let _ = writeln!(out, "No rubric criteria.");
        return;
    }
    for r in rubrics {
        let _ = writeln!(
            out,
            "- {} (pass {}/{}): not scored in phase 1",
            inline(&r.criterion, FIELD_MAX),
            r.pass_mark,
            r.scale_max
        );
    }
}

fn decisions_section(decisions: &[DecisionRecord], out: &mut String) {
    let _ = writeln!(out, "\n## Decisions\n");
    let settled = trail(decisions);
    if settled.is_empty() {
        let _ = writeln!(out, "None settled.");
    }
    for d in settled.iter().take(LINES_MAX) {
        let verdict = d
            .human_verdict
            .map(|v| {
                format!(
                    " [{}]",
                    serde_json::to_string(&v)
                        .unwrap_or_default()
                        .trim_matches('"')
                )
            })
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "- ({}) {} -> {}{verdict}",
            cost_word(d.cost_if_wrong),
            inline(&d.question, FIELD_MAX),
            inline(&d.chosen, FIELD_MAX)
        );
    }
    if settled.len() > LINES_MAX {
        let _ = writeln!(out, "- ... and {} more", settled.len() - LINES_MAX);
    }
    let rejected: Vec<_> = decisions
        .iter()
        .filter(|d| d.state == DecisionState::Rejected)
        .collect();
    if rejected.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Rejected decisions\n");
    for d in rejected.iter().take(LINES_MAX) {
        let _ = writeln!(
            out,
            "- {}: {}",
            inline(&d.question, FIELD_MAX),
            inline(
                d.rejected_reason.as_deref().unwrap_or("no reason recorded"),
                FIELD_MAX
            )
        );
    }
    if rejected.len() > LINES_MAX {
        let _ = writeln!(out, "- ... and {} more", rejected.len() - LINES_MAX);
    }
}

fn failovers(steps: &[StepRecord], out: &mut String) {
    let moved: Vec<&StepRecord> = steps.iter().filter(|s| s.failover_from.is_some()).collect();
    if moved.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Failovers\n");
    for s in moved {
        let from = s
            .failover_from
            .as_ref()
            .map(|r| r.0.as_str())
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "- round {} step {} ({}): {} -> {}",
            s.round,
            s.seq,
            s.role.as_str(),
            inline(from, 60),
            inline(&s.runtime.0, 60)
        );
    }
}

fn not_done(task: &TaskRecord, check: Option<&SavedCheck>, out: &mut String) {
    if task.state != TaskState::TimedOut {
        return;
    }
    let _ = writeln!(out, "\n## Not done\n");
    let _ = writeln!(
        out,
        "The task timed out ({}). The branch is at its last checkpoint.",
        inline(task.detail.as_deref().unwrap_or("deadline"), FIELD_MAX)
    );
    let failing = check
        .map(|c| c.report.scripts.as_slice())
        .unwrap_or_default();
    for s in failing.iter().filter(|s| !s.passed) {
        let _ = writeln!(
            out,
            "- script still failing: {}",
            inline(&s.name, FIELD_MAX)
        );
    }
}

fn delivered(deliveries: &[Delivery], out: &mut String) {
    if deliveries.is_empty() {
        return;
    }
    let _ = writeln!(out, "\n## Branches\n");
    for d in deliveries {
        match &d.pr_url {
            Some(url) => {
                let _ = writeln!(out, "- {}: draft PR {url}", d.branch);
            }
            None => {
                let _ = writeln!(out, "- {}: local branch", d.branch);
            }
        }
    }
}

/// Configured runtimes whose kind reports no cost (`codex`, `agy`,
/// `generic`): their steps' cost is unknown, not merely unreported.
pub type Costless = std::collections::BTreeSet<ohara_core::task::RuntimeName>;

/// Render the Markdown summary: outcome, script results, rubric, decision
/// trail, rejected decisions, failovers, and (when timed out) what was not
/// done. `rubrics` come from the frozen contract; `check` is the newest check
/// of the final checkpoint, if there is one.
pub fn summary(
    task: &TaskRecord,
    steps: &[StepRecord],
    decisions: &[DecisionRecord],
    check: Option<&SavedCheck>,
    rubrics: &[Rubric],
    deliveries: &[Delivery],
    costless: &Costless,
) -> String {
    let mut out = String::new();
    header(task, steps, costless, &mut out);
    scripts(check, &mut out);
    rubric(rubrics, &mut out);
    decisions_section(decisions, &mut out);
    failovers(steps, &mut out);
    not_done(task, check, &mut out);
    delivered(deliveries, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::{decision, step, task};
    use super::*;

    fn costless(names: &[&str]) -> Costless {
        names
            .iter()
            .map(|n| ohara_core::task::RuntimeName((*n).into()))
            .collect()
    }
    use crate::contract::check::{CheckReport, ScriptResult};
    use ohara_core::task::decision::{CostIfWrong, DecisionState};
    use ohara_core::task::TaskState;

    fn report() -> SavedCheck {
        SavedCheck {
            round: 2,
            checkpoint_sha: "sha".into(),
            report: CheckReport {
                scripts: vec![ScriptResult {
                    name: "unit".into(),
                    passed: true,
                    exit_code: Some(0),
                    tests_run: Some(4),
                    missing_required: Vec::new(),
                    failures: Vec::new(),
                    log: "l.log".into(),
                }],
                satisfied: true,
            },
        }
    }

    #[test]
    fn summary_orders_by_consequence() {
        let t = task(TaskState::Succeeded);
        let low = decision(&t, "low-q", CostIfWrong::Low, DecisionState::Settled);
        let high = decision(&t, "high-q", CostIfWrong::High, DecisionState::Settled);
        let mut mid_a = decision(&t, "mid-plain", CostIfWrong::Medium, DecisionState::Settled);
        let mid_b = decision(
            &t,
            "mid-parent",
            CostIfWrong::Medium,
            DecisionState::Settled,
        );
        let mut child = decision(&t, "child", CostIfWrong::Low, DecisionState::Settled);
        child.parent_ids = vec![mid_b.id];
        mid_a.round = 1;
        let md = summary(
            &t,
            &[],
            &[low, mid_a, child, mid_b, high],
            Some(&report()),
            &[],
            &[],
            &Costless::default(),
        );
        let pos = |s: &str| md.find(s).unwrap_or_else(|| panic!("{s} missing in\n{md}"));
        assert!(pos("high-q") < pos("mid-parent"), "{md}");
        assert!(pos("mid-parent") < pos("mid-plain"), "{md}");
        assert!(pos("mid-plain") < pos("low-q"), "{md}");
    }

    #[test]
    fn inline_defuses_urls_issue_refs_and_closing_keywords() {
        let hostile = "closes https://github.com/o/r/issues/3, Fixes GH-12, resolved #7, \
                       fix o/r#9 and gh-5 see http://x.test";
        let out = inline(hostile, 400);
        assert!(!out.contains("://"), "{out}");
        for (i, _) in out.char_indices() {
            let rest = &out[i..];
            let lower = rest.to_lowercase();
            assert!(
                !(lower.starts_with("gh-") && rest[3..].starts_with(|c: char| c.is_ascii_digit())),
                "{out}"
            );
        }
        for kw in ["close", "fix", "resolve"] {
            let live = out.to_lowercase().match_indices(kw).any(|(i, _)| {
                let after = out[i..].split_whitespace().nth(1).unwrap_or_default();
                after.starts_with('#')
                    || after.contains("://")
                    || after.to_lowercase().starts_with("gh-")
            });
            assert!(!live, "{kw} still live in {out}");
        }
    }

    #[test]
    fn summary_says_which_runtimes_reported_no_cost() {
        let t = task(TaskState::Succeeded);
        let priced = StepRecord {
            cost: Some(ohara_core::task::CostCents(5)),
            ..step(&t, 0, "claude", None)
        };
        let unpriced = step(&t, 1, "my-generic", None);
        let md = summary(
            &t,
            &[priced, unpriced],
            &[],
            Some(&report()),
            &[],
            &[],
            &costless(&["my-generic"]),
        );
        assert!(md.contains("Cost unknown"), "{md}");
        assert!(md.contains("my-generic"), "{md}");
        assert!(!md.contains("unknown for claude"), "{md}");
        let t2 = task(TaskState::Succeeded);
        let only = StepRecord {
            cost: Some(ohara_core::task::CostCents(5)),
            ..step(&t2, 0, "claude", None)
        };
        let md = summary(
            &t2,
            &[only],
            &[],
            Some(&report()),
            &[],
            &[],
            &costless(&["my-generic"]),
        );
        assert!(!md.contains("Cost unknown"), "{md}");
        // A claude step killed before it could report its cost: claude
        // still reports cost, so it is not "unknown".
        let t3 = task(TaskState::Stopped);
        let killed = StepRecord {
            state: ohara_core::task::StepState::Aborted,
            ..step(&t3, 0, "claude", None)
        };
        let md = summary(
            &t3,
            &[killed],
            &[],
            Some(&report()),
            &[],
            &[],
            &costless(&["my-generic"]),
        );
        assert!(!md.contains("Cost unknown"), "{md}");
    }

    #[test]
    fn summary_marks_rubric_unscored() {
        let t = task(TaskState::Succeeded);
        let rubric = Rubric {
            id: "r1".into(),
            criterion: "readable".into(),
            pass_mark: 3,
            scale_max: 5,
        };
        let md = summary(
            &t,
            &[],
            &[],
            Some(&report()),
            &[rubric],
            &[],
            &costless(&["my-generic"]),
        );
        assert!(md.contains("readable"), "{md}");
        assert!(md.contains("not scored in phase 1"), "{md}");
    }

    #[test]
    fn summary_flattens_agent_text_and_lists_rejections_and_failovers() {
        let t = task(TaskState::TimedOut);
        let mut d = decision(
            &t,
            "q\n## injected\n@everyone `x` [l](http://e)",
            CostIfWrong::High,
            DecisionState::Settled,
        );
        d.chosen = "c".repeat(5000);
        let mut r = decision(&t, "dropped", CostIfWrong::Low, DecisionState::Rejected);
        r.rejected_reason = Some("assumption failed".into());
        let steps = [
            step(&t, 0, "claude", None),
            step(&t, 1, "codex", Some("claude")),
        ];
        let mut failing = report();
        failing.report.satisfied = false;
        failing.report.scripts[0].passed = false;
        let md = summary(
            &t,
            &steps,
            &[d, r],
            Some(&failing),
            &[],
            &[],
            &costless(&["my-generic"]),
        );
        assert!(!md.contains("\n## injected"), "{md}");
        assert!(!md.contains("@everyone"), "{md}");
        assert!(md.len() < 4000, "{}", md.len());
        assert!(md.contains("assumption failed"), "{md}");
        assert!(md.contains("claude") && md.contains("codex"), "{md}");
        assert!(md.contains("Not done"), "{md}");
        assert!(md.contains("Script results (round 2)"), "{md}");
        let none = summary(&t, &[], &[], None, &[], &[], &costless(&["my-generic"]));
        assert!(
            none.contains("No check result for the final checkpoint"),
            "{none}"
        );
    }
}
