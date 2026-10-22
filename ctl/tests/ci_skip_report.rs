//! `ci-report-counts-skips`: a test that skips at run time is named, with its
//! reason, in the run log and the CI report, and a skip nobody declared in
//! `ci/skips.tsv` fails the gate by name.

use std::path::{Path, PathBuf};
use std::process::Command;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    /// A skip log holding `skips` and a declared list holding `declared`.
    fn new(tag: &str, skips: &str, declared: &str) -> Fixture {
        let dir = std::env::temp_dir().join(format!("ci-skip-report-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("skips.log"), skips).unwrap();
        std::fs::write(dir.join("declared.tsv"), declared).unwrap();
        Fixture { dir }
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        Command::new(root().join("ci/skips.sh"))
            .args(args)
            .env("FORGE_TEST_SKIP_LOG", self.dir.join("skips.log"))
            .env("FORGE_TEST_SKIPS_DECLARED", self.dir.join("declared.tsv"))
            .output()
            .expect("the script runs")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const SKIP: &str = "suite::tests::needs_docker\tno docker on this host\n";

#[test]
fn a_declared_skip_is_named_with_its_reason_in_the_log_and_the_report() {
    let f = Fixture::new(
        "declared",
        // The same test twice (two calls) is one skip.
        &format!("{SKIP}{SKIP}"),
        "# test<TAB>reason\nsuite::tests::needs_docker\tthe lane has no docker\n",
    );
    let log = f.run(&[]);
    assert!(log.status.success(), "{log:?}");
    assert_eq!(
        String::from_utf8_lossy(&log.stdout),
        "skipped: suite::tests::needs_docker (no docker on this host)\n"
    );
    let report: serde_json::Value = serde_json::from_slice(&f.run(&["--json"]).stdout).unwrap();
    assert_eq!(
        report,
        serde_json::json!([{"test": "suite::tests::needs_docker", "reason": "no docker on this host"}])
    );
}

/// Defeat run: the same skip with nothing declared fails, naming the test.
#[test]
fn an_undeclared_skip_fails_the_gate_by_name() {
    let f = Fixture::new("undeclared", SKIP, "# test<TAB>reason\n");
    let out = f.run(&[]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("1 test(s) skipped without a declaration"),
        "{err}"
    );
    assert!(
        err.contains("suite::tests::needs_docker (no docker on this host)"),
        "{err}"
    );
    // A name with no reason is not a declaration either.
    let f = Fixture::new("noreason", SKIP, "suite::tests::needs_docker\t\n");
    assert_eq!(f.run(&[]).status.code(), Some(1));
}

#[test]
fn with_no_skip_log_nothing_skipped() {
    let out = Command::new(root().join("ci/skips.sh"))
        .arg("--json")
        .env_remove("FORGE_TEST_SKIP_LOG")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "[]");
}

#[test]
fn every_declared_skip_names_a_test_that_skips() {
    for line in std::fs::read_to_string(root().join("ci/skips.tsv"))
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
    {
        let (test, reason) = line.split_once('\t').expect("test<TAB>reason");
        assert!(
            !reason.trim().is_empty(),
            "{test} is declared with no reason"
        );
        let name = test.rsplit("::").next().unwrap();
        let found = Command::new("grep")
            .args(["-rlq", "--include=*.rs", &format!("fn {name}(")])
            .args(["crates", "tests", "src", "workctl"])
            .current_dir(root())
            .status()
            .unwrap();
        assert!(
            found.success(),
            "{test} is declared but no such test exists"
        );
    }
}
