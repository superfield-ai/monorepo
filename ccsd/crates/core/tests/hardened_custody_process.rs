//! The real `ccsd --profile hardened` refuses the development KEK and a start
//! with no external checkpoint store (feature
//! `ccsd-review-hardened-start-requires-seal-and-checkpoint`, review finding I1
//! of `ccsd/docs/code-reviews/2026-12-11-m5-ai-agent-security-review.md`).
//!
//! A hardened start needs `--seal-service` (with `--service-uid` and the pinned
//! `--seal-service-key`), and `--checkpoint-socket` with `--checkpoint-key`,
//! `--checkpoint-publisher-seed-file` and `--checkpoint-hardened`. `--kek-dir`
//! is an unknown flag since the software seal was retired (feature
//! `ccsd-software-seal-retired`), so no software KEK directory exists. Each refusal
//! exits 2, names the flag, and binds no socket.
//!
//! One UID. No hardened start passes every install control on this host (the
//! mount control needs a noexec mount), so the defeat run skips every install
//! control with the test-only switch to reach a serving daemon.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use ccsd_protocol::{read_frame, write_frame, Frame, Message};

struct Env {
    t: tempfile::TempDir,
    store: PathBuf,
    sock: PathBuf,
}

fn env() -> Env {
    let t = tempfile::tempdir().unwrap();
    let store = t.path().join("store");
    let sock_dir = t.path().join("sock");
    for d in [&store, &sock_dir] {
        std::fs::create_dir(d).unwrap();
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let sock = sock_dir.join("c.sock");
    Env { t, store, sock }
}

fn me() -> String {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }.to_string()
}

impl Env {
    fn path(&self, name: &str) -> String {
        self.t.path().join(name).to_str().unwrap().to_string()
    }

    /// The hardened base: store, service UID, and the audit shipper flags of
    /// ADR 0011, so the start reaches the custody checks.
    fn base(&self) -> Command {
        // software-seal-scan: expects a refusal. Each hardened start adds its
        // own `--seal-service` (`seal`), and one without it is refused; only
        // the defeat run serves without it.
        let f = self.t.path().join("shipper.json");
        std::fs::write(
            &f,
            format!(
                r#"{{"uid":{},"sink_socket":"{}"}}"#,
                me(),
                self.path("sink.sock")
            ),
        )
        .unwrap();
        // The stand-in for the shipper program: it does nothing.
        let prog = self.t.path().join("shipper.sh");
        std::fs::write(&prog, "#!/bin/sh\nexec sleep 3600\n").unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        c.arg("--socket")
            .arg(&self.sock)
            .args([
                "--allow-uid",
                &me(),
                "--admin",
                &me(),
                "--profile",
                "hardened",
            ])
            .args(["--service-uid", "65534", "--store"])
            .arg(&self.store)
            .arg("--create-store")
            .arg("--audit-shipper")
            .arg(&f)
            .arg("--audit-shipper-bin")
            .arg(&prog)
            .args([
                "--receipt-issuer-key",
                &format!("{}:{}", "11".repeat(16), "22".repeat(32)),
            ])
            .env_remove("CCSD_TEST_DEFEAT_HARDENED_CUSTODY")
            .env_remove("CCSD_TEST_SKIP_INSTALL_CHECK")
            .stdin(Stdio::null());
        c
    }

    fn seal(&self) -> Vec<String> {
        vec![
            "--seal-service".into(),
            self.path("seal.sock"),
            "--seal-service-key".into(),
            "33".repeat(32),
        ]
    }

    fn checkpoint(&self, hardened: bool) -> Vec<String> {
        let mut v = vec![
            "--checkpoint-socket".into(),
            self.path("checkpoint.sock"),
            "--checkpoint-key".into(),
            "44".repeat(32),
            "--checkpoint-publisher-seed-file".into(),
            self.path("publisher.seed"),
        ];
        if hardened {
            v.push("--checkpoint-hardened".into());
        }
        v
    }

    /// Runs a start that should refuse. A start that serves instead (the
    /// regression this file guards) is killed after 20 s, so the test fails
    /// on its exit status rather than hanging.
    fn run(&self, extra: &[String], env: &[(&str, &str)]) -> Output {
        let mut child = self
            .base()
            .args(extra)
            .envs(env.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while child.try_wait().unwrap().is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        child.wait_with_output().unwrap()
    }
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn refused_naming(e: &Env, o: &Output, flag: &str) {
    let s = err(o);
    assert_eq!(o.status.code(), Some(2), "{s}");
    assert!(s.contains("hardened startup aborted"), "{s}");
    assert!(s.contains(flag), "{flag} not named: {s}");
    assert!(!e.sock.exists(), "the socket was bound: {s}");
    assert!(
        !e.store.join("kek").exists(),
        "a software KEK directory was made: {s}"
    );
}

#[test]
fn hardened_without_a_seal_service_exits_2_naming_seal_service() {
    let e = env();
    let o = e.run(&e.checkpoint(true), &[]);
    refused_naming(&e, &o, "needs --seal-service");
    assert!(err(&o).contains("seal-service:"), "{}", err(&o));
}

#[test]
fn hardened_without_a_checkpoint_socket_exits_2_naming_checkpoint_socket() {
    let e = env();
    let o = e.run(&e.seal(), &[]);
    refused_naming(&e, &o, "needs --checkpoint-socket");
}

#[test]
fn hardened_with_a_checkpoint_store_not_in_its_hardened_profile_exits_2() {
    let e = env();
    let mut a = e.seal();
    a.extend(e.checkpoint(false));
    let o = e.run(&a, &[]);
    refused_naming(&e, &o, "--checkpoint-hardened");
}

#[test]
fn hardened_refuses_a_software_kek_directory() {
    let e = env();
    let mut a = e.seal();
    a.extend(e.checkpoint(true));
    a.extend(["--kek-dir".into(), e.path("kek")]);
    let o = e.run(&a, &[]);
    // `--kek-dir` is retired with the software seal (feature
    // `ccsd-software-seal-retired`): no build knows the flag.
    let s = err(&o);
    assert_eq!(o.status.code(), Some(2), "{s}");
    assert!(s.contains("unknown argument \"--kek-dir\""), "{s}");
    assert!(!e.sock.exists(), "the socket was bound: {s}");
    assert!(!Path::new(&e.path("kek")).exists());
}

/// With every custody flag given, the start gets past the custody checks and
/// stops at the install check of this host instead.
#[test]
fn hardened_with_seal_and_checkpoint_reaches_the_install_check() {
    let e = env();
    let mut a = e.seal();
    a.extend(e.checkpoint(true));
    let o = e.run(&a, &[]);
    let s = err(&o);
    assert_eq!(o.status.code(), Some(2), "{s}");
    assert!(s.contains("control(s) not met"), "{s}");
    assert!(!s.contains("needs --seal-service"), "{s}");
    assert!(!s.contains("needs --checkpoint-socket"), "{s}");
}

fn wait_for(p: &Path, child: &mut Child) -> bool {
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        if p.exists() {
            return true;
        }
        if let Ok(Some(_)) = child.try_wait() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Defeat run. With every install control skipped (the test-only switch), the
/// start with no seal service and no checkpoint store is still refused by the
/// custody check. With the custody requirement dropped too
/// (`CCSD_TEST_DEFEAT_HARDENED_CUSTODY`, feature
/// `test-defeat-hardened-custody`), the same hardened start serves with the
/// software KEK in the store's `kek` directory: the finding this feature
/// closes. The tests above fail under that switch.
#[test]
fn defeat_run_dropping_the_requirement_serves_hardened_with_the_software_kek() {
    let e = env();
    let skip = ("CCSD_TEST_SKIP_INSTALL_CHECK", "all");
    let o = e.run(&[], &[skip]);
    refused_naming(&e, &o, "needs --seal-service");

    let mut child = e
        .base()
        .envs([skip, ("CCSD_TEST_DEFEAT_HARDENED_CUSTODY", "1")])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let served = wait_for(&e.sock, &mut child);
    // The vault is made on the administrator's first VaultInit. With no seal
    // service it takes the software KEK from the store's `kek` directory.
    let init = served.then(|| call(&e.sock, Message::VaultInit));
    let kek = e.store.join("kek").join("software.kek");
    let kek_made = kek.exists();
    let _ = child.kill();
    let out = child.wait_with_output().unwrap();
    let s = String::from_utf8_lossy(&out.stderr);
    assert!(served, "the defeated hardened start did not serve: {s}");
    assert_eq!(init, Some(Message::ControlOk), "{s}");
    assert!(kek_made, "no software KEK under the defeated start: {s}");
}

fn call(socket: &Path, message: Message) -> Message {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    write_frame(
        &mut s,
        &Frame {
            request_id: [7; 16],
            message,
        },
    )
    .unwrap();
    read_frame(&mut s).unwrap().message
}
