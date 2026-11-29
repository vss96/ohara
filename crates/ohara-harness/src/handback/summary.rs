//! The hand-back summary: Markdown built from the task's records only.

use ohara_core::task::decision::DecisionRecord;
use ohara_core::task::{StepRecord, TaskRecord};

use super::Delivery;
use crate::contract::check::CheckReport;
use crate::contract::Rubric;

/// Render the Markdown summary.
pub fn summary(
    _task: &TaskRecord,
    _steps: &[StepRecord],
    _decisions: &[DecisionRecord],
    _check: &CheckReport,
    _rubrics: &[Rubric],
    _deliveries: &[Delivery],
) -> String {
    String::new()
}

#[cfg(test)]
mod tests {
    use super::super::test_fixtures::{decision, step, task};
    use super::*;
    use crate::contract::check::ScriptResult;
    use ohara_core::task::decision::{CostIfWrong, DecisionState};
    use ohara_core::task::TaskState;

    fn report() -> CheckReport {
        CheckReport {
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
            &report(),
            &[],
            &[],
        );
        let pos = |s: &str| md.find(s).unwrap_or_else(|| panic!("{s} missing in\n{md}"));
        assert!(pos("high-q") < pos("mid-parent"), "{md}");
        assert!(pos("mid-parent") < pos("mid-plain"), "{md}");
        assert!(pos("mid-plain") < pos("low-q"), "{md}");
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
        let md = summary(&t, &[], &[], &report(), &[rubric], &[]);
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
        failing.satisfied = false;
        failing.scripts[0].passed = false;
        let md = summary(&t, &steps, &[d, r], &failing, &[], &[]);
        assert!(!md.contains("\n## injected"), "{md}");
        assert!(!md.contains("@everyone"), "{md}");
        assert!(md.len() < 4000, "{}", md.len());
        assert!(md.contains("assumption failed"), "{md}");
        assert!(md.contains("claude") && md.contains("codex"), "{md}");
        assert!(md.contains("Not done"), "{md}");
    }
}
