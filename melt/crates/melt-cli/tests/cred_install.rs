//! CCSD's hardened install check, run from the `melt` program (feature
//! `ccsd-hardened-install-check-covers-the-melt-program`, ccsd ADR 0030).
//!
//! REAL: the `melt` program, started as `melt cred core` and `melt cred ctl`, and the facts of this host. Nothing is a
//! double. One UID, which owns the `melt` under test, so the program control always fails here on that file. A host
//! that meets it is proven with injected facts in `ccsd/crates/core/src/install_tests.rs`, and by hand, in a container
//! whose root owns `melt`, in `cred_hardened_install_hand_run.rs`.
//!
//! Defeat runs, by hand: make `install check` ignore `--audit-shipper-bin`, and
//! `install_check_inspects_the_shipper_flags_program_and_no_sibling` fails on the path of `ccsd-audit-shipper`. Make
//! `install plan` ignore it, and `the_plan_names_the_one_melt_program` fails on its `chown` line.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The ten controls, in the order the check reports them.
const CONTROLS: [&str; 10] = [
    "core-service-uids",
    "store-dir-owner-mode",
    "socket-dir-owner-mode",
    "socket-file-mode",
    "memory-locking",
    "core-dumps-disabled",
    "no-capabilities",
    "restricted-mounts",
    "no-writable-executables",
    "egress-launcher",
];

/// The `melt` under test, by its resolved path, as the check names the running program.
fn melt() -> PathBuf {
    let p = std::fs::canonicalize(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak()).unwrap();
    assert_ne!(
        std::fs::metadata(&p).unwrap().uid(),
        0,
        "tests never run as root"
    );
    p
}

fn run(mut cmd: Command) -> Output {
    // A build with CCSD's test-only switch would read this and skip controls.
    cmd.env_remove("CCSD_TEST_SKIP_INSTALL_CHECK")
        .output()
        .unwrap()
}

fn cred(role: &str, args: &[&str]) -> Output {
    let mut cmd = Command::new(melt());
    cmd.args(["cred", role]).args(args);
    run(cmd)
}

fn stdout(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

/// An empty store directory and an empty socket directory, each 0700.
struct Host {
    dir: tempfile::TempDir,
    store: PathBuf,
    sock_dir: PathBuf,
}

impl Host {
    fn new() -> Host {
        let dir = tempfile::tempdir().unwrap();
        let (store, sock_dir) = (dir.path().join("store"), dir.path().join("sock"));
        for d in [&store, &sock_dir] {
            std::fs::create_dir(d).unwrap();
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Host {
            dir,
            store,
            sock_dir,
        }
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).to_str().unwrap().into()
    }

    fn socket(&self) -> String {
        self.sock_dir.join("c.sock").to_str().unwrap().into()
    }

    fn check_args(&self, shipper: &Path) -> Vec<String> {
        [
            "install",
            "check",
            "--service-uid",
            "65534",
            "--store-dir",
            self.store.to_str().unwrap(),
            "--socket",
            &self.socket(),
            "--audit-shipper-bin",
            shipper.to_str().unwrap(),
        ]
        .map(String::from)
        .to_vec()
    }
}

/// The reason of the program control, from the report of `install check`.
fn programs_reason(out: &str) -> &str {
    out.lines()
        .find_map(|l| l.strip_prefix("no-writable-executables: FAILED: "))
        .unwrap_or_else(|| panic!("the program control did not fail: {out}"))
}

#[test]
fn a_hardened_core_aborts_naming_the_melt_program_and_creates_nothing() {
    let h = Host::new();
    let melt = melt();
    let shipper = h.path("shipper.json");
    std::fs::write(
        &shipper,
        r#"{"uid":1000,"sink_socket":"/nonexistent-dir/sink"}"#,
    )
    .unwrap();
    let o = cred(
        "core",
        &[
            "--profile",
            "hardened",
            "--socket",
            &h.socket(),
            "--allow-uid",
            "1000",
            "--store",
            h.store.to_str().unwrap(),
            "--create-store",
            "--service-uid",
            "65534",
            "--audit-shipper",
            &shipper,
            "--audit-shipper-bin",
            melt.to_str().unwrap(),
            "--audit-shipper-arg",
            "cred",
            "--audit-shipper-arg",
            "audit-shipper",
            "--receipt-issuer-key",
            &format!("{}:{}", "11".repeat(16), "22".repeat(32)),
            "--seal-service",
            &h.path("seal.sock"),
            "--seal-service-key",
            &"33".repeat(32),
            "--checkpoint-socket",
            &h.path("checkpoint.sock"),
            "--checkpoint-key",
            &"44".repeat(32),
            "--checkpoint-publisher-seed-file",
            &h.path("publisher.seed"),
            "--checkpoint-hardened",
        ],
    );
    let e = stderr(&o);
    assert_eq!(o.status.code(), Some(2), "{e}");
    assert!(e.contains("hardened startup aborted"), "{e}");
    assert!(e.contains("never falls back to development"), "{e}");
    let (_, why) = e
        .split_once("no-writable-executables: ")
        .unwrap_or_else(|| panic!("the program control is not named: {e}"));
    assert!(why.starts_with(&format!("{} is ", melt.display())), "{e}");
    assert!(!e.contains("ccsd-audit-shipper"), "{e}");
    for d in [&h.store, &h.sock_dir] {
        let made: Vec<_> = std::fs::read_dir(d).unwrap().collect();
        assert!(made.is_empty(), "{made:?}");
    }
    // Only what the test itself made is beside them.
    assert_eq!(std::fs::read_dir(h.dir.path()).unwrap().count(), 3);
}

#[test]
fn install_check_prints_the_ten_controls_and_names_the_melt_program() {
    let h = Host::new();
    let melt = melt();
    let args = h.check_args(&melt);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let o = cred("ctl", &args);
    let (out, e) = (stdout(&o), stderr(&o));
    assert_eq!(o.status.code(), Some(1), "{out}{e}");
    let names: Vec<&str> = out.lines().map(|l| l.split(": ").next().unwrap()).collect();
    assert_eq!(names, CONTROLS, "{out}");
    let why = programs_reason(&out);
    assert!(why.starts_with(&format!("{} is ", melt.display())), "{why}");
    assert!(!format!("{out}{e}").contains("ccsd-audit-shipper"), "{out}");
}

/// The same check with a running program that belongs to root, so it gets past that one to the shipper's. The running
/// program is the system's program loader, started on the `melt` file: that is a real start of `melt`, and Linux then
/// names the loader as the program that runs. Started directly, this user's `melt` fails first and hides which shipper
/// path the check would read.
#[test]
fn install_check_inspects_the_shipper_flags_program_and_no_sibling() {
    let h = Host::new();
    let melt = melt();
    let mut cmd = Command::new(loader());
    cmd.arg(&melt)
        .args(["cred", "ctl"])
        .args(h.check_args(&melt));
    let o = run(cmd);
    let (out, e) = (stdout(&o), stderr(&o));
    assert_eq!(o.status.code(), Some(1), "{out}{e}");
    let why = programs_reason(&out);
    assert!(!why.contains("ccsd-audit-shipper"), "{why}");
    assert!(why.starts_with(&format!("{} is ", melt.display())), "{why}");
}

/// The program loader this test process itself was started with.
fn loader() -> PathBuf {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    let p = maps
        .lines()
        .filter_map(|l| l.find('/').map(|at| Path::new(&l[at..])))
        .find(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            name.starts_with("ld-") || name.starts_with("ld.so")
        })
        .expect("a dynamically linked test")
        .to_path_buf();
    assert_eq!(std::fs::metadata(&p).unwrap().uid(), 0, "{}", p.display());
    p
}

#[test]
fn the_plan_names_the_one_melt_program() {
    let melt = melt();
    let m = melt.to_str().unwrap();
    let o = cred(
        "ctl",
        &[
            "install",
            "plan",
            "--core-user",
            "ccsd",
            "--service-user",
            "ccsd-svc",
            "--store-dir",
            "/srv/ccsd/store",
            "--socket",
            "/srv/ccsd/sock/ccsd.sock",
            "--ccsd",
            m,
            "--ccsd-arg",
            "cred",
            "--ccsd-arg",
            "core",
            "--audit-shipper-bin",
            m,
            "--ctl",
            m,
            "--ctl-arg",
            "cred",
            "--ctl-arg",
            "ctl",
        ],
    );
    let out = stdout(&o);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let chown: Vec<&str> = out
        .lines()
        .filter(|l| l.contains("chown root:root"))
        .collect();
    assert_eq!(chown, [format!("chown root:root {m}")]);
    let line = |what: &str| {
        let found: Vec<&str> = out.lines().filter(|l| l.contains(what)).collect();
        assert_eq!(found.len(), 1, "{what}: {out}");
        found[0]
    };
    let (_, start) = line("ExecStart=").split_once("ExecStart=").unwrap();
    assert!(
        start.starts_with(&format!("{m} cred core --profile hardened ")),
        "{start}"
    );
    let check = line("install check ");
    assert!(
        check.contains(&format!(" {m} cred ctl install check --service-uid ")),
        "{check}"
    );
    // The check it tells the operator to run reads this shipper, not a sibling that does not exist.
    assert!(
        check.ends_with(&format!(" --audit-shipper-bin {m}")),
        "{check}"
    );
    let (_, seal) = out
        .split_once("\n# Seal host: ")
        .expect("a seal host block");
    assert!(
        seal.contains(&format!(" {m} cred ctl install check-program\n")),
        "{seal}"
    );
    assert!(!out.contains("ccsd-audit-shipper"), "{out}");
}

#[test]
fn check_program_names_the_melt_program() {
    let melt = melt();
    let o = cred("ctl", &["install", "check-program"]);
    let out = stdout(&o);
    assert_eq!(o.status.code(), Some(1), "{out}{}", stderr(&o));
    assert_eq!(out.lines().count(), 1, "{out}");
    let why = programs_reason(&out);
    assert!(why.starts_with(&format!("{} is ", melt.display())), "{why}");
}
