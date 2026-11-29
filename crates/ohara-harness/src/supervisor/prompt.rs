//! The builder prompt (`prompts/builder.md`).

use ohara_core::task::decision::{DecisionRecord, DecisionState};

use crate::contract::check::CheckReport;
use crate::contract::Contract;
use crate::draft::render;

const BUILDER: &str = include_str!("../prompts/builder.md");
/// Lines kept from each end of a failing script's log.
const LOG_LINES: usize = 40;

/// The first and last [`LOG_LINES`] lines of `log`, with the gap marked.
fn head_and_tail(log: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    if lines.len() <= 2 * LOG_LINES {
        return lines.join("\n");
    }
    let skipped = lines.len() - 2 * LOG_LINES;
    format!(
        "{}\n... ({skipped} lines omitted) ...\n{}",
        lines[..LOG_LINES].join("\n"),
        lines[lines.len() - LOG_LINES..].join("\n")
    )
}

/// The failing scripts of `report`: why each failed, plus the head and tail
/// of its log.
async fn failures(report: Option<&CheckReport>) -> String {
    let failing: Vec<_> = report
        .map(|r| r.scripts.iter().filter(|s| !s.passed).collect())
        .unwrap_or_default();
    if failing.is_empty() {
        return "Nothing yet: this is the first check of this run.".to_string();
    }
    let mut out = String::new();
    for s in failing {
        out.push_str(&format!("### {}\n\n", s.name));
        for f in &s.failures {
            out.push_str(&format!("- {f}\n"));
        }
        let log = match tokio::fs::read(&s.log).await {
            Ok(bytes) => head_and_tail(&String::from_utf8_lossy(&bytes)),
            Err(e) => format!("(log unavailable: {e})"),
        };
        out.push_str(&format!("\n```\n{log}\n```\n\n"));
    }
    out
}

/// One line per settled decision.
fn settled(decisions: &[DecisionRecord]) -> String {
    let lines: Vec<String> = decisions
        .iter()
        .filter(|d| d.state == DecisionState::Settled)
        .map(|d| format!("- {} → {}", one_line(&d.question), one_line(&d.chosen)))
        .collect();
    if lines.is_empty() {
        return "None yet.".to_string();
    }
    lines.join("\n")
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The prompt for one builder round.
pub(super) async fn builder(
    outcome: &str,
    contract: &Contract,
    last_check: Option<&CheckReport>,
    decisions: &[DecisionRecord],
) -> String {
    render(
        BUILDER,
        &[
            ("outcome", outcome),
            ("contract", &contract.to_toml()),
            ("failures", &failures(last_check).await),
            ("decisions", &settled(decisions)),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_logs_keep_head_and_tail() {
        let log: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        let cut = head_and_tail(&log);
        assert!(cut.starts_with("line 1\n"));
        assert!(cut.contains("line 40\n... (20 lines omitted) ...\nline 61"));
        assert!(cut.ends_with("line 100"));
        assert!(!cut.contains("line 41\n"));
        let short = "a\nb\n";
        assert_eq!(head_and_tail(short), "a\nb");
    }
}
