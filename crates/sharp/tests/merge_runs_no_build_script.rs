//! `semantic_merge_rust` does not run the merged crate's `build.rs` on the host.
//!
//! The merge gate ends in `cargo check` on the merged scratch tree. That check
//! runs the crate's build script, so it runs in a sandbox
//! (`sharp::cargo_check::CheckRunner`). The fixture crate's `build.rs` writes a
//! marker file. A marker on the host is code the merge executed there.
//!
//! What runs here: the Sharp side, with a fake runner that stands for the
//! sandbox (it never starts cargo), the refusal when no sandbox is configured,
//! the launcher command line and the time limit, and the defeat run with the
//! host runner. What does not run here: a real sandbox launcher confining a
//! real cargo (no network, read-only mounts, the invoking uid). That needs a
//! launcher on the host and is the follow-up in the feature's handoff.

use sharp::cargo_check::{
    CargoOutput, CheckFuture, CheckRequest, CheckRunner, HostCheck, SandboxedCheck,
};
use sharp::semantic_merge::{semantic_merge_rust, FileVersion, MergeOptions};
use sharp::SharpError;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

mod support;
use support::{require_cargo, require_rust_analyzer};

const MAIN_BASE: &str = "fn main() { let _x: i32 = 1; }\n";
const MAIN_OURS: &str = "fn main() { let _x: i32 = 2; }\n";

/// A crate whose build script writes `marker`.
fn crate_with_marker_build_script(marker: &Path) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"marker\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n\n[workspace]\n\n[[bin]]\nname = \"marker\"\npath = \"src/main.rs\"\n",
    )
    .expect("manifest");
    std::fs::write(
        dir.path().join("build.rs"),
        format!(
            "fn main() {{ std::fs::write({:?}, \"ran\").unwrap(); }}\n",
            marker.display().to_string()
        ),
    )
    .expect("build.rs");
    std::fs::create_dir_all(dir.path().join("src")).expect("src");
    std::fs::write(dir.path().join("src/main.rs"), MAIN_BASE).expect("main.rs");
    dir
}

fn versions(main: &Path) -> [Vec<FileVersion>; 3] {
    let v = |c: &str| {
        vec![FileVersion {
            path: main.to_path_buf(),
            content: c.to_string(),
        }]
    };
    [v(MAIN_BASE), v(MAIN_OURS), v(MAIN_BASE)]
}

fn options(root: &Path, check: Arc<dyn CheckRunner>) -> MergeOptions {
    MergeOptions {
        workspace_root: root.to_path_buf(),
        rust_analyzer_path: Some(require_rust_analyzer()),
        ra_timeout_ms: 90_000,
        check,
    }
}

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

#[tokio::test]
async fn the_check_goes_to_the_runner_and_the_build_script_never_runs_on_the_host() {
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let dir = crate_with_marker_build_script(&marker);
    let [base, ours, theirs] = versions(&dir.path().join("src/main.rs"));
    let fake = Arc::new(FakeSandbox::default());

    semantic_merge_rust(&base, &ours, &theirs, &options(dir.path(), fake.clone()))
        .await
        .expect("the fake sandbox passes the merge");

    let seen = fake.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "the merged tree is checked exactly once");
    assert_ne!(
        seen[0].workspace_root,
        dir.path(),
        "the check runs on the scratch copy, never on the caller's tree"
    );
    assert!(
        seen[0].target_dir.is_some(),
        "the build cache is the one writable path"
    );
    assert!(!marker.exists(), "the build script ran on the host");
}

#[tokio::test]
async fn with_no_sandbox_configured_the_merge_is_refused_and_nothing_runs() {
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let dir = crate_with_marker_build_script(&marker);
    let [base, ours, theirs] = versions(&dir.path().join("src/main.rs"));
    let runner = Arc::new(SandboxedCheck::new(None, Duration::from_secs(60)));

    let result = semantic_merge_rust(&base, &ours, &theirs, &options(dir.path(), runner)).await;

    assert!(
        matches!(result, Err(SharpError::SandboxUnavailable(_))),
        "no sandbox must refuse by name, never fall back to the host: {result:?}"
    );
    assert!(!marker.exists(), "the build script ran on the host");
}

/// A launcher is a command line placed before `cargo`. This one is a script
/// that records what it was given and does not start cargo. It proves Sharp's
/// side of the contract, not isolation.
#[cfg(unix)]
fn recording_launcher(dir: &Path, log: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("launcher.sh");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" \"$SHARP_SANDBOX_WORKSPACE\" \"$SHARP_SANDBOX_TARGET\" > {}\n{body}\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
#[tokio::test]
async fn the_launcher_is_put_in_front_of_cargo_and_is_given_the_mounts() {
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let log = work.path().join("launcher.log");
    let launcher = recording_launcher(work.path(), &log, "exit 0");
    let dir = crate_with_marker_build_script(&marker);
    let [base, ours, theirs] = versions(&dir.path().join("src/main.rs"));
    let runner = Arc::new(SandboxedCheck::new(
        Some(vec![launcher.display().to_string()]),
        Duration::from_secs(60),
    ));

    semantic_merge_rust(&base, &ours, &theirs, &options(dir.path(), runner))
        .await
        .expect("a launcher that exits 0 passes the merge");

    let log = std::fs::read_to_string(&log).unwrap();
    let mut lines = log.lines();
    assert_eq!(
        lines.next().unwrap(),
        "cargo check --message-format=json --quiet"
    );
    assert!(lines
        .next()
        .unwrap()
        .starts_with(std::env::temp_dir().to_str().unwrap()));
    assert!(
        !lines.next().unwrap().is_empty(),
        "the writable target is named"
    );
    assert!(!marker.exists(), "the build script ran on the host");
}

#[cfg(unix)]
#[tokio::test]
async fn a_launcher_that_outlives_the_time_limit_is_stopped_and_refuses() {
    let work = TempDir::new().unwrap();
    let log = work.path().join("launcher.log");
    let launcher = recording_launcher(work.path(), &log, "sleep 30");
    let dir = crate_with_marker_build_script(&work.path().join("marker"));
    let [base, ours, theirs] = versions(&dir.path().join("src/main.rs"));
    let runner = Arc::new(SandboxedCheck::new(
        Some(vec![launcher.display().to_string()]),
        Duration::from_millis(500),
    ));

    let started = std::time::Instant::now();
    let result = semantic_merge_rust(&base, &ours, &theirs, &options(dir.path(), runner)).await;

    assert!(
        matches!(result, Err(SharpError::CargoCheckProcess(_))),
        "{result:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(20));
}

/// The defeat run: the plain host check, which is what the gate ran before.
/// The marker appears, so the fake-sandbox test above is not vacuous.
#[tokio::test]
async fn defeat_run_the_plain_host_check_runs_the_build_script_on_the_host() {
    require_cargo();
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let dir = crate_with_marker_build_script(&marker);
    let [base, ours, theirs] = versions(&dir.path().join("src/main.rs"));

    semantic_merge_rust(
        &base,
        &ours,
        &theirs,
        &options(dir.path(), Arc::new(HostCheck)),
    )
    .await
    .expect("the host check compiles the merge");

    assert!(
        marker.exists(),
        "the defeat run must show the marker: the test would otherwise prove nothing"
    );
}

/// The default configuration, with no `SHARP_CHECK_SANDBOX` set, refuses by name
/// and never checks on the host. Defeat run: make `MergeOptions::default` use
/// `HostCheck` and the marker appears, so this test fails.
#[tokio::test]
async fn the_default_options_with_no_sandbox_env_refuse_and_never_run_the_build_script() {
    // The variable is a fact of the process, so the test runs itself in a child without it.
    const CHILD: &str = "SHARP_TEST_NO_SANDBOX_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = "the_default_options_with_no_sandbox_env_refuse_and_never_run_the_build_script";
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(CHILD, "1")
            .env_remove(sharp::cargo_check::SANDBOX_ENV)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && text.contains("1 passed"),
            "{text}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    require_cargo();
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let dir = crate_with_marker_build_script(&marker);
    let [base, ours, theirs] = versions(&dir.path().join("src/main.rs"));
    let opts = MergeOptions {
        workspace_root: dir.path().to_path_buf(),
        rust_analyzer_path: Some(require_rust_analyzer()),
        ra_timeout_ms: 90_000,
        ..MergeOptions::default()
    };

    let result = semantic_merge_rust(&base, &ours, &theirs, &opts).await;

    assert!(
        matches!(result, Err(SharpError::SandboxUnavailable(_))),
        "the default must refuse, not check on the host: {result:?}"
    );
    assert!(!marker.exists(), "the build script ran on the host");
}
