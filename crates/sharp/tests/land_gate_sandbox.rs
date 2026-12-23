//! The land gate and `sharp projection` run the gate command through the sandbox runner seam
//! (`sharp::cargo_check::CheckRunner`), the one `semantic_merge_rust` uses.
//!
//! Canonical docs: `crates/sharp/docs/git-backed-design.md` section 7 (the gate runs in a
//! sandbox). The gate command is the candidate's own code (build scripts, tests), so it never
//! runs on the host unless the caller opts out with `--trusted-tree` (a `HostCheck`).
//!
//! What runs everywhere: a fake runner standing for the sandbox, the refusal with no sandbox
//! configured, and the defeat run on the host runner. The `grant_host_` test runs the real
//! launcher and needs the fastenv host grant (`FASTENV_HOST_GRANT=1`); it prints
//! `not run: <test>: <reason>` otherwise. It is listed in `ci/not-run-in-ci.tsv`.

#[path = "../../../ci/skip_log.rs"]
mod skip_log;

use sharp::cargo_check::{
    CargoOutput, CheckFuture, CheckRequest, CheckRunner, HostCheck, SandboxedCheck,
};
use sharp::gitlib::{self, ObjectId, Repo};
use sharp::land::{self, Options};
use sharp::projection_git;
use sharp::SharpError;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;
use tempfile::TempDir;

const NS: &str = "/usr/local/libexec/fastenv/fastenv-ns";
const REASON: &str = "needs the fastenv host grant: the installed fastenv-ns with its AppArmor \
                      userns profile; set FASTENV_HOST_GRANT=1 on a grant host";
const POLICY: &str = "[gate]\ncommand = \"sh ./gate.sh\"\n";

/// Stands for the sandbox: records the request, starts nothing, passes.
#[derive(Debug, Default)]
struct FakeSandbox {
    seen: Mutex<Vec<CheckRequest>>,
}

impl CheckRunner for FakeSandbox {
    fn run<'a>(&'a self, req: &'a CheckRequest) -> CheckFuture<'a> {
        self.seen.lock().unwrap().push(req.clone());
        Box::pin(async {
            Ok(CargoOutput {
                success: true,
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        })
    }
}

fn commit(repo: &Repo, files: &[(&str, &str)], parents: &[ObjectId]) -> ObjectId {
    let base = parents
        .first()
        .map(|p| gitlib::read_commit(repo, *p).unwrap().tree);
    let edits: Vec<(String, String, ObjectId)> = files
        .iter()
        .map(|(p, c)| {
            let blob = gitlib::write_blob(repo, c.as_bytes()).unwrap();
            (p.to_string(), "100644".to_string(), blob)
        })
        .collect();
    let tree = gitlib::edit_tree(repo, base, &edits, &[]).unwrap();
    gitlib::write_commit(repo, tree, parents, "c\n").unwrap()
}

fn point(repo: &Repo, name: &str, to: ObjectId) {
    gitlib::update_ref_cas(repo, name, to, None, "t").unwrap();
}

fn marker_script(marker: &Path) -> String {
    format!("touch {} 2>/dev/null\nexit 0\n", marker.display())
}

/// Trunk has the policy. The candidate adds `gate.sh`, which writes `marker` on the host.
fn landing_with_marker_gate(dir: &Path, marker: &Path) -> (Repo, ObjectId) {
    let repo = gitlib::init_bare(&dir.join("r.git")).unwrap();
    let base = commit(&repo, &[("a", "1\n"), (".sharp/policy.toml", POLICY)], &[]);
    let script = marker_script(marker);
    let feat = commit(&repo, &[("a", "2\n"), ("gate.sh", &script)], &[base]);
    point(&repo, "refs/heads/main", base);
    point(&repo, "refs/heads/feat", feat);
    (repo, base)
}

/// `main` and `feat` edit different lines of `f.txt`, so the projection merges and runs the gate.
fn both_sides_projection(dir: &Path, marker: &Path) -> Repo {
    let repo = gitlib::init_bare(&dir.join("p.git")).unwrap();
    let text = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";
    let script = marker_script(marker);
    let root = commit(
        &repo,
        &[
            ("f.txt", text),
            ("gate.sh", &script),
            (".sharp/policy.toml", POLICY),
        ],
        &[],
    );
    let main = commit(&repo, &[("f.txt", &text.replace("one", "ONE"))], &[root]);
    let feat = commit(
        &repo,
        &[("f.txt", &text.replace("seven", "SEVEN"))],
        &[root],
    );
    point(&repo, "refs/heads/main", main);
    point(&repo, "refs/heads/feat", feat);
    repo
}

fn opts() -> Options {
    Options {
        no_push: true,
        dry_run: false,
    }
}

#[test]
fn the_land_gate_goes_to_the_runner_and_the_candidate_script_never_runs_on_the_host() {
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let (repo, _) = landing_with_marker_gate(work.path(), &marker);
    let fake = FakeSandbox::default();

    let out = land::land_with(&repo, "feat", "main", &opts(), &fake).expect("the fake passes");

    assert_eq!(out["gate"]["status"], "passed");
    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "the gate command went to the runner once");
    assert_eq!(
        seen[0].command.as_deref(),
        Some(&["sh".to_string(), "./gate.sh".to_string()][..])
    );
    assert!(seen[0].env.contains(&("SHARP_GATE".into(), "1".into())));
    assert!(
        seen[0].target_dir.is_some(),
        "the one writable mount is named"
    );
    assert!(!marker.exists(), "the candidate's script ran on the host");
}

#[test]
fn the_land_gate_refuses_with_sandbox_unavailable_when_none_is_configured() {
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let (repo, base) = landing_with_marker_gate(work.path(), &marker);
    let none = SandboxedCheck::new(None, Duration::from_secs(60));

    let err = land::land_with(&repo, "feat", "main", &opts(), &none).unwrap_err();

    assert!(matches!(err, SharpError::SandboxUnavailable(_)), "{err:?}");
    assert!(!marker.exists(), "the gate fell back to the host");
    assert_eq!(
        gitlib::ref_target(&repo, "refs/heads/main").unwrap(),
        Some(base),
        "a refused landing moves no ref"
    );
}

/// The defeat run: the trusted-tree runner is the host, which is what the gate did before. The
/// marker appears, so "no marker" in the tests above is not vacuous.
#[test]
fn defeat_run_the_host_runner_writes_the_marker_when_landing_a_trusted_tree() {
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let (repo, _) = landing_with_marker_gate(work.path(), &marker);

    let out = land::land_with(&repo, "feat", "main", &opts(), &HostCheck).expect("lands");

    assert_eq!(out["gate"]["status"], "passed");
    assert!(
        marker.exists(),
        "the defeat run must show the marker: the sandbox tests would otherwise prove nothing"
    );
}

#[test]
fn projection_runs_its_gate_through_the_runner_and_never_on_the_host() {
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let repo = both_sides_projection(work.path(), &marker);
    let fake = FakeSandbox::default();

    let p = projection_git::compute_with(&repo, "feat", "main", &fake).expect("clean");

    assert!(p.is_clean());
    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "the projection's gate went to the runner");
    assert_eq!(seen[0].command.as_ref().unwrap()[0], "sh");
    assert!(!marker.exists(), "the candidate's script ran on the host");
}

#[test]
fn projection_refuses_with_sandbox_unavailable_when_none_is_configured() {
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let repo = both_sides_projection(work.path(), &marker);
    let none = SandboxedCheck::new(None, Duration::from_secs(60));

    let err = projection_git::compute_with(&repo, "feat", "main", &none).unwrap_err();

    assert!(matches!(err, SharpError::SandboxUnavailable(_)), "{err:?}");
    assert!(!marker.exists(), "the gate fell back to the host");
}

#[test]
fn defeat_run_the_host_runner_writes_the_marker_when_projecting_a_trusted_tree() {
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let repo = both_sides_projection(work.path(), &marker);

    projection_git::compute_with(&repo, "feat", "main", &HostCheck).expect("clean");

    assert!(marker.exists(), "the defeat run must show the marker");
}

fn launcher() -> PathBuf {
    Path::new((&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()))
        .join("scripts/sharp-check-sandbox")
}

fn grant_host(test: &str) -> bool {
    if std::env::var("FASTENV_HOST_GRANT").as_deref() != Ok("1") {
        skip_log::record_skip(env!("CARGO_CRATE_NAME"), &format!("{test}: {REASON}"));
        return false;
    }
    let probe = Command::new(NS)
        .arg("probe")
        .output()
        .unwrap_or_else(|e| panic!("FASTENV_HOST_GRANT=1, yet {NS} does not start: {e}"));
    assert_eq!(
        String::from_utf8_lossy(&probe.stdout).trim(),
        "ok",
        "FASTENV_HOST_GRANT=1, yet the probe refuses: {probe:?}"
    );
    true
}

#[test]
fn grant_host_the_land_gate_runs_in_the_real_sandbox_and_leaves_no_marker_on_the_host() {
    if !grant_host(
        "grant_host_the_land_gate_runs_in_the_real_sandbox_and_leaves_no_marker_on_the_host",
    ) {
        return;
    }
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let (repo, _) = landing_with_marker_gate(work.path(), &marker);
    let sandbox = SandboxedCheck::new(
        Some(vec![launcher().display().to_string()]),
        Duration::from_secs(300),
    );

    let out = land::land_with(&repo, "feat", "main", &opts(), &sandbox)
        .expect("the gate passes in the sandbox");

    assert_eq!(out["gate"]["status"], "passed", "{out}");
    assert!(
        !marker.exists(),
        "the candidate's script wrote its marker on the host"
    );
}
