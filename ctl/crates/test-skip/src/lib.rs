//! A test that returns early because a prerequisite is missing (`no docker
//! on this host`) used to say so only on stderr, which libtest captures and
//! discards for a passing test, so CI could stop running a whole class of
//! tests without a trace (`ci-report-counts-skips`).
//!
//! [`skipping!`] still prints the line, and when [`SKIP_LOG_ENV`] names a
//! file it also appends `<test>\t<reason>` there. In this repository
//! `ci/skips.sh` prints every line into the run log and fails the gate on any
//! test not declared, with a reason, in `ci/skips.tsv`, and
//! `ci/write-test-report.py` carries them as `skipped` in the CI report
//! (`ctl-import-ci-lane`; both files are at the repository root, not under
//! `ctl/`).
//!
//! [`not_run_without!`] is the other case: a test a hand run in the CI image
//! cannot run at all, listed by name in `ci/not-run-in-ci.tsv` with its
//! prerequisite (`ctl-tests-in-ci-image-fixed-or-declared`). Without the
//! prerequisite it prints `not run:` on the process's own stderr, which
//! libtest does not capture, and returns. That line is the whole result: the
//! `ok` libtest prints beside it is no evidence. In the CI lane, or with
//! [`REQUIRE_ENV`] set to 1, a missing prerequisite fails the test instead.

use std::io::Write;
use std::path::Path;

/// The file a CI run collects skips in. Unset: skips are printed only.
pub const SKIP_LOG_ENV: &str = "FORGE_TEST_SKIP_LOG";

/// Set by forgectl's docker_api CI lane, which starts every test that calls
/// [`not_run_without!`], so a missing prerequisite fails there.
pub const LANE_ENV: &str = "FORGE_DOCKER_API_CHILD";

/// Set to 1 on a host that has the prerequisites: a missing one fails.
pub const REQUIRE_ENV: &str = "FORGE_TEST_REQUIRE_PREREQS";

/// Return from the calling test unless `met`, after saying that it did not
/// run: `forge_test_skip::not_run_without!(docker_ok(), "a Docker daemon");`.
/// The test needs a row in `ci/not-run-in-ci.tsv`
/// (`ci/not-run-in-ci-selftest.sh` checks both directions).
#[macro_export]
macro_rules! not_run_without {
    ($met:expr, $needs:expr) => {
        if !$met {
            $crate::not_run(env!("CARGO_CRATE_NAME"), $needs);
            return;
        }
    };
}

/// What [`not_run_without!`] expands to when the prerequisite is missing.
///
/// # Panics
///
/// In the CI lane and under [`REQUIRE_ENV`], with the same line.
pub fn not_run(krate: &str, needs: &str) {
    let line = not_run_line(&test_name(krate), needs);
    let required = std::env::var_os(LANE_ENV).is_some_and(|v| !v.is_empty())
        || std::env::var(REQUIRE_ENV).as_deref() == Ok("1");
    assert!(!required, "{line}");
    let _ = writeln!(std::io::stderr(), "{line}");
    // libtest counts this test as passed, so the line on stderr is not enough: a run that
    // sets SKIP_LOG_ENV gets the test in its CI report as not run, with the third column
    // `hand` (ci/skips.sh), because ci/not-run-in-ci.tsv declares it
    // (`self-skipping-tests-declared-everywhere`).
    if let Some(log) = std::env::var_os(SKIP_LOG_ENV) {
        if let Err(e) = append_hand(Path::new(&log), &test_name(krate), needs) {
            eprintln!(
                "cannot record the not run in {}: {e}",
                Path::new(&log).display()
            );
        }
    }
}

fn not_run_line(test: &str, needs: &str) -> String {
    format!("not run: {test}: needs {needs}")
}

/// Record that the calling test is skipping, then let it return:
/// `forge_test_skip::skipping!("no docker on this host"); return;`. Takes
/// `format!` arguments.
#[macro_export]
macro_rules! skipping {
    ($($arg:tt)+) => {
        $crate::record(env!("CARGO_CRATE_NAME"), &format!($($arg)+))
    };
}

/// What [`skipping!`] expands to: print the line, and append it to the file
/// [`SKIP_LOG_ENV`] names, if any.
pub fn record(krate: &str, reason: &str) {
    let name = test_name(krate);
    eprintln!("not run: {name}: {reason}");
    if let Some(log) = std::env::var_os(SKIP_LOG_ENV) {
        if let Err(e) = append(Path::new(&log), &name, reason) {
            eprintln!(
                "cannot record the skip in {}: {e}",
                Path::new(&log).display()
            );
        }
    }
}

/// `<crate>::<libtest's name for the test>`. libtest names each test's
/// thread after the test; a helper thread or a `--test-threads=1` run has
/// no such name, and the line says so rather than guessing.
pub fn test_name(krate: &str) -> String {
    match std::thread::current().name() {
        Some(name) if name != "main" => format!("{krate}::{name}"),
        _ => format!("{krate}::<unnamed test thread>"),
    }
}

/// Append one `<test>\t<reason>` line. One `write` of the whole line to a
/// file opened for append, so lines from tests running in parallel never
/// interleave.
pub fn append(log: &Path, test: &str, reason: &str) -> std::io::Result<()> {
    append_line(log, test, reason, None)
}

/// Append the line of a test that called [`not_run_without!`]: the reason is `needs <prerequisite>`
/// and a third column, `hand`, tells `ci/skips.sh` that `ci/not-run-in-ci.tsv` declares it.
pub fn append_hand(log: &Path, test: &str, needs: &str) -> std::io::Result<()> {
    append_line(log, test, &format!("needs {needs}"), Some("hand"))
}

fn append_line(log: &Path, test: &str, reason: &str, kind: Option<&str>) -> std::io::Result<()> {
    let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    let line = match kind {
        Some(kind) => format!("{}\t{}\t{kind}\n", clean(test), clean(reason)),
        None => format!("{}\t{}\n", clean(test), clean(reason)),
    };
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?
        .write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_skip_is_named_after_the_test_that_took_it() {
        assert_eq!(
            test_name("forge_test_skip"),
            "forge_test_skip::tests::a_skip_is_named_after_the_test_that_took_it"
        );
    }

    /// This binary again, running [`a_not_run_fixture`] alone, with the two
    /// variables that make a missing prerequisite fatal set as given.
    fn run_fixture(env: &[(&str, &str)]) -> std::process::Output {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "tests::a_not_run_fixture", "--ignored"])
            .env_remove(LANE_ENV)
            .env_remove(REQUIRE_ENV)
            .env_remove(SKIP_LOG_ENV)
            .envs(env.iter().copied());
        command.output().unwrap()
    }

    #[test]
    #[ignore = "spawned by a_missing_prerequisite_says_not_run_and_fails_where_required"]
    fn a_not_run_fixture() {
        crate::not_run_without!(false, "a thing this fixture never has");
        panic!("not_run_without! did not return");
    }

    #[test]
    fn a_missing_prerequisite_says_not_run_and_fails_where_required() {
        let line = "not run: forge_test_skip::tests::a_not_run_fixture: \
                    needs a thing this fixture never has";
        // Said on the real stderr, without --nocapture, and the test returns.
        let out = run_fixture(&[]);
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{out:?}");
        assert!(said.lines().any(|l| l == line), "{said}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "{out:?}"
        );
        for env in [(LANE_ENV, "1000:1000"), (REQUIRE_ENV, "1")] {
            let out = run_fixture(&[env]);
            assert!(!out.status.success(), "{env:?}: {out:?}");
            assert!(
                String::from_utf8_lossy(&out.stdout).contains(line),
                "{env:?}: {out:?}"
            );
        }
    }

    #[test]
    fn a_not_run_reaches_the_skip_log_as_a_hand_line() {
        let log = std::env::temp_dir().join(format!("forge-test-hand-{}", std::process::id()));
        let _ = std::fs::remove_file(&log);
        let out = run_fixture(&[(SKIP_LOG_ENV, log.to_str().unwrap())]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "forge_test_skip::tests::a_not_run_fixture\tneeds a thing this fixture never has\thand\n"
        );
        let _ = std::fs::remove_file(&log);
    }

    #[test]
    fn each_skip_is_one_line_of_test_and_reason() {
        let log = std::env::temp_dir().join(format!("forge-test-skip-{}", std::process::id()));
        let _ = std::fs::remove_file(&log);
        append(&log, "c::a", "no docker\ton\nthis host").unwrap();
        append(&log, "c::b", "needs root").unwrap();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "c::a\tno docker on this host\nc::b\tneeds root\n"
        );
        let _ = std::fs::remove_file(&log);
    }
}
