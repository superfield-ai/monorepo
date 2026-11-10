//! Branch conditions, evaluated by `forge-flow-model`.
//!
//! This module used to hold a second, near-identical copy of
//! `forge_flow_model::conditions`, and the duplication is what let a precedence bug
//! survive in both: `==` was tested before the `&&`/`||` split and before the
//! leading `!` was stripped, so every compound condition — the documented way
//! to write a branch — read as one equality against the literal rest of the
//! line. A fix or a test on either copy said nothing about the other, and the
//! copy the production path calls is the one in `forge-flow-model`.
//!
//! What is left is the re-export, so that `forge_flow::evaluate_condition` and
//! [`crate::evaluate_condition_on`] keep meaning the same thing they always
//! did, and the tests below, which replay `forge-flow-model`'s truth table through
//! this crate's own surfaces. Those two replays go through a `pub use` and a
//! short `for` loop, so they are one check that the deleted copy is really
//! gone rather than merely unused — not a second independent reading of the
//! table. The point is that there is now exactly one answer to "what does this
//! condition mean", whichever crate you ask.
//!
//! [`check_condition`] comes across with it because this crate owns the YAML
//! surface: [`crate::parse_flow_yaml`] is where a branch the evaluator cannot
//! read gets refused, while it is still a file somebody is editing.

pub use forge_flow_model::conditions::{check_condition, evaluate_condition};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::FlowBranch;
    use forge_flow_model::conditions::CONDITION_TRUTH_TABLE;
    use serde_json::json;

    #[test]
    fn equals_true_matches_a_bool_field() {
        assert!(evaluate_condition(".ok == true", &json!({"ok": true})));
        assert!(!evaluate_condition(".ok == true", &json!({"ok": false})));
    }

    #[test]
    fn equals_matches_a_string_field() {
        assert!(evaluate_condition(
            ".status == done",
            &json!({"status": "done"})
        ));
        assert!(!evaluate_condition(
            ".status == done",
            &json!({"status": "pending"})
        ));
    }

    #[test]
    fn equals_matches_a_number_field() {
        assert!(evaluate_condition(".count == 3", &json!({"count": 3})));
        assert!(!evaluate_condition(".count == 3", &json!({"count": 4})));
    }

    #[test]
    fn equals_null_matches_a_missing_or_null_field() {
        assert!(evaluate_condition(".missing == null", &json!({})));
        assert!(evaluate_condition(".x == null", &json!({"x": null})));
        assert!(!evaluate_condition(".x == null", &json!({"x": "present"})));
    }

    #[test]
    fn not_equals_is_the_negation_of_equals() {
        assert!(evaluate_condition(
            ".status != done",
            &json!({"status": "pending"})
        ));
        assert!(!evaluate_condition(
            ".status != done",
            &json!({"status": "done"})
        ));
    }

    #[test]
    fn nested_path_reads_through_an_object() {
        assert!(evaluate_condition(
            ".data.status == ready",
            &json!({"data": {"status": "ready"}})
        ));
    }

    /// The cases the tests above deliberately stopped short of, with a comment
    /// saying they could not be written until the precedence was fixed: a
    /// compound condition, and a leading `!` on the same line as a comparison.
    #[test]
    fn compound_and_negated_conditions_mean_what_the_docs_say() {
        let compound = ".novel == true && .existing_feature == null";
        assert!(evaluate_condition(
            compound,
            &json!({"novel": true, "existing_feature": null})
        ));
        assert!(!evaluate_condition(
            compound,
            &json!({"novel": true, "existing_feature": "auth"})
        ));

        assert!(evaluate_condition(
            ".a == 1 || .b == 2",
            &json!({"a": 9, "b": 2})
        ));
        assert!(evaluate_condition("!.ok == true", &json!({"ok": false})));
        assert!(!evaluate_condition("!.ok == true", &json!({"ok": true})));
    }

    /// Whatever `forge-flow-model` answers, this crate answers — the assertion that
    /// the deleted copy is really gone rather than merely unused.
    #[test]
    fn the_truth_table_holds_through_this_crates_re_export() {
        for (cond, response, expected) in CONDITION_TRUTH_TABLE {
            let value: serde_json::Value = serde_json::from_str(response).unwrap();
            assert_eq!(
                evaluate_condition(cond, &value),
                *expected,
                "condition {:?} against {}",
                cond,
                response
            );
        }
    }

    /// And through the branch picker a routed flow uses, since that,
    /// not the bare predicate, is what a flow's behaviour is made of. A row
    /// that is true must select its branch over the fallthrough that follows
    /// it, and a row that is false must fall through.
    #[test]
    fn the_truth_table_holds_through_the_branch_picker() {
        for (cond, response, expected) in CONDITION_TRUTH_TABLE {
            let value: serde_json::Value = serde_json::from_str(response).unwrap();
            let branches = vec![
                FlowBranch {
                    condition: (*cond).to_string(),
                    goto: "matched".to_string(),
                },
                // Always true — a missing field compares equal to `null` —
                // so a false row lands here rather than merely returning
                // `None`, which would pass even if branching were broken.
                FlowBranch {
                    condition: ".__fallthrough == null".to_string(),
                    goto: "fell-through".to_string(),
                },
            ];
            let want = if *expected { "matched" } else { "fell-through" };
            assert_eq!(
                crate::evaluate_condition_on(&value, &branches).as_deref(),
                Some(want),
                "condition {:?} against {}",
                cond,
                response
            );
        }
    }
}
