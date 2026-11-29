//! `review.html`: a self-contained page for reviewing a finished task.

use std::path::Path;

use ohara_core::task::decision::DecisionRecord;
use ohara_core::task::{StepRecord, TaskRecord};

use crate::contract::check::CheckReport;
use crate::error::Result;

/// Render the page.
pub fn render_review_html(
    _task: &TaskRecord,
    _steps: &[StepRecord],
    _decisions: &[DecisionRecord],
    _check: &CheckReport,
) -> Result<String> {
    Ok(String::new())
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
