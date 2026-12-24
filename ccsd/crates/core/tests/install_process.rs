//! The real `ccsd --profile hardened` and `ccsd-ctl install` on this host
//! (feature `ccsd-m5-isolation-install`, ADR 0030). One UID: no second user is
//! usable here without root. The mount control needs a noexec mount, so a
//! start that passes every control is not run here. It is proven with injected
//! facts in `src/install_tests.rs`.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::process::{Command, Output};

fn dirs(store_mode: u32) -> (tempfile::TempDir, String, String) {
    let t = tempfile::tempdir().unwrap();
    let store = t.path().join("store");
    let sock_dir = t.path().join("sock");
    for (d, m) in [(&store, store_mode), (&sock_dir, 0o700)] {
        std::fs::create_dir(d).unwrap();
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(m)).unwrap();
    }
    let s = store.to_str().unwrap().to_string();
    let k = sock_dir.join("c.sock").to_str().unwrap().to_string();
    (t, s, k)
}

/// The hardened flags the audit shipper needs (ADR 0011), so the start reaches
/// the install check. The shipper is never started: the check aborts first.
fn shipper_flags(t: &tempfile::TempDir) -> Vec<String> {
    let f = t.path().join("shipper.json");
    std::fs::write(&f, r#"{"uid":1000,"sink_socket":"/nonexistent-dir/sink"}"#).unwrap();
    let key = format!("{}:{}", "11".repeat(16), "22".repeat(32));
    [
        "--audit-shipper",
        f.to_str().unwrap(),
        "--receipt-issuer-key",
        &key,
    ]
    .map(String::from)
    .to_vec()
}

/// The operator seal service and hardened checkpoint flags a hardened start
/// needs (feature `ccsd-review-hardened-start-requires-seal-and-checkpoint`),
/// so the start reaches the install check. Neither service is started: the
/// check aborts first, and the seed file is read only after it.
fn custody_flags(t: &tempfile::TempDir) -> Vec<String> {
    let seal = t.path().join("seal.sock");
    let cp = t.path().join("checkpoint.sock");
    let seed = t.path().join("publisher.seed");
    [
        "--seal-service",
        seal.to_str().unwrap(),
        "--seal-service-key",
        &"33".repeat(32),
        "--checkpoint-socket",
        cp.to_str().unwrap(),
        "--checkpoint-key",
        &"44".repeat(32),
        "--checkpoint-publisher-seed-file",
        seed.to_str().unwrap(),
        "--checkpoint-hardened",
    ]
    .map(String::from)
    .to_vec()
}

fn ccsd(
    t: &tempfile::TempDir,
    store: &str,
    sock: &str,
    extra: &[&str],
    core_dumps: bool,
    env: &[(&str, &str)],
) -> Output {
    let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
    c.args([
        "--socket",
        sock,
        "--allow-uid",
        "1000",
        "--profile",
        "hardened",
    ])
    .args(["--store", store, "--create-store", "--service-uid", "65534"])
    .args(extra)
    .args(shipper_flags(t))
    .args(custody_flags(t))
    .envs(env.iter().copied());
    // SAFETY: setrlimit is async-signal-safe and runs in the forked child.
    unsafe {
        c.pre_exec(move || {
            let v = if core_dumps { libc::RLIM_INFINITY } else { 0 };
            let r = libc::rlimit {
                rlim_cur: v,
                rlim_max: libc::RLIM_INFINITY,
            };
            libc::setrlimit(libc::RLIMIT_CORE, &r);
            Ok(())
        });
    }
    c.output().unwrap()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn hardened_aborts_by_name_for_a_store_directory_of_mode_0755() {
    let (t, store, sock) = dirs(0o755);
    let o = ccsd(&t, &store, &sock, &[], false, &[]);
    let e = err(&o);
    assert_eq!(o.status.code(), Some(2), "{e}");
    assert!(e.contains("store-dir-owner-mode"), "{e}");
    assert!(e.contains("mode 0755"), "{e}");
    assert!(e.contains("never falls back to development"), "{e}");
}

#[test]
fn hardened_aborts_by_name_when_core_dumps_are_enabled() {
    let (t, store, sock) = dirs(0o700);
    let o = ccsd(&t, &store, &sock, &[], true, &[]);
    let e = err(&o);
    assert_eq!(o.status.code(), Some(2), "{e}");
    assert!(e.contains("core-dumps-disabled"), "{e}");
    assert!(e.contains("core dumps are enabled"), "{e}");
}

#[test]
fn hardened_with_no_service_uid_or_no_store_aborts_and_never_runs_as_development() {
    // software-seal-scan: expects a refusal
    let (t, store, sock) = dirs(0o700);
    let o = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .args([
            "--socket",
            &sock,
            "--allow-uid",
            "1000",
            "--profile",
            "hardened",
        ])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("needs --store"), "{}", err(&o));
    let o = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .args([
            "--socket",
            &sock,
            "--allow-uid",
            "1000",
            "--profile",
            "hardened",
        ])
        .args(["--store", &store, "--create-store"])
        .args(shipper_flags(&t))
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("needs --service-uid"), "{}", err(&o));
    assert!(
        !std::path::Path::new(&sock).exists(),
        "the socket was bound"
    );
}

/// Defeat run: with the store directory control skipped (the test-only switch)
/// the same 0755 directory no longer aborts on that control. The two tests above
/// assert it does, so they fail under the switch. This test proves the switch
/// works, which shows the tests above are sensitive to the check.
#[test]
fn defeat_run_skipping_the_store_directory_check_wrongly_gets_past_it() {
    let (t, store, sock) = dirs(0o755);
    let skip = [("CCSD_TEST_SKIP_INSTALL_CHECK", "store-dir-owner-mode")];
    let e = err(&ccsd(&t, &store, &sock, &[], false, &skip));
    assert!(!e.contains("store-dir-owner-mode"), "{e}");
}

#[test]
fn install_check_reports_each_control_by_name_from_real_facts() {
    let (_t, store, sock) = dirs(0o755);
    let o = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args([
            "install",
            "check",
            "--service-uid",
            "65534",
            "--store-dir",
            &store,
        ])
        .args(["--socket", &sock])
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(o.status.code(), Some(1), "{out}");
    for c in ccsd_core::install::CONTROLS {
        assert!(out.contains(&format!("{c}: ")), "{c} missing: {out}");
    }
    assert!(out.contains("store-dir-owner-mode: FAILED"), "{out}");
    assert!(out.contains("memory-locking: met"), "{out}");
    // The ten controls in their order, and the program line as it was before
    // the role flags: the first program that failed, this one, and no other.
    let names: Vec<&str> = out.lines().map(|l| l.split(": ").next().unwrap()).collect();
    let mut want = ccsd_core::install::CONTROLS.to_vec();
    want.push(ccsd_core::install::EGRESS);
    assert_eq!(names, want, "{out}");
    let line = format!("no-writable-executables: FAILED: {}", own_failure(&ctl()));
    assert_eq!(programs_line(&out), line);
}

/// The `ccsd-ctl` under test, by its resolved path. The test's own user owns it.
fn ctl() -> std::path::PathBuf {
    std::fs::canonicalize(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak()).unwrap()
}

/// Why a file this test's own user owns fails the program check.
fn own_failure(p: &std::path::Path) -> String {
    let m = std::fs::metadata(p).unwrap();
    assert_ne!(m.uid(), 0, "tests never run as root");
    let (p, mode) = (p.display(), m.mode() & 0o7777);
    if mode & 0o022 != 0 {
        format!("{p} is group or other writable (mode {mode:04o})")
    } else {
        format!("{p} is owned by uid {}, it must belong to root", m.uid())
    }
}

fn programs_line(out: &str) -> &str {
    let mut l = out
        .lines()
        .filter(|l| l.starts_with("no-writable-executables: "));
    let line = l.next().unwrap_or_else(|| panic!("no program line: {out}"));
    assert!(l.next().is_none(), "two program lines: {out}");
    line
}

/// `ccsd-ctl install ARGS`: its status, standard output and standard error.
fn install(args: &[&str]) -> (Option<i32>, String, String) {
    let o = Command::new(ctl())
        .arg("install")
        .args(args)
        .env_remove("CCSD_TEST_SKIP_INSTALL_CHECK")
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    (o.status.code(), out, err(&o))
}

/// A file the test's own user owns, closed to every other writer.
fn own_program(t: &tempfile::TempDir) -> std::path::PathBuf {
    let p = std::fs::canonicalize(t.path()).unwrap().join("child");
    std::fs::write(&p, "").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[test]
fn install_check_names_the_program_given_for_each_child_role() {
    let (t, store, sock) = dirs(0o700);
    let p = own_program(&t);
    let base = [
        "check",
        "--service-uid",
        "65534",
        "--store-dir",
        &store,
        "--socket",
        &sock,
    ];
    let (_, before, _) = install(&base);
    for flag in ["--pg-broker-bin", "--proxy-bin", "--monitor-bin"] {
        let mut a = base.to_vec();
        a.extend([flag, p.to_str().unwrap()]);
        let (status, out, e) = install(&a);
        assert_eq!(status, Some(1), "{flag}: {out}{e}");
        let line = programs_line(&out);
        assert!(
            line.starts_with("no-writable-executables: FAILED: ")
                && line.contains(&own_failure(&p)),
            "{flag}: {line}"
        );
        // No other line changes.
        assert_eq!(
            out.replace(line, ""),
            before.replace(programs_line(&before), ""),
            "{flag}"
        );
        // The program it runs is not reported twice.
        let me = ctl();
        *a.last_mut().unwrap() = me.to_str().unwrap();
        assert_eq!(install(&a).1, before, "{flag}");
        *a.last_mut().unwrap() = "";
        let (status, _, e) = install(&a);
        assert_eq!(status, Some(2), "{flag}: {e}");
        assert!(e.contains(&format!("{flag} needs a path")), "{e}");
    }
}

/// Defeat run by hand: with `check-program` always `met`, this test fails.
#[test]
fn check_program_passes_a_root_owned_program_and_names_one_this_user_owns() {
    let (status, out, e) = install(&["check-program", "--program", "/usr/bin/env"]);
    assert_eq!(
        (status, out.as_str()),
        (Some(0), "no-writable-executables: met\n"),
        "{e}"
    );
    let t = tempfile::tempdir().unwrap();
    let p = own_program(&t);
    let failed = |p: &std::path::Path| {
        let why = own_failure(p);
        (Some(1), format!("no-writable-executables: FAILED: {why}\n"))
    };
    let (status, out, _) = install(&["check-program", "--program", p.to_str().unwrap()]);
    assert_eq!((status, out), failed(&p));
    // With no --program it is the running program.
    let (status, out, _) = install(&["check-program"]);
    assert_eq!((status, out), failed(&ctl()));
    // A misspelled flag does not check another program than the one meant.
    let (status, out, e) = install(&["check-program", "--programm", "/usr/bin/env"]);
    assert_eq!((status, out.as_str()), (Some(2), ""), "{e}");
    assert!(e.contains("does not take --programm"), "{e}");
}

#[test]
fn install_plan_refuses_an_empty_leading_argument_by_name() {
    for flag in ["--ccsd-arg", "--ctl-arg"] {
        let (status, out, e) = install(&[
            "plan",
            "--core-user",
            "ccsd",
            "--service-user",
            "ccsd-svc",
            "--store-dir",
            "/srv/ccsd/store",
            "--socket",
            "/srv/ccsd/sock/ccsd.sock",
            flag,
            "cred",
            flag,
            "",
        ]);
        assert_eq!((status, out.as_str()), (Some(2), ""), "{flag}: {e}");
        assert!(
            e.contains(&format!("{flag} needs an argument that is not empty")),
            "{e}"
        );
    }
}

/// The service user makes its sockets, so none can be in core's directory. A
/// flag the plan does not know must not silently drop a service's lines.
#[test]
fn install_plan_refuses_a_service_socket_core_does_not_reach() {
    let refused = |flag: &str, value: &str, why: &str| {
        let base = "plan --core-user ccsd --service-user ccsd-svc --store-dir /srv/ccsd/store \
                    --socket /srv/ccsd/sock/ccsd.sock";
        let mut args: Vec<&str> = base.split_whitespace().collect();
        args.extend([flag, value]);
        let (status, out, e) = install(&args);
        assert_eq!((status, out.as_str()), (Some(2), ""), "{flag} {value}: {e}");
        assert!(e.contains(why), "{flag} {value}: {e}");
    };
    for flag in [
        "--seal-socket",
        "--audit-sink-socket",
        "--audit-verifier-socket",
        "--checkpoint-socket",
    ] {
        refused(
            flag,
            "run/s.sock",
            &format!("{flag} needs the absolute path"),
        );
        let same = format!("{flag} is in the directory of core's socket");
        for p in ["/srv/ccsd/sock/s.sock", "/srv//ccsd/./sock/s.sock"] {
            refused(flag, p, &same);
        }
    }
    let unknown = "install plan does not take --seal-sokcet";
    refused("--seal-sokcet", "/srv/svc/s.sock", unknown);
    let alone = "--audit-shipper-arg needs --audit-sink-socket";
    refused("--audit-shipper-arg", "cred", alone);
}

#[test]
fn install_plan_prints_commands_and_changes_nothing() {
    let (_t, store, sock) = dirs(0o700);
    let before = std::fs::metadata(&store).unwrap().permissions().mode();
    let o = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args([
            "install",
            "plan",
            "--core-user",
            "ccsd",
            "--service-user",
            "ccsd-svc",
        ])
        .args(["--store-dir", &store, "--socket", &sock])
        .output()
        .unwrap();
    assert!(o.status.success());
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.contains("useradd") && out.contains("install -d -o ccsd"),
        "{out}"
    );
    // The bytes of the plan before the program flags, at commit 19063c3ee, for
    // this store and socket, then the seal host block.
    let sock_dir = std::path::Path::new(&sock).parent().unwrap();
    let plan_before = include_str!("data/install_plan.txt")
        .replace("/srv/ccsd/sock/ccsd.sock", &sock)
        .replace("/srv/ccsd/sock", sock_dir.to_str().unwrap())
        .replace("/srv/ccsd/store", &store);
    let block = out
        .strip_prefix(plan_before.as_str())
        .unwrap_or_else(|| panic!("the plan's text changed: {out}"));
    assert!(
        block.starts_with("\n# Seal host: ")
            && block.contains("> ccsd-ctl install check-program\n"),
        "{block}"
    );
    assert_eq!(
        std::fs::metadata(&store).unwrap().permissions().mode(),
        before
    );
}
