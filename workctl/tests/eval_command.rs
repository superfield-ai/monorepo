//! `workctl eval` end to end, through the real binary. Fake executor only: no
//! model, no network, no plan store. Every path is a scratch directory.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MANIFEST: &str = include_str!("../../crates/eval/tests/fixtures/manifest.json");

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("eval-cmd-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn workctl(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_workctl"))
        .current_dir(cwd)
        .env_remove("FORGECTL_AGENT")
        .env_remove("FORGECTL_CAPS")
        .args(["--db"])
        .arg(cwd.join("plan.db"))
        .args(args)
        .output()
        .expect("workctl runs")
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).to_string()
}
fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).to_string()
}

fn write_manifest(dir: &Path, text: &str) -> PathBuf {
    let p = dir.join("manifest.json");
    std::fs::write(&p, text).unwrap();
    p
}

#[test]
fn plan_run_resume_and_report_work_end_to_end() {
    let dir = scratch("flow");
    let manifest = write_manifest(&dir, MANIFEST);
    let (m, r) = (manifest.to_str().unwrap(), dir.join("results.jsonl"));
    let r = r.to_str().unwrap();

    let plan = workctl(&dir, &["eval", "plan", "--manifest", m]);
    assert!(plan.status.success(), "{}", err(&plan));
    assert!(out(&plan).contains("total runs: 20"));

    let first = workctl(
        &dir,
        &[
            "eval",
            "run",
            "--manifest",
            m,
            "--results",
            r,
            "--stop-after",
            "6",
        ],
    );
    assert!(first.status.success(), "{}", err(&first));
    assert!(
        out(&first).contains("executed 6 skipped 0 interrupted true"),
        "{}",
        out(&first)
    );
    let second = workctl(&dir, &["eval", "run", "--manifest", m, "--results", r]);
    assert!(
        out(&second).contains("executed 14 skipped 6 interrupted false"),
        "{}",
        out(&second)
    );

    let report_dir = dir.join("out");
    let rep = workctl(
        &dir,
        &[
            "eval",
            "report",
            "--manifest",
            m,
            "--results",
            r,
            "--out",
            report_dir.to_str().unwrap(),
        ],
    );
    assert!(rep.status.success(), "{}", err(&rep));
    let md1 = std::fs::read(report_dir.join("report.md")).unwrap();
    let raw1 = std::fs::read(report_dir.join("raw.jsonl")).unwrap();
    let again = workctl(
        &dir,
        &[
            "eval",
            "report",
            "--manifest",
            m,
            "--results",
            r,
            "--out",
            report_dir.to_str().unwrap(),
        ],
    );
    assert!(again.status.success());
    assert_eq!(md1, std::fs::read(report_dir.join("report.md")).unwrap());
    assert_eq!(raw1, std::fs::read(report_dir.join("raw.jsonl")).unwrap());
    assert!(String::from_utf8(md1).unwrap().contains("## Arm baseline"));
}

#[test]
fn an_unmatched_manifest_is_refused_with_the_mismatch_named() {
    let dir = scratch("refuse");
    let bad = MANIFEST.replace("\"runs_per_arm\": 5", "\"runs_per_arm\": 3");
    let manifest = write_manifest(&dir, &bad);
    let o = workctl(
        &dir,
        &["eval", "plan", "--manifest", manifest.to_str().unwrap()],
    );
    assert!(!o.status.success());
    assert!(err(&o).contains("at least 5 runs per arm"), "{}", err(&o));
}

fn external_manifest(dir: &Path) -> PathBuf {
    write_manifest(
        dir,
        &MANIFEST.replace(
            "\"id\": \"baseline\", \"kind\": \"fake\"",
            "\"id\": \"baseline\", \"kind\": \"external-fixture\"",
        ),
    )
}

#[test]
fn the_external_arm_needs_the_opt_in_flag_and_a_fixture_clear_of_the_working_repository() {
    let dir = scratch("external");
    // A fake working repository: the directory the tool is run from.
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("inside")).unwrap();
    let fixture = dir.join("fixture");
    std::fs::create_dir_all(&fixture).unwrap();
    let manifest = external_manifest(&dir);
    let m = manifest.to_str().unwrap();
    let results = dir.join("r.jsonl");
    let r = results.to_str().unwrap();

    let no_flag = workctl(
        &repo,
        &[
            "eval",
            "run",
            "--manifest",
            m,
            "--results",
            r,
            "--fixture-path",
            fixture.to_str().unwrap(),
        ],
    );
    assert_eq!(no_flag.status.code(), Some(6), "{}", err(&no_flag));
    assert!(err(&no_flag).contains("opt-in"), "{}", err(&no_flag));
    assert!(!results.exists(), "a refused run must write nothing");

    for bad in [repo.clone(), repo.join("inside")] {
        let o = workctl(
            &repo,
            &[
                "eval",
                "run",
                "--manifest",
                m,
                "--results",
                r,
                "--allow-external-fixture",
                "--fixture-path",
                bad.to_str().unwrap(),
            ],
        );
        assert_eq!(o.status.code(), Some(6), "{}", err(&o));
        assert!(err(&o).contains("working repository"), "{}", err(&o));
        assert!(!results.exists());
    }
}

#[test]
fn capture_reads_the_stores_without_writing_them() {
    let dir = scratch("capture");
    let db = dir.join("plan.db");
    let parked = format!("{}.parking-store.json", db.display());
    // No stores at all: everything the stores would say is unknown.
    let o = workctl(
        &dir,
        &[
            "eval",
            "capture",
            "--feature",
            "f1",
            "--arm",
            "a",
            "--task",
            "t",
            "--run",
            "1",
            "--outcome",
            "failed",
        ],
    );
    assert!(o.status.success(), "{}", err(&o));
    let line = out(&o);
    assert!(
        line.contains("\"started_at_secs\":null") && line.contains("\"parked_causes\":null"),
        "{line}"
    );
    assert!(
        !Path::new(&parked).exists(),
        "capture must not create store files"
    );

    std::fs::write(&parked, r#"{"records":{"f1":{"feature_id":"f1","exec_id":null,"reason":"Spin","fingerprint":"x","attempts":1,"first_parked_at":1,"last_attempt_at":2,"retry_policy":{"AwaitInputsOrOperator":{"probe_secs":60}},"evidence":null}}}"#).unwrap();
    let before = std::fs::read(&parked).unwrap();
    let o = workctl(
        &dir,
        &[
            "eval",
            "capture",
            "--feature",
            "f1",
            "--arm",
            "a",
            "--task",
            "t",
            "--run",
            "1",
            "--outcome",
            "parked",
            "--tokens",
            "9",
        ],
    );
    assert!(o.status.success(), "{}", err(&o));
    assert!(
        out(&o).contains("\"parked_causes\":[\"spin\"]") && out(&o).contains("\"tokens\":9"),
        "{}",
        out(&o)
    );
    assert_eq!(before, std::fs::read(&parked).unwrap());
}

#[test]
fn eval_shows_in_help_and_its_subcommands_parse() {
    let dir = scratch("help");
    let top = workctl(&dir, &["--help"]);
    assert!(out(&top).contains("eval"), "{}", out(&top));
    let h = workctl(&dir, &["eval", "--help"]);
    let text = out(&h);
    for sub in ["plan", "run", "report", "capture"] {
        assert!(text.contains(sub), "{text}");
    }
    // `--version` still means the binary's version, not a field of eval.
    let v = Command::new(env!("CARGO_BIN_EXE_workctl"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(v.status.success());
}
