//! `ccsd-ctl seal-service --service-uid/--service-key` as a real process
//! (ADR 0038). Evidence tier: advisory, local one-UID.
//!
//! REAL: the `ccsd-ctl` binary and a unix socket it connects to. The fake
//! service binds the path first and records every byte it is sent. One host
//! UID by design: a wrong UID is a ctl that expects another UID, and a wrong
//! key is a fake that cannot sign. No second account, no sudo.
//!
//! - `a_wrong_uid_is_refused_by_name_and_nothing_is_sent`
//! - `a_wrong_key_is_refused_by_name_and_no_request_is_sent`
//! - `the_hardened_path_needs_both_flags`
//! - `defeat_without_the_ctl_peer_check_the_impostor_reads_the_request`

use std::io::Read;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::Builder::new()
        .prefix(&format!("csp-{tag}-"))
        .tempdir_in(&base)
        .unwrap()
}

/// Binds `path`, accepts one connection and records what it reads.
fn impostor(path: &std::path::Path) -> (std::thread::JoinHandle<()>, Arc<Mutex<Vec<u8>>>) {
    let l = UnixListener::bind(path).unwrap();
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = got.clone();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_millis(1500))).ok();
        let mut buf = [0u8; 4096];
        while let Ok(n) = s.read(&mut buf) {
            if n == 0 {
                break;
            }
            g.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    (t, got)
}

fn ctl(socket: &std::path::Path, extra: &[&str], defeat: bool) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ccsd-ctl"));
    c.arg("seal-service").arg(socket).arg("status").args(extra);
    if defeat {
        c.env("CCSD_CTL_DEFEAT_SEAL_PEER_CHECK", "1");
    }
    c.output().unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn a_wrong_uid_is_refused_by_name_and_nothing_is_sent() {
    let d = private_dir("uid");
    let sock = d.path().join("s.sock");
    let (t, got) = impostor(&sock);
    let wrong = (me() + 1).to_string();
    let o = ctl(&sock, &["--service-uid", &wrong], false);
    t.join().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("ServiceNotAuthenticated"), "{}", text(&o));
    assert!(got.lock().unwrap().is_empty(), "the impostor read bytes");
}

#[test]
fn a_wrong_key_is_refused_by_name_and_no_request_is_sent() {
    let d = private_dir("key");
    let sock = d.path().join("s.sock");
    let (t, got) = impostor(&sock);
    let uid = me().to_string();
    let key = "11".repeat(32);
    let o = ctl(
        &sock,
        &["--service-uid", &uid, "--service-key", &key],
        false,
    );
    t.join().unwrap();
    assert!(!o.status.success());
    assert!(text(&o).contains("ServiceNotAuthenticated"), "{}", text(&o));
    // Only the hello nonce challenge (op, instance, nonce) was sent: the
    // status request carries no 32-byte nonce, and the impostor never signs.
    assert!(
        got.lock().unwrap().len() < 100,
        "more than a hello was sent"
    );
}

#[test]
fn the_hardened_path_needs_both_flags() {
    let d = private_dir("hard");
    let sock = d.path().join("none.sock");
    let uid = me().to_string();
    for extra in [
        vec!["--hardened"],
        vec!["--hardened", "--service-uid", &uid],
    ] {
        let o = ctl(&sock, &extra, false);
        assert!(!o.status.success());
        assert!(text(&o).contains("needs --service-uid and --service-key"));
    }
    let o = ctl(&sock, &["--service-key", &"11".repeat(32)], false);
    assert!(text(&o).contains("--service-key needs --service-uid"));
}

#[test]
fn defeat_without_the_ctl_peer_check_the_impostor_reads_the_request() {
    let d = private_dir("defeat");
    let sock = d.path().join("s.sock");
    let (t, got) = impostor(&sock);
    let wrong = (me() + 1).to_string();
    let _ = ctl(&sock, &["--service-uid", &wrong], true);
    t.join().unwrap();
    assert!(
        !got.lock().unwrap().is_empty(),
        "with the check skipped the impostor reads the request"
    );
}
