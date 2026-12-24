//! The AI agent security review record of 11 December 2026
//! (`ccsd-human-security-review-optional`) passes its checker: every finding
//! has a closing commit or plan feature, the reviewer is named as an AI agent
//! with its model, and the human sign-off section is present. The checker's
//! selftest is the defeat run: a finding with no closer, and a human reviewer
//! with no sign-off line, each fail. Shas are not resolved here, because git
//! may be unusable in the CI image; run the checker without `--no-git` by hand
//! for that.

use std::path::PathBuf;
use std::process::Command;

fn root() -> PathBuf {
    PathBuf::from(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).join("../../..")
}

fn checker(args: &[&str]) -> (bool, String) {
    let out = Command::new("python3")
        .arg(root().join("ccsd/crates/audit/tests/check-review-record.py"))
        .args(args)
        .current_dir(root())
        .output()
        .expect("python3 runs");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status.success(), text)
}

#[test]
fn the_ai_agent_review_record_names_a_closer_for_every_finding() {
    let (ok, text) = checker(&[
        "--no-git",
        "ccsd/docs/code-reviews/2026-12-11-m5-ai-agent-security-review.md",
    ]);
    assert!(ok, "{text}");
}

#[test]
fn defeat_run_a_finding_with_no_closer_or_an_unsigned_human_reviewer_fails() {
    let (ok, text) = checker(&["--selftest"]);
    assert!(ok && text.contains("both defeat runs caught"), "{text}");
}
