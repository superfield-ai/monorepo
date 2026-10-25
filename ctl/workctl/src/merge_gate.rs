//! The checks workctl makes before it asks forgectl to merge a feature.
//!
//! Forgectl decides readiness from recorded CI and review facts, and it never
//! reads what an agent said. So a green CI and a passing review can close a
//! feature whose agent reported the work unfinished. This gate holds the merge
//! on two facts forgectl does not see: the open items of the feature's explicit
//! checklist, and the verdict in the latest agent report. Both are read here,
//! so forgectl stays ignorant of LLMs.

use crate::execution_store::ExecutionStore;
use forge_core::{Database, LEGACY_CHECKLIST_GROUP_ID};
use serde_json::Value;
use std::path::Path;

/// The flow step output that carries the agent's final verdict: a flow opts
/// into the report hold by naming this variable in a step's `output:`.
///
/// `ci/workctl-flows/develop-feature.yaml`, the one development flow of this
/// repository's loop, opts in: its last step declares `output: report` and
/// replies `{"done": ..., "unmet": [...]}`
/// (`develop-feature-flow-feedback-precheck-review`). A flow that names no such
/// step has no report, so `report_hold` finds nothing and only the checklist
/// hold fires for it. The hold stays because the variable, not any one flow,
/// is the contract.
pub const REPORT_VARIABLE: &str = "report";

/// Why a merge is held. The variant says whether another agent round can clear
/// the hold: only an unfinished report can, because only the agent can finish
/// the work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeHold {
    /// Explicit checklist items are still open. Only an operator can close them,
    /// or accept the feature by name with `--override-checklist`.
    OpenChecklist(String),
    /// The latest agent report says the work is not done, or cannot be read.
    Report(String),
}

impl MergeHold {
    pub fn reason(&self) -> &str {
        match self {
            MergeHold::OpenChecklist(reason) | MergeHold::Report(reason) => reason,
        }
    }
}

/// The first reason this feature must not merge, or `None` when nothing holds it.
///
/// Checklist is checked before the report, so an operator's open items are the
/// reason reported when both apply. `overrides` names features whose open
/// checklist the operator accepted; it never lifts a report hold.
pub fn merge_hold(
    db: &Database,
    db_path: &Path,
    feature_id: &str,
    overrides: &[String],
) -> Option<MergeHold> {
    if !overrides.iter().any(|o| o == feature_id) {
        let open = open_checklist_items(db, feature_id);
        if !open.is_empty() {
            return Some(MergeHold::OpenChecklist(format!(
                "open checklist items: {}",
                open.join("; ")
            )));
        }
    }
    report_hold(db, db_path, feature_id).map(MergeHold::Report)
}

/// The open items of the feature's operator-owned checklist groups, one
/// `id: text` each. The legacy acceptance-criteria group is left out: its items
/// start pending for every feature with criteria, and nobody completes them by
/// hand. The agent's report judges those criteria instead.
fn open_checklist_items(db: &Database, feature_id: &str) -> Vec<String> {
    let Some(feature) = db.features.get(feature_id) else {
        return Vec::new();
    };
    feature
        .checklist
        .iter()
        .filter(|group| group.id != LEGACY_CHECKLIST_GROUP_ID)
        .flat_map(|group| group.items.iter())
        .filter(|item| !item.is_complete())
        .map(|item| format!("{}: {}", item.id, item.text))
        .collect()
}

/// A hold from the latest agent report. `None` when there is no report on file,
/// since nothing then says the work is unfinished.
fn report_hold(db: &Database, db_path: &Path, feature_id: &str) -> Option<String> {
    let record = match ExecutionStore::at(db_path).get(feature_id) {
        Ok(Some(record)) => record,
        Ok(None) => return None,
        Err(e) => {
            return Some(format!(
                "could not read the execution store for the report: {}",
                e
            ))
        }
    };
    let report = db
        .flow_executions
        .get(&record.exec_id)?
        .state
        .variables
        .get(REPORT_VARIABLE)?;
    report_verdict_hold(report)
}

/// Read one report as the agent's JSON verdict. `done` must be `true` and
/// `unmet` must be empty for the report to clear the hold. Text that is not
/// that verdict is held too, because nothing can show it is finished.
fn report_verdict_hold(report: &str) -> Option<String> {
    let verdict: Value = match serde_json::from_str(report) {
        Ok(value) => value,
        Err(e) => return Some(format!(
            "the latest agent report is not the JSON verdict ({}), so completion cannot be shown",
            e
        )),
    };
    let Some(done) = verdict.get("done").and_then(Value::as_bool) else {
        return Some("the latest agent report has no boolean `done`".to_string());
    };
    let unmet: Vec<&str> = verdict
        .get("unmet")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    match (done, unmet.is_empty()) {
        (true, true) => None,
        (false, _) => Some(format!(
            "the latest agent report says the work is not done; unmet: {}",
            list_or_none(&unmet)
        )),
        (true, false) => Some(format!(
            "the latest agent report lists unmet acceptance criteria: {}",
            unmet.join("; ")
        )),
    }
}

fn list_or_none(items: &[&str]) -> String {
    if items.is_empty() {
        "none listed".to_string()
    } else {
        items.join("; ")
    }
}

#[cfg(test)]
mod tests {
    use super::report_verdict_hold;

    #[test]
    fn a_done_report_with_no_unmet_criteria_clears_the_hold() {
        assert_eq!(report_verdict_hold(r#"{"done": true, "unmet": []}"#), None);
        assert_eq!(report_verdict_hold(r#"{"done": true}"#), None);
    }

    #[test]
    fn a_report_that_is_not_done_holds_and_names_what_is_unmet() {
        let hold = report_verdict_hold(r#"{"done": false, "unmet": ["docs gate"]}"#).expect("held");
        assert!(
            hold.contains("not done") && hold.contains("docs gate"),
            "{hold}"
        );
    }

    #[test]
    fn a_done_report_that_still_lists_unmet_criteria_holds() {
        let hold = report_verdict_hold(r#"{"done": true, "unmet": ["fixture conversion"]}"#)
            .expect("held");
        assert!(hold.contains("fixture conversion"), "{hold}");
    }

    #[test]
    fn a_report_that_is_prose_or_lacks_done_is_held_not_trusted() {
        assert!(report_verdict_hold("The feature is ready to merge.").is_some());
        assert!(report_verdict_hold(r#"{"unmet": []}"#).is_some());
    }
}
