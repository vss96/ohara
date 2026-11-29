//! `review.html`: a self-contained page for reviewing a finished task.

use std::path::Path;

use ohara_core::task::decision::DecisionRecord;
use ohara_core::task::{StepRecord, TaskRecord};

use crate::contract::check::CheckReport;
use crate::error::{Error, Result};

/// The page skeleton; `__OHARA_DATA__` is replaced by the embedded JSON.
const TEMPLATE: &str = include_str!("review.html.tmpl");

/// JSON made safe to sit inside `<script type="application/json">`: every
/// `<` becomes `\u003c` (so `</script>` and `<!--` cannot occur) and the
/// U+2028/2029 line separators are escaped. Both are valid JSON escapes, so
/// the text parses back to the same data.
fn script_safe(json: &str) -> String {
    json.replace('<', "\\u003c")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Render the page: the task, its steps, decisions and last check, embedded
/// as JSON and drawn by the page's own inline script. No network access.
pub fn render_review_html(
    task: &TaskRecord,
    steps: &[StepRecord],
    decisions: &[DecisionRecord],
    check: &CheckReport,
) -> Result<String> {
    let data = serde_json::json!({
        "task": task,
        "steps": steps,
        "decisions": decisions,
        "check": check,
    });
    let json =
        serde_json::to_string(&data).map_err(|e| Error::Runtime(format!("review data: {e}")))?;
    Ok(TEMPLATE.replace("__OHARA_DATA__", &script_safe(&json)))
}

/// Write the page to `path`.
pub fn write_review_html(
    path: &Path,
    task: &TaskRecord,
    steps: &[StepRecord],
    decisions: &[DecisionRecord],
    check: &CheckReport,
) -> Result<()> {
    std::fs::write(path, render_review_html(task, steps, decisions, check)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::{decision, task};
    use super::*;
    use ohara_core::task::decision::{CostIfWrong, DecisionState};
    use ohara_core::task::TaskState;

    #[test]
    fn review_html_is_self_contained() {
        let t = task(TaskState::Succeeded);
        let d = decision(&t, "which?", CostIfWrong::High, DecisionState::Settled);
        let html = render_review_html(&t, &[], &[d], &CheckReport::default()).unwrap();
        assert!(
            !html.contains("http://") && !html.contains("https://"),
            "{html}"
        );
        assert!(html.contains("prefers-color-scheme: dark"));
        assert!(html.contains("which?"));
        assert!(!html.contains("__OHARA_DATA__"));
    }

    #[test]
    fn review_html_escapes_script_breakouts() {
        let t = task(TaskState::Succeeded);
        let d = decision(
            &t,
            "</script><script>alert(1)</script> \u{2028}",
            CostIfWrong::Low,
            DecisionState::Settled,
        );
        let html = render_review_html(&t, &[], &[d], &CheckReport::default()).unwrap();
        assert!(!html.contains("</script><script>"), "{html}");
        assert_eq!(
            html.matches("</script>").count(),
            2,
            "one inline script closes"
        );
        assert!(!html.contains('\u{2028}'));
    }
}
