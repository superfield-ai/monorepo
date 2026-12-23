//! A stop during startup against the real `ccsd` (ADR 0010, feature
//! `ccsd-signal-handlers-before-socket`). Evidence tier: advisory, local, ONE
//! UID.
//!
//! REAL: the `ccsd` binary, SIGTERM and SIGINT, its exit status and the store
//! on disk. The test-only feature `test-startup-pause` holds `ccsd` in the
//! phase `CCSD_TEST_STARTUP_PAUSE` names until the signal arrives.
//!
//! - `a_stop_in_each_startup_phase_leaves_a_store_that_needs_no_reconcile`
//! - `a_stop_while_a_new_store_starts_leaves_a_store_that_needs_no_reconcile`
//! - `defeat_run_a_handler_installed_after_the_bind_lets_a_startup_stop_kill_ccsd`

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Every startup phase, in order. The store is open from the third on.
const PHASES: [&str; 6] = [
    "checking-flags",
    "opening-store",
    "binding-socket",
    "loading-signing-keys",
    "starting-services",
    "listening",
];

struct Site {
    dir: tempfile::TempDir,
    starts: std::cell::Cell<u32>,
}

impl Site {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let site = Site {
            dir,
            starts: std::cell::Cell::new(0),
        };
        std::fs::create_dir(site.path("store")).unwrap();
        std::fs::set_permissions(site.path("store"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        site
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// `ccsd` with its own log file. `store_id` None creates the store.
    fn spawn(&self, store_id: Option<&str>, env: &[(&str, &str)]) -> Daemon {
        let n = self.starts.get();
        self.starts.set(n + 1);
        let log = self.path(&format!("ccsd-{n}.log"));
        let out = std::fs::File::create(&log).unwrap();
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() }.to_string();
        let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        c.arg("--socket")
            .arg(self.path("s"))
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .args(["--test-software-seal", "--store"])
            .arg(self.path("store"));
        match store_id {
            Some(id) => c.args(["--store-id", id]),
            None => c.arg("--create-store"),
        };
        let child = c
            .env_clear()
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .unwrap();
        Daemon { child, log }
    }

    /// A new store, closed cleanly, and its ID.
    fn create(&self) -> String {
        let mut d = self.spawn(None, &[]);
        d.wait_for("listening on");
        let id = d.store_id();
        assert_eq!(d.stop(libc::SIGTERM).code(), Some(0), "{}", d.log());
        id
    }

    /// The next start needs no reconcile: it opens the store without asking for
    /// one, and its own clean stop is accepted, which a store that waits for a
    /// reconcile refuses.
    fn next_start_needs_no_reconcile(&self, id: &str) {
        let mut d = self.spawn(Some(id), &[]);
        d.wait_for("listening on");
        let status = d.stop(libc::SIGTERM);
        let log = d.log();
        assert!(!log.contains("ReconcileRequired"), "{log}");
        assert!(!log.contains("reconcil"), "{log}");
        assert_eq!(status.code(), Some(0), "{log}");
        assert!(log.contains("store closed cleanly"), "{log}");
    }
}

struct Daemon {
    child: Child,
    log: PathBuf,
}

impl Daemon {
    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_for(&mut self, text: &str) {
        let started = Instant::now();
        while !self.log().contains(text) {
            if let Some(s) = self.child.try_wait().unwrap() {
                panic!("ccsd exited before {text:?}: {s}\n{}", self.log());
            }
            assert!(
                started.elapsed() < support::LISTEN_WAIT,
                "no {text:?}\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn store_id(&self) -> String {
        self.log().split("with store id ").nth(1).unwrap()[..32].to_owned()
    }

    /// `signal` to the exact child, and its exit status.
    fn stop(&mut self, signal: i32) -> ExitStatus {
        // SAFETY: a signal to the pid of our own child, not yet reaped.
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
        let deadline = Instant::now() + support::LISTEN_WAIT;
        loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                return s;
            }
            assert!(
                Instant::now() < deadline,
                "ccsd did not exit\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn a_stop_in_each_startup_phase_leaves_a_store_that_needs_no_reconcile() {
    let site = Site::new();
    let id = site.create();
    let journal = site.path("store").join("journal.log");
    for (signal, name) in [(libc::SIGTERM, "SIGTERM"), (libc::SIGINT, "SIGINT")] {
        for (i, phase) in PHASES.iter().enumerate() {
            let before = std::fs::read(&journal).unwrap();
            let mut d = site.spawn(Some(&id), &[("CCSD_TEST_STARTUP_PAUSE", phase)]);
            d.wait_for(&format!("test pause in startup phase {phase}"));
            let status = d.stop(signal);
            let log = d.log();
            assert_eq!(status.code(), Some(0), "{phase}: {status}\n{log}");
            assert!(
                log.contains(&format!("ccsd: {name} during startup phase {phase}")),
                "{phase}: {log}"
            );
            if i < 2 {
                assert!(
                    log.contains("stopped before the store was opened"),
                    "{phase}: {log}"
                );
                assert_eq!(std::fs::read(&journal).unwrap(), before, "{phase}");
            } else {
                assert!(log.contains("store closed cleanly"), "{phase}: {log}");
            }
            assert_eq!(log.contains("listening on"), *phase == "listening", "{log}");
            assert!(!site.path("s").exists(), "{phase}: the socket is left");
            site.next_start_needs_no_reconcile(&id);
        }
    }
}

#[test]
fn a_stop_while_a_new_store_starts_leaves_a_store_that_needs_no_reconcile() {
    // Every phase after the store exists.
    for phase in &PHASES[2..] {
        let site = Site::new();
        let mut d = site.spawn(None, &[("CCSD_TEST_STARTUP_PAUSE", phase)]);
        d.wait_for(&format!("test pause in startup phase {phase}"));
        let status = d.stop(libc::SIGTERM);
        assert_eq!(status.code(), Some(0), "{phase}: {status}\n{}", d.log());
        site.next_start_needs_no_reconcile(&d.store_id());
    }
}

#[test]
fn defeat_run_a_handler_installed_after_the_bind_lets_a_startup_stop_kill_ccsd() {
    let site = Site::new();
    let id = site.create();
    let phase = "binding-socket";
    let mut d = site.spawn(
        Some(&id),
        &[
            ("CCSD_TEST_STARTUP_PAUSE", phase),
            ("CCSD_TEST_LATE_STOP_HANDLER", "1"),
        ],
    );
    d.wait_for(&format!("test pause in startup phase {phase}"));
    let status = d.stop(libc::SIGTERM);
    assert_eq!(
        status.signal(),
        Some(libc::SIGTERM),
        "{status}\n{}",
        d.log()
    );
    let mut next = site.spawn(Some(&id), &[]);
    next.wait_for("listening on");
    assert!(next.log().contains("ReconcileRequired"), "{}", next.log());
}
