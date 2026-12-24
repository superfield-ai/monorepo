//! `e2e-case-record-out-of-repo-root` and `ctx-continuation-evaluation`, the
//! halves of the two published test records that live in ctl's own source.
//!
//! The other two halves are CI configuration: the gate must export
//! `CONTEXTCTL_E2E_CASE_RECORD` and `CONTEXTCTL_CODING_EVAL_RECORD` under the
//! run's build directory rather than in the checkout, and the report script
//! must print each record into the run log before that per-run directory goes
//! away. `ctl-import-ci-lane` moved both into the monorepo's gate, so their
//! guard moved with them to `scripts/check-ci-config.py` at the repository
//! root; this file no longer reads a `.forgectl.yaml` or a report script of
//! ctl's own, because ctl has neither here.

use std::path::Path;

const CODING_RECORD_ENV: &str = "CONTEXTCTL_CODING_EVAL_RECORD";

fn repo_root() -> &'static Path {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
}

/// The coding evaluation's record must be written by the fixture that
/// measures it, and must never be guessed into the checkout.
#[test]
fn the_coding_evaluation_publishes_its_record_outside_the_checkout() {
    let fixture = repo_root().join("../crates/contextctl/tests/coding_profile.rs");
    let source = std::fs::read_to_string(&fixture).expect("the coding evaluation fixture");
    assert!(
        source.contains(CODING_RECORD_ENV),
        "{} must publish its record to {CODING_RECORD_ENV}",
        fixture.display()
    );
    assert!(
        source.contains("CARGO_TARGET_TMPDIR"),
        "{} must fall back to the build directory, never to the checkout",
        fixture.display()
    );
    let offenders: Vec<&str> = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .filter(|line| line.contains("CARGO_MANIFEST_DIR"))
        .collect();
    assert!(
        offenders.is_empty(),
        "{} resolves a path inside the checkout: {offenders:?}",
        fixture.display()
    );
}

/// The recorder must not go back to deriving a path from the CI report, which
/// is the repository-root write this feature removed.
#[test]
fn the_recorder_never_derives_its_path_from_the_ci_report() {
    let recorder = repo_root().join("../crates/contextctl/tests/continuation_e2e_cases/mod.rs");
    let source = std::fs::read_to_string(&recorder).expect("the continuation e2e recorder");
    let offenders: Vec<&str> = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .filter(|line| line.contains("FORGECTL_CI_REPORT"))
        .collect();
    assert!(
        offenders.is_empty(),
        "{} reads the CI report path again, which is in the worktree root: {offenders:?}",
        recorder.display()
    );
}
