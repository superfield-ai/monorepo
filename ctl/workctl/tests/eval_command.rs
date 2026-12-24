//! `workctl eval` end to end, through the real binary. No model, no network
//! and no plan store: the fake executor generates its runs, and the external
//! fixture arm reads captures this test writes by hand, which is what
//! `ctx-continuation-evaluation-real-run` made a real arm do. Every path is a
//! scratch directory.

// `workctl-flowd-tests-never-touch-real-home`: scratch HOME and XDG dirs
// before any test thread starts; see `forge_core::test_home`.
forge_core::scratch_home_ctor!();

use forge_eval::capture::Capture;
use forge_eval::{Manifest, Outcome, RunObservation};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MANIFEST: &str = include_str!("../../crates/eval/tests/fixtures/manifest.json");

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(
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
    .join(format!("eval-cmd-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn workctl(cwd: &Path, args: &[&str]) -> Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_workctl").unwrap().leak())
        .current_dir(cwd)
        .env_remove("FORGECTL_AGENT")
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

/// The fixture manifest with its `baseline` arm made an external fixture one.
const EXTERNAL_ARM: &str = "baseline";

fn external_manifest_text() -> String {
    MANIFEST.replace(
        "\"id\": \"baseline\", \"kind\": \"fake\"",
        "\"id\": \"baseline\", \"kind\": \"external-fixture\"",
    )
}

/// Write the capture of every planned run of `arm`, each recording a real run
/// that worked in `repository`. This is what the operator-run harness step
/// leaves behind and what a real arm is scored on.
fn write_captures(captures: &Path, text: &str, arm_id: &str, repository: &Path) {
    let m = Manifest::load(text).expect("the fixture manifest loads");
    let arm = m
        .arms
        .iter()
        .find(|a| a.id == arm_id)
        .expect("the manifest has that arm");
    for task in &m.tasks {
        for run in 1..=m.runs_per_arm {
            let mut o = RunObservation::unmeasured(Outcome::Merged);
            o.tokens = Some(1_000 + u64::from(run));
            o.cost_micro_usd = Some(2_000 + u64::from(run));
            let c = Capture::new(
                &arm.id,
                &task.id,
                run,
                ("claude-code", "2.1.237"),
                &arm.model,
                (&repository.display().to_string(), &task.snapshot),
                o,
            );
            let path = captures
                .join(&c.arm)
                .join(&c.task)
                .join(format!("{run}.json"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, c.to_text()).unwrap();
        }
    }
}

#[test]
fn the_external_arm_needs_the_opt_in_the_captures_and_a_run_outside_the_working_repository() {
    let dir = scratch("external");
    // A fake working repository: the directory the tool is run from.
    let repo = dir.join("repo");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(repo.join("inside")).unwrap();
    let text = external_manifest_text();
    let manifest = write_manifest(&dir, &text);
    let m = manifest.to_str().unwrap();

    // The captures of runs that worked in a checkout beside the working
    // repository, and of runs that worked inside it.
    let outside = dir.join("captures-outside");
    let checkout = dir.join("scratch-checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    write_captures(&outside, &text, EXTERNAL_ARM, &checkout);
    let inside = dir.join("captures-inside");
    write_captures(&inside, &text, EXTERNAL_ARM, &repo.join("inside"));

    let run = |results: &Path, args: &[&str]| {
        let mut argv = vec![
            "eval",
            "run",
            "--manifest",
            m,
            "--results",
            results.to_str().unwrap(),
        ];
        argv.extend_from_slice(args);
        workctl(&repo, &argv)
    };

    // No opt-in: refused before any run, and nothing written.
    let no_flag_results = dir.join("no-flag.jsonl");
    let no_flag = run(
        &no_flag_results,
        &["--capture-root", outside.to_str().unwrap()],
    );
    assert_eq!(no_flag.status.code(), Some(6), "{}", err(&no_flag));
    assert!(err(&no_flag).contains("opt-in"), "{}", err(&no_flag));
    assert!(
        !no_flag_results.exists(),
        "a refused run must write nothing"
    );

    // The opt-in, but no captures to read: refused by the directory's name,
    // before any run, because the real run that would fill it never happened.
    let unread_results = dir.join("no-captures.jsonl");
    let nowhere = dir.join("nowhere");
    let unread = run(
        &unread_results,
        &[
            "--allow-external-fixture",
            "--capture-root",
            nowhere.to_str().unwrap(),
        ],
    );
    assert_eq!(unread.status.code(), Some(6), "{}", err(&unread));
    assert!(
        err(&unread).contains(nowhere.to_str().unwrap()),
        "{}",
        err(&unread)
    );
    assert!(!unread_results.exists(), "a refused run must write nothing");

    // The opt-in and readable captures, but the runs worked inside the
    // working repository: refused, and the arm gets no record of its own.
    let inside_results = dir.join("inside.jsonl");
    let o = run(
        &inside_results,
        &[
            "--allow-external-fixture",
            "--capture-root",
            inside.to_str().unwrap(),
        ],
    );
    assert_eq!(o.status.code(), Some(6), "{}", err(&o));
    assert!(err(&o).contains("working repository"), "{}", err(&o));
    assert!(
        !std::fs::read_to_string(&inside_results)
            .unwrap_or_default()
            .contains(EXTERNAL_ARM),
        "a refused real run records nothing for its arm"
    );

    // Everything in place: the whole manifest runs, and what the results
    // carry for the real arm is what its captures recorded.
    let ok_results = dir.join("ok.jsonl");
    let ok = run(
        &ok_results,
        &[
            "--allow-external-fixture",
            "--capture-root",
            outside.to_str().unwrap(),
        ],
    );
    assert!(ok.status.success(), "{}", err(&ok));
    assert!(
        out(&ok).contains("executed 20 skipped 0 interrupted false"),
        "{}",
        out(&ok)
    );
    let lines = std::fs::read_to_string(&ok_results).unwrap();
    assert_eq!(
        lines
            .lines()
            .filter(|l| l.contains(&format!("\"arm\":\"{EXTERNAL_ARM}\"")))
            .count(),
        10,
        "every planned run of the real arm came out of its captures: {lines}"
    );
    assert!(
        lines.contains("\"tokens\":1001"),
        "the captured measurements are the recorded ones: {lines}"
    );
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
    let v = Command::new(&*std::env::var("CARGO_BIN_EXE_workctl").unwrap().leak())
        .arg("--version")
        .output()
        .unwrap();
    assert!(v.status.success());
}
