//! Feature `melt-scaffold-runs-each-test-once`: a scaffolded app's CI runs each test exactly once. The unit step and the
//! integration step are read from the templates `melt new` writes (`templates/ci-gates.sh` for a forgectl-mode app,
//! `templates/workflows/rust-unit.yml` and `rust-integration.yml` for a GitHub-mode app) and run with real cargo,
//! offline, on a fixture workspace with one lib unit test, one bin unit test and one integration test. Each test name
//! must appear once across the two steps, the unit tests in the unit step and the integration test in the integration
//! step. A fixture with no integration test target must pass the integration step with nothing run.
//! Defeat run: the old pair, `--lib` then `--tests`, run through the same count, reruns the lib unit test.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const GATE: &str = include_str!("../templates/ci-gates.sh");
const UNIT_YML: &str = include_str!("../templates/workflows/rust-unit.yml");
const INTEGRATION_YML: &str = include_str!("../templates/workflows/rust-integration.yml");

const LIB_TEST: &str = "fixture_lib_unit";
const BIN_TEST: &str = "fixture_bin_unit";
const INTEGRATION_TEST: &str = "fixture_integration";

/// A unit step and an integration step, each a bash script as the template runs it.
struct Steps {
    source: &'static str,
    unit: String,
    integration: String,
}

/// The gate's unit line, and its integration block from the `cargo metadata` read to the closing `fi`.
fn gate_steps() -> Steps {
    let lines: Vec<&str> = GATE.lines().collect();
    let unit = lines
        .iter()
        .find(|l| l.starts_with("test_check unit "))
        .expect("the gate has a unit step")
        .to_string();
    let start = lines
        .iter()
        .position(|l| l.starts_with("metadata=$(cargo metadata"))
        .expect("the gate reads cargo metadata before its integration step");
    let end = start
        + lines[start..]
            .iter()
            .position(|l| *l == "fi")
            .expect("the integration block ends with fi");
    let integration = lines[start..=end].join("\n");
    assert!(
        integration.contains("test_check integration "),
        "{integration}"
    );
    Steps {
        source: "ci-gates.sh",
        unit,
        integration,
    }
}

/// The script of a workflow's `run:` step that calls `cargo test`, inline or as a `run: |` block.
fn workflow_run(yml: &str) -> String {
    let lines: Vec<&str> = yml.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("run:") else {
            continue;
        };
        let rest = rest.trim();
        if rest == "|" {
            let indent = line.len() - trimmed.len();
            let body: Vec<String> = lines[i + 1..]
                .iter()
                .take_while(|l| l.trim().is_empty() || l.len() - l.trim_start().len() > indent)
                .map(|l| l.trim_start().to_string())
                .collect();
            let body = body.join("\n");
            if body.contains("cargo test") {
                return body;
            }
        } else if rest.starts_with("cargo test") {
            return rest.to_string();
        }
    }
    panic!("no cargo test step in:\n{yml}");
}

fn workflow_steps() -> Steps {
    Steps {
        source: "rust-unit.yml + rust-integration.yml",
        unit: workflow_run(UNIT_YML),
        integration: workflow_run(INTEGRATION_YML),
    }
}

/// Writes a workspace: crate `a` has a lib unit test, a bin unit test and, with `integration`, an integration test.
/// Crate `b` has no test target of its own beyond its lib.
fn fixture(dir: &Path, integration: bool) {
    let _ = fs::remove_dir_all(dir);
    for d in ["a/src", "b/src"] {
        fs::create_dir_all(dir.join(d)).unwrap();
    }
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for c in ["a", "b"] {
        fs::write(
            dir.join(c).join("Cargo.toml"),
            format!("[package]\nname = \"fixture-{c}\"\nversion = \"0.1.0\"\nedition = \"2021\"\npublish = false\n"),
        )
        .unwrap();
    }
    fs::write(
        dir.join("a/src/lib.rs"),
        format!("#[test]\nfn {LIB_TEST}() {{}}\n"),
    )
    .unwrap();
    fs::write(
        dir.join("a/src/main.rs"),
        format!("fn main() {{}}\n\n#[test]\nfn {BIN_TEST}() {{}}\n"),
    )
    .unwrap();
    fs::write(dir.join("b/src/lib.rs"), "pub fn b() {}\n").unwrap();
    if integration {
        fs::create_dir_all(dir.join("a/tests")).unwrap();
        fs::write(
            dir.join("a/tests/it.rs"),
            format!("#[test]\nfn {INTEGRATION_TEST}() {{}}\n"),
        )
        .unwrap();
    }
    let lock = cargo(dir)
        .args(["generate-lockfile", "--offline"])
        .output()
        .unwrap();
    assert!(lock.status.success(), "{}", text(&lock));
}

fn target_dir() -> PathBuf {
    Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("scaffold-tests-run-once-target")
}

fn cargo(dir: &Path) -> Command {
    let mut c = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    c.current_dir(dir)
        .env("CARGO_TARGET_DIR", target_dir())
        .env("CARGO_NET_OFFLINE", "true");
    c
}

fn text(o: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Runs one step's script under bash in `dir`, as the gate runs it (`test_check` runs its command), and returns the
/// names of the tests it ran, in order.
fn run_step(dir: &Path, script: &str) -> Vec<String> {
    let full = format!("set -euo pipefail\ntest_check() {{ shift; \"$@\"; }}\n{script}\n");
    let out = Command::new("bash")
        .current_dir(dir)
        .env("CARGO_TARGET_DIR", target_dir())
        .env("CARGO_NET_OFFLINE", "true")
        .args(["-c", &full])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "step failed:\n{script}\n{}",
        text(&out)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix("test "))
        .filter_map(|l| l.strip_suffix(" ... ok"))
        .map(String::from)
        .collect()
}

/// Each test name and the steps that ran it.
fn runs(unit: &[String], integration: &[String]) -> BTreeMap<String, Vec<&'static str>> {
    let mut seen: BTreeMap<String, Vec<&'static str>> = BTreeMap::new();
    for (step, names) in [("unit", unit), ("integration", integration)] {
        for n in names {
            seen.entry(n.clone()).or_default().push(step);
        }
    }
    seen
}

fn twice(seen: &BTreeMap<String, Vec<&'static str>>) -> Vec<String> {
    seen.iter()
        .filter(|(_, steps)| steps.len() > 1)
        .map(|(n, steps)| format!("{n} ran in {steps:?}"))
        .collect()
}

#[test]
fn each_scaffold_test_runs_exactly_once_and_in_its_own_step() {
    let dir = Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("scaffold-tests-run-once");
    fixture(&dir, true);
    for steps in [gate_steps(), workflow_steps()] {
        let unit = run_step(&dir, &steps.unit);
        let integration = run_step(&dir, &steps.integration);
        let seen = runs(&unit, &integration);
        assert_eq!(
            twice(&seen),
            Vec::<String>::new(),
            "{}: a test ran twice",
            steps.source
        );
        let want: BTreeMap<String, Vec<&str>> = [
            (BIN_TEST.to_string(), vec!["unit"]),
            (INTEGRATION_TEST.to_string(), vec!["integration"]),
            (LIB_TEST.to_string(), vec!["unit"]),
        ]
        .into_iter()
        .collect();
        assert_eq!(seen, want, "{}", steps.source);
    }

    // Defeat run: the old pair, `--lib` then `--tests`, reruns the lib unit test, and the count above names it.
    let old_unit = run_step(&dir, "cargo test --workspace --lib --locked --offline");
    let old_integration = run_step(&dir, "cargo test --workspace --tests --locked --offline");
    let doubled = twice(&runs(&old_unit, &old_integration));
    assert_eq!(
        doubled,
        vec![format!("{LIB_TEST} ran in [\"unit\", \"integration\"]")]
    );
    let _ = fs::remove_dir_all(&dir);
}

/// `cargo test --test '*'` exits 101 when no target matches. A new app has no integration test target, so its
/// integration step must pass with nothing run. Defeat run: the bare command fails on the same fixture.
#[test]
fn an_app_with_no_integration_target_passes_the_integration_step() {
    let dir = Path::new(
        &*std::env::current_exe()
            .unwrap()
            .ancestors()
            .nth(3)
            .unwrap()
            .join("tmp")
            .to_str()
            .unwrap()
            .to_owned()
            .leak(),
    )
    .join("scaffold-tests-run-once-none");
    fixture(&dir, false);
    for steps in [gate_steps(), workflow_steps()] {
        let ran = run_step(&dir, &steps.integration);
        assert_eq!(ran, Vec::<String>::new(), "{}", steps.source);
    }
    let bare = cargo(&dir)
        .args(["test", "--workspace", "--test", "*", "--locked"])
        .output()
        .unwrap();
    assert!(
        !bare.status.success(),
        "a bare --test '*' passed with no target"
    );
    assert!(
        text(&bare).contains("no test target matches pattern"),
        "{}",
        text(&bare)
    );
    let _ = fs::remove_dir_all(&dir);
}
