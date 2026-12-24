//! `ctl-sandboxed-run-e2e-gate`: tagging a ctl release refuses a commit the
//! sandboxed end-to-end gate has not passed on.
//!
//! The three defects behind the 22 October 2026 nine-hour stall — a sandbox
//! with no egress, a misread vendor error, and a breaker that blocked a fresh
//! runner — all shipped in a tagged build, because nothing in the release
//! cycle ever ran the path the unattended loop uses. `scripts/sandbox-gate.sh`
//! is that run and `scripts/release-tag.sh` is where its result becomes a
//! condition of tagging; this file is the test of the condition.
//!
//! Needs no docker. The scripts are copied into a scratch git repository and
//! run there — they resolve their own root from their own location — so this
//! never tags, and never records a receipt, in the real checkout. The gate
//! *run* itself is driven with stand-in `docker` and `cargo` on `PATH`,
//! because what is under test here is not the suite but the decision the
//! script makes about it: a run that skipped its container tests must not
//! leave a receipt a release can be cut from.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn ctl_root() -> &'static Path {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
}

/// A scratch git repository holding a copy of the two release scripts, its
/// own receipt directory, and a `bin/` that can be put in front of `PATH`.
struct Gate {
    dir: PathBuf,
}

impl Gate {
    fn new(tag: &str) -> Gate {
        let dir = std::env::temp_dir().join(format!("sandbox-gate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scripts")).unwrap();
        std::fs::create_dir_all(dir.join("receipts")).unwrap();
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        for script in ["sandbox-gate.sh", "release-tag.sh"] {
            let to = dir.join("scripts").join(script);
            std::fs::copy(ctl_root().join("scripts").join(script), &to).unwrap();
            std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let gate = Gate { dir };
        gate.git(&["init", "-q", "-b", "main", "."]);
        gate.git(&["config", "user.email", "t@example.test"]);
        gate.git(&["config", "user.name", "t"]);
        std::fs::write(gate.dir.join("README.md"), "a release to tag\n").unwrap();
        // The receipt directory and the stand-in `PATH` are this fixture's
        // own machinery, not the release's content: ignored, so the gate's
        // own clean-tree check judges the release and not the harness.
        std::fs::write(gate.dir.join(".gitignore"), "bin/\nreceipts/\n").unwrap();
        gate.git(&["add", "-A"]);
        gate.git(&["commit", "-qm", "the release commit"]);
        gate
    }

    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(&self.dir)
            .args(args)
            .output()
            .expect("git must be runnable");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn git_stdout(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(&self.dir)
            .args(args)
            .output()
            .expect("git must be runnable");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn head(&self) -> String {
        self.git_stdout(&["rev-parse", "HEAD"])
    }

    fn script(&self, name: &str, args: &[&str]) -> Output {
        Command::new(self.dir.join("scripts").join(name))
            .current_dir(&self.dir)
            .args(args)
            .env("FORGE_SANDBOX_GATE_DIR", self.dir.join("receipts"))
            // Never the caller's own skip log: under CI that is the run's log, and a stub's
            // fake skip written there fails the run's skip gate (sandbox-gate-test-leaks-skip-log).
            .env("FORGE_TEST_SKIP_LOG", self.dir.join("outer-skips.log"))
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.dir.join("bin").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .output()
            .expect("the script runs")
    }

    /// Record a pass for `sha` by hand — a receipt this host's gate would
    /// have written.
    fn receipt(&self, sha: &str) {
        std::fs::write(
            self.dir.join("receipts").join(sha),
            format!("commit: {sha}\nrecorded: 2026-10-22T00:00:00Z\ntests passed: 6\n"),
        )
        .unwrap();
    }

    fn tags(&self) -> String {
        self.git_stdout(&["tag", "--list"])
    }

    /// Put an executable on the scratch `PATH`, in front of the real one.
    fn stub(&self, name: &str, body: &str) {
        let path = self.dir.join("bin").join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The release step, refusing. No receipt for the commit, so no tag — and the
/// refusal names the commit, the gate, and the command that runs it, because
/// an operator who cannot see the next step reaches for `git tag` directly.
#[test]
fn tagging_a_commit_the_gate_has_not_passed_on_is_refused_and_tags_nothing() {
    let gate = Gate::new("refuses");
    let out = gate.script(
        "release-tag.sh",
        &["ctl-sandboxed-run-e2e-gate/v2026.10.22"],
    );
    let said = text(&out);
    assert!(!out.status.success(), "the tag must be refused:\n{}", said);
    assert!(said.contains("REFUSED"), "{}", said);
    assert!(
        said.contains(&gate.head()),
        "the refusal must name the commit it would have tagged:\n{}",
        said
    );
    assert!(
        said.contains("scripts/sandbox-gate.sh run"),
        "and the command that would clear it:\n{}",
        said
    );
    assert_eq!(gate.tags(), "", "nothing may be tagged: {}", said);
}

/// With the gate recorded for that exact commit, the same command tags — and
/// pushes nothing, because `forgectl backup` is what sends tags and this
/// script only ever says so.
#[test]
fn a_recorded_gate_run_clears_the_tag_for_that_commit_and_nothing_is_pushed() {
    let gate = Gate::new("clears");
    let head = gate.head();
    gate.receipt(&head);

    let out = gate.script(
        "release-tag.sh",
        &["ctl-sandboxed-run-e2e-gate/v2026.10.22"],
    );
    let said = text(&out);
    assert!(out.status.success(), "the tag must be allowed:\n{}", said);
    assert_eq!(gate.tags(), "ctl-sandboxed-run-e2e-gate/v2026.10.22");
    assert_eq!(
        gate.git_stdout(&["rev-list", "-n1", "ctl-sandboxed-run-e2e-gate/v2026.10.22"]),
        head,
        "the tag must point at the commit the gate passed on"
    );
    assert!(
        said.contains("nothing was pushed") && said.contains("forgectl backup"),
        "the script must not push, and must say how to:\n{}",
        said
    );

    // The same tag twice is a mistake, not an idempotent no-op.
    let again = gate.script(
        "release-tag.sh",
        &["ctl-sandboxed-run-e2e-gate/v2026.10.22"],
    );
    assert!(!again.status.success(), "{}", text(&again));
    assert!(text(&again).contains("already exists"), "{}", text(&again));
}

/// A receipt is for one commit, not for the checkout. A second commit on top
/// of a gated one is ungated, which is exactly the case the nine-hour stall
/// came through: the fix is one commit away from the build that shipped.
#[test]
fn a_receipt_for_an_earlier_commit_does_not_clear_the_one_after_it() {
    let gate = Gate::new("per-commit");
    let gated = gate.head();
    gate.receipt(&gated);
    std::fs::write(gate.dir.join("README.md"), "one more change\n").unwrap();
    gate.git(&["add", "-A"]);
    gate.git(&["commit", "-qm", "the commit nobody gated"]);

    let out = gate.script("release-tag.sh", &["v0.11.0"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert_eq!(gate.tags(), "");

    // Naming the gated commit explicitly is allowed, and is the only thing
    // that is.
    let out = gate.script("release-tag.sh", &["--check", "v0.11.0", &gated]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("would tag"), "{}", text(&out));
    assert_eq!(gate.tags(), "", "--check must tag nothing: {}", text(&out));
}

/// A tag of neither documented shape is refused by name: AGENTS.md cuts
/// `<group>/vYYYY.MM.DD` and `v<version>`, and a tag nobody can find is worse
/// than no tag.
#[test]
fn a_tag_name_of_neither_documented_shape_is_refused() {
    let gate = Gate::new("shape");
    gate.receipt(&gate.head());
    for bad in ["release-now", "v2026-10-22", "group/2026.10.22", "latest"] {
        let out = gate.script("release-tag.sh", &[bad]);
        assert!(
            !out.status.success(),
            "{:?} was accepted: {}",
            bad,
            text(&out)
        );
        assert!(
            text(&out).contains("refusing the tag name"),
            "{:?}: {}",
            bad,
            text(&out)
        );
    }
    for good in ["ctl-sandboxed-run-e2e-gate/v2026.10.22", "v0.11.0"] {
        let out = gate.script("release-tag.sh", &["--check", good]);
        assert!(
            out.status.success(),
            "{:?} was refused: {}",
            good,
            text(&out)
        );
    }
    assert_eq!(gate.tags(), "");
}

/// The receipt's own condition, and the reason it exists rather than "run
/// the tests before tagging": on a host without docker every container test
/// in the gate *skips*, and a skip is a pass as far as an exit code is
/// concerned. A run that skipped must leave no receipt, so the tag that would
/// have followed is still refused.
#[test]
fn a_gate_run_whose_tests_skipped_records_nothing_and_still_refuses_the_tag() {
    let gate = Gate::new("skipped");
    gate.stub("docker", "#!/bin/sh\nexit 0\n");
    // A `cargo test` that reports success while recording a skip — exactly
    // what this suite does on a host with no docker. Only `cargo test` records
    // one, as real cargo does: the gate's `cargo build` runs before it.
    gate.stub(
        "cargo",
        "#!/bin/sh\n\
         [ \"$1\" = test ] || exit 0\n\
         printf 'test a_container_test ... ok\\n'\n\
         printf 'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\\n'\n\
         printf 'a_container_test\\tno usable docker on this host\\n' >> \"$FORGE_TEST_SKIP_LOG\"\n\
         exit 0\n",
    );

    let run = gate.script("sandbox-gate.sh", &["run"]);
    let said = text(&run);
    assert!(
        !run.status.success(),
        "a skipping run must not pass:\n{}",
        said
    );
    assert!(
        said.contains("skipped tests") && said.contains("no usable docker"),
        "it must name what skipped:\n{}",
        said
    );
    assert!(
        !gate.dir.join("receipts").join(gate.head()).exists(),
        "a skipping run must record nothing"
    );

    let tag = gate.script("release-tag.sh", &["v0.11.0"]);
    assert!(!tag.status.success(), "{}", text(&tag));
    assert_eq!(gate.tags(), "");
}

/// And the other side of it: a run whose suite really came back `ok` with
/// nothing skipped records a receipt for the commit, which then clears the
/// tag. The receipt names the commit and the tests, so an operator reading it
/// can tell what was actually proven.
#[test]
fn a_clean_gate_run_records_a_receipt_for_the_commit_it_ran_on() {
    let gate = Gate::new("records");
    gate.stub("docker", "#!/bin/sh\nexit 0\n");
    gate.stub(
        "cargo",
        "#!/bin/sh\n\
         printf 'test the_sandboxed_run_merges_one_unit ... ok\\n'\n\
         printf 'test the_proxy_refuses_a_host_no_sandbox_names ... ok\\n'\n\
         printf 'test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\\n'\n\
         exit 0\n",
    );

    let run = gate.script("sandbox-gate.sh", &["run"]);
    let said = text(&run);
    assert!(run.status.success(), "{}", said);
    let receipt = std::fs::read_to_string(gate.dir.join("receipts").join(gate.head()))
        .expect("the receipt must exist");
    assert!(receipt.contains(&gate.head()), "{}", receipt);
    assert!(receipt.contains("tests passed: 2"), "{}", receipt);
    assert!(
        receipt.contains("the_sandboxed_run_merges_one_unit"),
        "the receipt must name what passed:\n{}",
        receipt
    );

    let check = gate.script("sandbox-gate.sh", &["check"]);
    assert!(check.status.success(), "{}", text(&check));
    assert!(text(&check).contains("PASSED"), "{}", text(&check));

    let tag = gate.script("release-tag.sh", &["v0.11.0"]);
    assert!(tag.status.success(), "{}", text(&tag));
    assert_eq!(gate.tags(), "v0.11.0");
}

/// A dirty tree is not the commit the receipt would claim, so the gate
/// refuses to run at all — the same judgement `build.rs` makes with its
/// `-dirty` stamp, and the reason the 22 October runner could not be
/// identified from its own banner.
#[test]
fn the_gate_refuses_to_record_a_run_against_a_dirty_tree() {
    let gate = Gate::new("dirty");
    gate.stub("docker", "#!/bin/sh\nexit 0\n");
    gate.stub("cargo", "#!/bin/sh\nexit 0\n");
    std::fs::write(gate.dir.join("README.md"), "uncommitted\n").unwrap();

    let run = gate.script("sandbox-gate.sh", &["run"]);
    let said = text(&run);
    assert!(!run.status.success(), "{}", said);
    assert!(said.contains("working tree is dirty"), "{}", said);
    assert!(!gate.dir.join("receipts").join(gate.head()).exists());
}

/// Without docker there is no gate at all, and the script says so rather than
/// running a suite that would skip its way to green.
#[test]
fn the_gate_refuses_to_run_where_docker_is_not_usable() {
    let gate = Gate::new("no-docker");
    gate.stub("docker", "#!/bin/sh\nexit 1\n");
    let run = gate.script("sandbox-gate.sh", &["run"]);
    let said = text(&run);
    assert!(!run.status.success(), "{}", said);
    assert!(said.contains("docker is not usable"), "{}", said);
    assert!(!gate.dir.join("receipts").join(gate.head()).exists());
}
