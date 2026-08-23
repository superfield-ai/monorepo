//! What a caller learns from `fctl`'s exit status about the operation it
//! asked for — as opposed to about the save, which `save_exit_codes.rs`
//! covers.
//!
//! `merge-feature` returning "NOT ready" on stdout and exiting 0 was the
//! defect these pin: `workctl`'s loop and the plugin's `/forgectl:done` both
//! read a zero status as a merge, so a correct refusal became a silent bad
//! merge one step downstream. The whole class went with it — every arm that
//! refused or failed handed back the same `false` that meant "nothing to
//! save", and that value never reached the exit status at all.
//!
//! Real binary, not a library entry point, for the reason
//! `save_exit_codes.rs` gives: the subject is the process's exit status and
//! nothing inside the process that sets it can observe it.
//!
//! The codes are written as literals rather than imported from
//! `forge_core::exit`, deliberately: importing the constant would assert that
//! the binary is self-consistent, and it is the *number* that callers match on.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The operation was correctly refused and nothing was done.
const REFUSED: i32 = 6;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "forgectl-operation-codes-{}-{}",
        name,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Run `fctl --db <store> <args…>` with a clean environment: an inherited
/// `FORGECTL_CAPS` would let a capability refusal (3) stand in for the thing
/// under test.
fn fctl(store: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fctl"))
        .arg("--db")
        .arg(store)
        .args(args)
        .env_remove("FORGECTL_CAPS")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("the fctl binary must be runnable")
}

fn code(out: &Output) -> i32 {
    out.status.code().expect("fctl must not die from a signal")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A store holding one feature that is nowhere near merge-ready.
fn store_with_a_feature(name: &str) -> (PathBuf, PathBuf) {
    let root = scratch(name);
    let store = root.join("proj.plan");
    let out = fctl(
        &store,
        &["add-feature", "auth", "users cannot log in", "feature/auth"],
    );
    assert_eq!(code(&out), 0, "stderr:\n{}", stderr(&out));
    (root, store)
}

/// The headline: a merge the forge refuses exits non-zero, and says why on
/// stderr.
///
/// Both halves matter to the caller that broke. `workctl`'s `merge_feature`
/// checks the status and reads stderr for the reason; a refusal on stdout
/// behind a zero exit gave it neither.
#[test]
fn a_blocked_merge_exits_with_the_refusal_code() {
    let (root, store) = store_with_a_feature("blocked-merge");

    let out = fctl(&store, &["merge-feature", "auth"]);
    assert_eq!(
        code(&out),
        REFUSED,
        "a refused merge must not read as a merge;\nstdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("NOT ready"),
        "the reason belongs where a caller that checks status will look:\n{}",
        stderr(&out)
    );
    assert!(
        !stdout(&out).contains("Merged"),
        "nothing may claim a merge happened:\n{}",
        stdout(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A merge of an id the plan does not hold is the same kind of event: refused,
/// non-zero, and nothing touched.
#[test]
fn a_merge_of_an_unknown_id_is_refused() {
    let (root, store) = store_with_a_feature("unknown-merge");

    let out = fctl(&store, &["merge-feature", "no-such-feature"]);
    assert_eq!(code(&out), REFUSED, "stdout:\n{}", stdout(&out));
    assert!(
        stderr(&out).contains("no-such-feature"),
        "stderr:\n{}",
        stderr(&out)
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A mutation aimed at an id that is not there is refused rather than reported
/// as a correction that landed.
#[test]
fn a_mutation_against_an_unknown_id_is_refused() {
    let (root, store) = store_with_a_feature("unknown-mutation");

    let out = fctl(&store, &["set-handoff", "no-such-feature", "do the thing"]);
    assert_eq!(code(&out), REFUSED, "stdout:\n{}", stdout(&out));
    assert!(
        !store.join("features/no-such-feature.yaml").exists(),
        "a refused mutation must leave nothing behind"
    );

    // And the mutation that does aim at a real id still exits 0.
    let good = fctl(
        &store,
        &["set-handoff", "auth", "start with the session store"],
    );
    assert_eq!(code(&good), 0, "stderr:\n{}", stderr(&good));

    let _ = std::fs::remove_dir_all(&root);
}

/// **A contract, not an oversight.** `check-merge-ready` answers a question,
/// and "not ready" is that question answered. It stays exit 0.
///
/// `/forgectl:done` runs it as step 3 of a checklist and the operator's loop
/// runs it before deciding whether to merge; both read the text. Turning a
/// negative answer into a failure would break every one of those callers, and
/// `merge-feature` — the command that was asked to *do* something — is where
/// the refusal belongs. The same rule holds for `validate-feature` and the
/// audits.
#[test]
fn a_command_that_answers_a_question_still_exits_zero_when_the_answer_is_no() {
    let (root, store) = store_with_a_feature("verdicts");

    let ready = fctl(&store, &["check-merge-ready", "auth"]);
    assert_eq!(
        code(&ready),
        0,
        "check-merge-ready must stay a question;\nstdout:\n{}",
        stdout(&ready)
    );
    assert!(stdout(&ready).contains("NOT ready"), "{}", stdout(&ready));

    let validated = fctl(&store, &["validate-feature", "auth"]);
    assert_eq!(code(&validated), 0, "stdout:\n{}", stdout(&validated));

    let audit = fctl(&store, &["audit-features"]);
    assert_eq!(code(&audit), 0, "stdout:\n{}", stdout(&audit));

    let _ = std::fs::remove_dir_all(&root);
}

/// The one exception to the rule above: an id the plan does not hold is not an
/// answer, because there was nothing to look at.
#[test]
fn an_inspection_of_an_unknown_id_is_refused_rather_than_answered() {
    let (root, store) = store_with_a_feature("unknown-inspection");

    let out = fctl(&store, &["check-merge-ready", "no-such-feature"]);
    assert_eq!(
        code(&out),
        REFUSED,
        "a typo must not come back as a verdict;\nstdout:\n{}",
        stdout(&out)
    );
    assert!(
        !stdout(&out).contains("NOT ready"),
        "and must not be dressed up as one:\n{}",
        stdout(&out)
    );

    let shown = fctl(&store, &["show-feature", "no-such-feature"]);
    assert_eq!(code(&shown), REFUSED, "stdout:\n{}", stdout(&shown));

    let _ = std::fs::remove_dir_all(&root);
}

/// The refusal code has to be distinguishable from everything this binary
/// already spends, or it carries no information.
///
/// 1 is a dirty trunk and the ordinary failure, 2 is a bad invocation, 3 is a
/// capability refusal, 4 and 5 are the save outcomes, 128 is "the question
/// does not apply here". This pins the two reachable without a git repository
/// and asserts the rest by construction.
#[test]
fn the_refusal_code_does_not_collide_with_the_codes_already_in_use() {
    let root = scratch("collide");
    let store = root.join("proj.plan");

    let capability = Command::new(env!("CARGO_BIN_EXE_fctl"))
        .arg("--db")
        .arg(&store)
        .args(["add-feature", "a", "a problem", "feature/a"])
        .env("FORGECTL_CAPS", "")
        .output()
        .expect("the fctl binary must be runnable");
    assert_eq!(capability.status.code(), Some(3));

    let usage = fctl(&store, &["no-such-command"]);
    assert_eq!(code(&usage), 2, "a bad invocation is 2");

    for taken in [0, 1, 2, 3, 4, 5, 128] {
        assert_ne!(REFUSED, taken, "the refusal code must be its own");
    }

    let _ = std::fs::remove_dir_all(&root);
}
