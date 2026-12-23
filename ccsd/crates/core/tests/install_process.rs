//! The real `ccsd --profile hardened` and `ccsd-ctl install` on this host
//! (feature `ccsd-m5-isolation-install`, ADR 0030). One UID: no second user is
//! usable here without root. The mount control needs a noexec mount, so a
//! start that passes every control is not run here. It is proven with injected
//! facts in `src/install_tests.rs`.

use std::os::unix::fs::PermissionsExt;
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
    assert_eq!(
        std::fs::metadata(&store).unwrap().permissions().mode(),
        before
    );
}
