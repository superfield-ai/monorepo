//! `ci-docker-test-lane`: the tests that do not run in the docker_api CI
//! lane are named, with reasons, in the run log and the CI report, and the
//! list cannot rot: every entry names a test that exists.

use std::path::Path;
use std::process::Command;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn run(args: &[&str], lane: bool) -> String {
    let mut cmd = Command::new(root().join("ci/not-run-in-ci.sh"));
    cmd.args(args);
    if lane {
        cmd.env("FORGE_DOCKER_API_CHILD", "65534:65534");
    } else {
        cmd.env_remove("FORGE_DOCKER_API_CHILD");
    }
    let out = cmd.output().expect("the script runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn entries() -> Vec<(String, String)> {
    std::fs::read_to_string(root().join("ci/not-run-in-ci.tsv"))
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .map(|l| {
            let (t, r) = l.split_once('\t').expect("test<TAB>reason");
            (t.to_string(), r.to_string())
        })
        .collect()
}

#[test]
fn the_lane_names_every_test_it_does_not_run_with_its_reason() {
    let entries = entries();
    assert_eq!(
        entries.len(),
        11,
        "3 retired, 4 protected-install, 1 docker build, 3 network connect"
    );
    let log = run(&[], true);
    let report: serde_json::Value = serde_json::from_str(&run(&["--json"], true)).unwrap();
    for (test, reason) in &entries {
        assert!(
            log.contains(&format!("not run in CI: {test} ({reason})")),
            "{log}"
        );
        assert!(
            report
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["test"] == test.as_str() && e["reason"] == reason.as_str()),
            "{report}"
        );
    }
    assert!(
        entries
            .iter()
            .filter(|(_, r)| r == "needs the root opt-in profile, not run in CI")
            .count()
            == 4
    );
}

#[test]
fn outside_the_lane_nothing_is_listed() {
    assert_eq!(run(&[], false), "");
    assert_eq!(run(&["--json"], false), "[]");
}

#[test]
fn every_listed_test_exists() {
    for (test, _) in entries() {
        let (file, name) = test.split_once("::").unwrap();
        let source = std::fs::read_to_string(root().join(file)).unwrap();
        assert!(
            source.contains(&format!("fn {name}(")),
            "{test} is listed but does not exist"
        );
    }
}
