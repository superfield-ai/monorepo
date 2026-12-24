//! The sandbox launcher (`crates/sharp/scripts/sharp-check-sandbox`) confines the merge gate's
//! `cargo check`, run through the real fastenv launcher.
//!
//! Canonical docs: `crates/sharp/docs/git-backed-design.md` section 7, and
//! `crates/fastenv/docs/redesign-architecture.md` sections 3 and 7.
//!
//! The launcher is an external program: Sharp links no Superfield crate
//! (`git-backed-design.md` section 2.2), so these tests start it as a child process, exactly as
//! `sharp::cargo_check::SandboxedCheck` does, and never link fastenv.
//!
//! Each `grant_host_*` test needs the fastenv host grant: a root-installed `fastenv-ns` at
//! `/usr/local/libexec/fastenv/fastenv-ns` with its AppArmor userns profile. It runs when
//! `FASTENV_HOST_GRANT=1` and prints `not run: <test>: <reason>` otherwise, and with the variable
//! set and no working grant it fails. It runs the installed launcher, never a copy: a copy gets
//! no userns grant. Each is listed in `ci/not-run-in-ci.tsv`. Without the grant a green run of
//! this file proves nothing about isolation, and the log says so by name.
//!
//! The tests with no `grant_host_` prefix run everywhere: the refusal when the grant is absent and
//! the defeat run, which shows the same fixture does write its marker when run on the host.

use sharp::cargo_check::{HostCheck, SandboxedCheck};
use sharp::semantic_merge::{semantic_merge_rust, FileVersion, MergeOptions};
use sharp::SharpError;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[path = "../../../ci/skip_log.rs"]
mod skip_log;
mod support;
use support::{require_cargo, require_rust_analyzer};

const NS: &str = "/usr/local/libexec/fastenv/fastenv-ns";
const REASON: &str = "needs the fastenv host grant: the installed fastenv-ns with its AppArmor \
                      userns profile; set FASTENV_HOST_GRANT=1 on a grant host";

fn launcher() -> PathBuf {
    Path::new((&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()))
        .join("scripts/sharp-check-sandbox")
}

/// True when the grant-host tests should run. Prints "not run" otherwise.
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

struct Dirs {
    _root: TempDir,
    ws: PathBuf,
    target: PathBuf,
    outside: PathBuf,
}

/// A read-only tree, a writable target and a directory the sandbox is not given.
fn dirs() -> Dirs {
    let root = TempDir::new().unwrap();
    let ws = root.path().join("ws");
    let target = root.path().join("target");
    let outside = root.path().join("outside");
    for d in [&ws, &target, &outside] {
        std::fs::create_dir(d).unwrap();
    }
    Dirs {
        _root: root,
        ws,
        target,
        outside,
    }
}

/// Run `script` under the launcher the way Sharp does, with the mounts in the environment.
fn sandboxed_sh(d: &Dirs, script: &str, secs: Option<u64>) -> Output {
    let mut cmd = Command::new(launcher());
    cmd.args(["sh", "-c", script])
        .current_dir(&d.ws)
        .env("SHARP_SANDBOX_WORKSPACE", &d.ws)
        .env("SHARP_SANDBOX_TARGET", &d.target)
        .env("SHARP_TEST_SECRET", "hunter2");
    if let Some(s) = secs {
        cmd.env("SHARP_CHECK_SANDBOX_TIMEOUT_SECS", s.to_string());
    }
    cmd.output().expect("the launcher starts")
}

fn text(o: &Output) -> String {
    format!(
        "status {:?}\nstdout: {}\nstderr: {}",
        o.status,
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

// ── The merge gate through the launcher ──────────────────────────────────────

const MAIN_BASE: &str =
    "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\nfn main() { let _x: i32 = GENERATED; }\n";
const MAIN_OURS: &str = "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\nfn main() { let _x: i32 = GENERATED + 1; }\n";
const MAIN_BROKEN: &str = "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\nfn main() { let _x: i32 = \"not an int\"; }\n";

/// A crate whose build script writes `marker` on the host and generates source into `OUT_DIR`.
/// The marker write ignores its result: a sandbox that denies it must not fail the build.
fn crate_with_marker_and_out_dir(marker: &Path) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"marker\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n\n[workspace]\n\n[[bin]]\nname = \"marker\"\npath = \"src/main.rs\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("build.rs"),
        format!(
            "fn main() {{\n    let _ = std::fs::write({:?}, \"ran\");\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    std::fs::write(format!(\"{{out}}/gen.rs\"), \"pub const GENERATED: i32 = 7;\").unwrap();\n}}\n",
            marker.display().to_string()
        ),
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/main.rs"), MAIN_BASE).unwrap();
    dir
}

fn merge_inputs(main: &Path, ours: &str) -> [Vec<FileVersion>; 3] {
    let v = |c: &str| {
        vec![FileVersion {
            path: main.to_path_buf(),
            content: c.to_string(),
        }]
    };
    [v(MAIN_BASE), v(ours), v(MAIN_BASE)]
}

fn options(root: &Path, check: Arc<dyn sharp::cargo_check::CheckRunner>) -> MergeOptions {
    MergeOptions {
        workspace_root: root.to_path_buf(),
        rust_analyzer_path: Some(require_rust_analyzer()),
        ra_timeout_ms: 90_000,
        check,
    }
}

fn through_the_launcher() -> Arc<SandboxedCheck> {
    Arc::new(SandboxedCheck::new(
        Some(vec![launcher().display().to_string()]),
        Duration::from_secs(300),
    ))
}

#[tokio::test]
async fn grant_host_the_marker_build_script_runs_in_the_sandbox_and_leaves_no_marker_on_the_host() {
    if !grant_host(
        "grant_host_the_marker_build_script_runs_in_the_sandbox_and_leaves_no_marker_on_the_host",
    ) {
        return;
    }
    require_cargo();
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let dir = crate_with_marker_and_out_dir(&marker);
    let [base, ours, theirs] = merge_inputs(&dir.path().join("src/main.rs"), MAIN_OURS);

    // A good merge whose build script writes OUT_DIR passes: the sandbox runs a real cargo.
    let merged = semantic_merge_rust(
        &base,
        &ours,
        &theirs,
        &options(dir.path(), through_the_launcher()),
    )
    .await
    .expect("a good merge using OUT_DIR passes through the sandbox");
    assert_eq!(merged.files[0].content, MAIN_OURS);
    assert!(
        !marker.exists(),
        "the build script wrote its marker on the host"
    );

    // The pass is not vacuous: a merge that does not compile is refused with cargo's own diagnostic.
    let [base, ours, theirs] = merge_inputs(&dir.path().join("src/main.rs"), MAIN_BROKEN);
    let refused = semantic_merge_rust(
        &base,
        &ours,
        &theirs,
        &options(dir.path(), through_the_launcher()),
    )
    .await;
    match refused {
        Err(SharpError::MergeRefused { diagnostics }) => {
            assert!(diagnostics.contains("mismatched types"), "{diagnostics}")
        }
        other => panic!("a non-compiling merge must be refused by the sandboxed check: {other:?}"),
    }
    assert!(
        !marker.exists(),
        "the build script wrote its marker on the host"
    );
}

/// The defeat run of the test above: the same fixture and merge on the host, which is what the
/// gate did before. The marker appears, so "no marker" above is not vacuous.
#[tokio::test]
async fn defeat_run_the_same_fixture_without_the_launcher_writes_the_marker_on_the_host() {
    require_cargo();
    let work = TempDir::new().unwrap();
    let marker = work.path().join("marker");
    let dir = crate_with_marker_and_out_dir(&marker);
    let [base, ours, theirs] = merge_inputs(&dir.path().join("src/main.rs"), MAIN_OURS);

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
        "the defeat run must show the marker: the sandbox test would otherwise prove nothing"
    );
}

// ── What the sandbox is ──────────────────────────────────────────────────────

#[test]
fn grant_host_the_sandbox_has_no_network() {
    if !grant_host("grant_host_the_sandbox_has_no_network") {
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let connect = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");

    let d = dirs();
    let out = sandboxed_sh(&d, &format!("bash -c '{connect}'"), None);
    assert!(
        !out.status.success(),
        "the sandbox reached a host service: {}",
        text(&out)
    );
    assert!(
        matches!(listener.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "the host service saw a connection from the sandbox"
    );

    // Nothing but loopback exists, and the host's routes are not there.
    let out = sandboxed_sh(
        &d,
        "ls /sys/class/net 2>/dev/null; awk 'NR>2 {print $1}' /proc/net/dev; \
         awk 'NR>1' /proc/net/route | wc -l",
        None,
    );
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let ifaces: Vec<&str> = stdout.lines().map(str::trim).collect();
    assert_eq!(ifaces, ["lo:", "0"], "{}", text(&out));

    // The defeat run: the same connect, on the host, succeeds. The refusal above is the sandbox.
    let host = Command::new("bash")
        .args(["-c", &connect])
        .output()
        .unwrap();
    assert!(
        host.status.success(),
        "the control connect on the host must succeed: {}",
        text(&host)
    );
    assert!(
        listener.accept().is_ok(),
        "the host service must see the control connection"
    );
}

#[test]
fn grant_host_the_sandbox_cannot_write_the_read_only_tree_and_writes_only_the_target() {
    if !grant_host(
        "grant_host_the_sandbox_cannot_write_the_read_only_tree_and_writes_only_the_target",
    ) {
        return;
    }
    let d = dirs();
    std::fs::write(d.outside.join("host-file"), "host").unwrap();
    std::fs::write(d.ws.join("tracked.rs"), "original").unwrap();
    let (ws, target, outside) = (
        d.ws.display().to_string(),
        d.target.display().to_string(),
        d.outside.display().to_string(),
    );

    let out = sandboxed_sh(
        &d,
        &format!(
            "echo new > {ws}/new.rs; echo \"new=$?\"; \
             echo changed > {ws}/tracked.rs; echo \"tracked=$?\"; \
             rm {ws}/tracked.rs; echo \"rm=$?\"; \
             echo ok > {target}/built; echo \"target=$?\"; \
             echo x > /usr/planted; echo \"usr=$?\"; \
             cat {outside}/host-file; echo \"outside=$?\"; \
             echo scratch > /tmp/scratch; echo \"tmp=$?\""
        ),
        None,
    );
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let codes: Vec<&str> = stdout.lines().filter(|l| l.contains('=')).collect();
    let nonzero = |k: &str| {
        codes
            .iter()
            .any(|l| l.starts_with(&format!("{k}=")) && !l.ends_with("=0"))
    };
    for k in ["new", "tracked", "rm", "usr", "outside"] {
        assert!(
            nonzero(k),
            "the sandbox did not refuse `{k}`: {}",
            text(&out)
        );
    }
    assert!(codes.contains(&"target=0"), "{}", text(&out));
    assert!(codes.contains(&"tmp=0"), "{}", text(&out));

    // The host agrees: the tree is as it was, the target holds the one write, the private /tmp is gone.
    assert!(!d.ws.join("new.rs").exists());
    assert_eq!(
        std::fs::read_to_string(d.ws.join("tracked.rs")).unwrap(),
        "original"
    );
    assert_eq!(
        std::fs::read_to_string(d.target.join("built"))
            .unwrap()
            .trim(),
        "ok"
    );
    assert!(!Path::new("/tmp/scratch").exists());
    assert!(
        !out.stdout.windows(4).any(|w| w == b"host"),
        "{}",
        text(&out)
    );

    // The defeat run: the same writes on the host, with no launcher, succeed.
    let host = Command::new("sh")
        .args(["-c", &format!("echo new > {ws}/new.rs")])
        .status()
        .unwrap();
    assert!(host.success() && d.ws.join("new.rs").exists());
}

#[test]
fn grant_host_the_sandbox_runs_as_the_invoking_uid_and_sees_no_host_secret() {
    if !grant_host("grant_host_the_sandbox_runs_as_the_invoking_uid_and_sees_no_host_secret") {
        return;
    }
    let d = dirs();
    let out = sandboxed_sh(&d, "id -u; id -g; env", None);
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines = stdout.lines();
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    assert_ne!(uid, 0, "run the tests as an ordinary user");
    assert_eq!(lines.next().unwrap(), uid.to_string());
    assert_eq!(lines.next().unwrap(), gid.to_string());
    assert!(
        !stdout.contains("hunter2") && !stdout.contains("SHARP_TEST_SECRET"),
        "the host environment reached the sandbox: {}",
        text(&out)
    );
}

#[test]
fn grant_host_a_command_past_the_time_limit_is_killed_with_what_it_started() {
    if !grant_host("grant_host_a_command_past_the_time_limit_is_killed_with_what_it_started") {
        return;
    }
    let d = dirs();
    let started = Instant::now();
    let out = sandboxed_sh(&d, "sleep 60 & sleep 60", Some(2));
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the limit did not stop the job: {}",
        text(&out)
    );
    assert_eq!(out.status.code(), Some(124), "{}", text(&out));
}

// ── No grant: the launcher refuses and runs nothing ──────────────────────────

#[test]
fn with_no_grant_the_launcher_refuses_and_never_runs_the_command_on_the_host() {
    let d = dirs();
    let marker = d.outside.join("ran");
    let out = Command::new(launcher())
        .args(["sh", "-c", &format!("echo ran > {}", marker.display())])
        .current_dir(&d.ws)
        .env("SHARP_SANDBOX_WORKSPACE", &d.ws)
        .env("SHARP_SANDBOX_TARGET", &d.target)
        .env("FASTENV_NS", d.outside.join("no-such-fastenv-ns"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("fastenv host grant is absent"),
        "{}",
        text(&out)
    );
    assert!(!marker.exists(), "the command ran with no sandbox");
}

#[test]
fn a_launcher_given_no_mounts_refuses() {
    let d = dirs();
    let out = Command::new(launcher())
        .args(["true"])
        .env_remove("SHARP_SANDBOX_WORKSPACE")
        .env_remove("SHARP_SANDBOX_TARGET")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{}", text(&out));
    drop(d);
}
