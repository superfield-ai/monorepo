//! The independent reviewer's verdict, as the merge gate reads it
//! (`workctl-independent-reviewer-readonly-verdict`).
//!
//! Review used to be derived from the author's own CI facts. An independent
//! review is a second session that never saw the author's transcript, ran in a
//! read-only checkout, and replied with a JSON verdict. `forgectl set-review
//! --verdict-file` stores that reply beside the sha it reviewed. This module
//! decides what the stored text means, and it never reads anything but that
//! text: forgectl does not know a model exists, and a reply it cannot read is
//! unknown, never a pass.
//!
//! The verdict is `{"pass": bool, "findings": [{"cites", "file", "problem",
//! "fix"}]}`. `pass` is true only with no findings. A failing verdict has at
//! least one finding, and every finding cites a criterion or a rule, because a
//! finding with no citation is not a finding.

use crate::types::{Feature, IndependentReview};
use serde_json::Value;

/// What a stored reply says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judgement {
    /// `pass: true` with no findings.
    Pass,
    /// `pass: false`, and every finding cites something. Carries the findings'
    /// citations so a refusal can name them.
    Fail(Vec<String>),
    /// Anything else: not JSON, not an object, no boolean `pass`, `pass` that
    /// contradicts `findings`, or a failing finding with no citation.
    Malformed(String),
}

/// Read one stored reply.
pub fn judge(verdict: &str) -> Judgement {
    let value: Value = match serde_json::from_str(verdict.trim()) {
        Ok(v) => v,
        Err(e) => return Judgement::Malformed(format!("not JSON: {e}")),
    };
    let Some(object) = value.as_object() else {
        return Judgement::Malformed("not a JSON object".to_string());
    };
    let Some(pass) = object.get("pass").and_then(Value::as_bool) else {
        return Judgement::Malformed("no boolean `pass`".to_string());
    };
    let Some(findings) = object.get("findings").and_then(Value::as_array) else {
        return Judgement::Malformed("no `findings` array".to_string());
    };
    if pass {
        return if findings.is_empty() {
            Judgement::Pass
        } else {
            Judgement::Malformed("`pass` is true but `findings` is not empty".to_string())
        };
    }
    if findings.is_empty() {
        return Judgement::Malformed(
            "`pass` is false but there is no finding to act on".to_string(),
        );
    }
    let mut cites = Vec::new();
    for (i, finding) in findings.iter().enumerate() {
        let cite = finding
            .get("cites")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty());
        let problem = finding
            .get("problem")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty());
        match (cite, problem) {
            (Some(cite), Some(_)) => cites.push(cite.to_string()),
            (None, _) => {
                return Judgement::Malformed(format!(
                    "finding {} cites no criterion or rule",
                    i + 1
                ))
            }
            (_, None) => {
                return Judgement::Malformed(format!("finding {} states no problem", i + 1))
            }
        }
    }
    Judgement::Fail(cites)
}

/// The merge-gate reasons the independent review adds for `f`.
///
/// Empty unless `required` (`ci.require_independent_review`). When required:
/// `independent-review-missing` with nothing stored, `independent-review-stale`
/// when the stored sha is not the branch head, `independent-review-malformed`
/// when the reply cannot be read, and `independent-review-fail` when it reads
/// as a failing verdict. A feature with no branch yet has nothing to review.
pub fn reasons(f: &Feature, required: bool) -> Vec<&'static str> {
    if !required || f.status.is_done() || f.branch_sha.is_none() {
        return Vec::new();
    }
    let Some(stored) = f.independent_review.as_ref() else {
        return vec!["independent-review-missing"];
    };
    let mut reasons = Vec::new();
    if Some(stored.sha.as_str()) != f.branch_sha.as_deref() {
        reasons.push("independent-review-stale");
    }
    match judge(&stored.verdict) {
        Judgement::Pass => {}
        Judgement::Fail(_) => reasons.push("independent-review-fail"),
        Judgement::Malformed(_) => reasons.push("independent-review-malformed"),
    }
    reasons
}

/// One line saying what is stored, for `show-feature`.
pub fn describe(stored: Option<&IndependentReview>, branch_sha: Option<&str>) -> String {
    let Some(stored) = stored else {
        return "none".to_string();
    };
    let said = match judge(&stored.verdict) {
        Judgement::Pass => "pass".to_string(),
        Judgement::Fail(cites) => {
            format!("fail ({} finding(s): {})", cites.len(), cites.join("; "))
        }
        Judgement::Malformed(why) => format!("malformed ({why})"),
    };
    let stale = if Some(stored.sha.as_str()) == branch_sha {
        ""
    } else {
        ", stale"
    };
    format!(
        "{said} (sha={}{stale})",
        &stored.sha[..stored.sha.len().min(12)]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feature(branch: &str, stored: Option<(&str, &str)>) -> Feature {
        let mut f = Feature::archived_stub("f", 1);
        f.status = crate::model::FeatureStatus::Specced;
        f.branch_sha = Some(branch.to_string());
        f.independent_review = stored.map(|(sha, verdict)| IndependentReview {
            sha: sha.to_string(),
            verdict: verdict.to_string(),
            recorded_at: 0,
        });
        f
    }

    const PASS: &str = r#"{"pass": true, "findings": []}"#;
    const FAIL: &str = r#"{"pass": false, "findings": [{"cites": "criterion 2", "file": "a.rs", "problem": "no test", "fix": "add one"}]}"#;

    #[test]
    fn a_pass_with_no_findings_reads_as_pass() {
        assert_eq!(judge(PASS), Judgement::Pass);
    }

    #[test]
    fn a_fail_must_cite_a_criterion_or_a_rule() {
        assert_eq!(
            judge(FAIL),
            Judgement::Fail(vec!["criterion 2".to_string()])
        );
        let uncited = r#"{"pass": false, "findings": [{"cites": " ", "problem": "bad"}]}"#;
        assert!(matches!(judge(uncited), Judgement::Malformed(_)));
        let no_cites = r#"{"pass": false, "findings": [{"problem": "bad"}]}"#;
        assert!(matches!(judge(no_cites), Judgement::Malformed(_)));
        let no_problem = r#"{"pass": false, "findings": [{"cites": "c"}]}"#;
        assert!(matches!(judge(no_problem), Judgement::Malformed(_)));
    }

    #[test]
    fn a_verdict_that_contradicts_itself_or_cannot_be_read_is_unknown_not_pass() {
        for text in [
            "",
            "LGTM",
            "[]",
            r#"{"pass": "yes", "findings": []}"#,
            r#"{"pass": true}"#,
            r#"{"findings": []}"#,
            r#"{"pass": true, "findings": [{"cites": "c", "problem": "p"}]}"#,
            r#"{"pass": false, "findings": []}"#,
        ] {
            assert!(
                matches!(judge(text), Judgement::Malformed(_)),
                "{text:?} must not read as a verdict"
            );
        }
    }

    #[test]
    fn the_gate_adds_nothing_unless_it_is_required() {
        assert!(reasons(&feature("abc", None), false).is_empty());
    }

    #[test]
    fn the_gate_refuses_a_missing_malformed_stale_or_failing_verdict() {
        assert_eq!(
            reasons(&feature("abc", None), true),
            vec!["independent-review-missing"]
        );
        assert_eq!(
            reasons(&feature("abc", Some(("abc", "LGTM"))), true),
            vec!["independent-review-malformed"]
        );
        assert_eq!(
            reasons(&feature("new", Some(("old", PASS))), true),
            vec!["independent-review-stale"]
        );
        assert_eq!(
            reasons(&feature("abc", Some(("abc", FAIL))), true),
            vec!["independent-review-fail"]
        );
        assert_eq!(
            reasons(&feature("new", Some(("old", "LGTM"))), true),
            vec!["independent-review-stale", "independent-review-malformed"]
        );
    }

    #[test]
    fn a_passing_verdict_for_the_branch_head_clears_the_gate() {
        assert!(reasons(&feature("abc", Some(("abc", PASS))), true).is_empty());
    }

    #[test]
    fn a_feature_with_no_branch_has_nothing_to_review() {
        let mut f = feature("abc", None);
        f.branch_sha = None;
        assert!(reasons(&f, true).is_empty());
    }
}
