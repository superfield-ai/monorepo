//! `ccsd-ctl seal-service --service-uid/--service-key` as a real process
//! (ADR 0038). Evidence tier: advisory, local one-UID.
//!
//! REAL: the `ccsd-ctl` binary and a unix socket it connects to. The fake
//! service binds the path first and records every byte it is sent. One host
//! UID by design: a wrong UID is a ctl that expects another UID, and a wrong
//! key is a fake that answers the hello with a signature from another key. A
//! fake that never answers is a silent peer: `Unavailable`, not a refusal by
//! name (ADR 0038 item 2, feature `ccsd-operator-seal-remote-over-ssh`). No
//! second account, no sudo.
//!
//! - `a_wrong_uid_is_refused_by_name_and_nothing_is_sent`
//! - `a_wrong_key_is_refused_by_name_and_no_request_is_sent`
//! - `a_silent_peer_is_unavailable_and_no_request_is_sent`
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

/// How long an impostor waits on `ccsd-ctl`. It reads until `ccsd-ctl` closes,
/// never to a short pause: a pause that short ends the read before a slow
/// `ccsd-ctl` writes under load, and it would hang up on a silent peer's
/// behalf before `ccsd-ctl`'s own 5 s wait (`seal_client::IO_TIMEOUT`) runs out.
/// `ccsd-ctl` closes the connection when it exits, so this bounds only a hang.
const PEER_READ_LIMIT: Duration = Duration::from_secs(30);

/// Binds `path`, accepts one connection and records what it reads.
fn impostor(path: &std::path::Path) -> (std::thread::JoinHandle<()>, Arc<Mutex<Vec<u8>>>) {
    let l = UnixListener::bind(path).unwrap();
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = got.clone();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(PEER_READ_LIMIT)).ok();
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

/// Binds `path`, accepts one connection, answers the hello with a well-formed
/// signature over the right message from a key other than the pinned one, and
/// records every byte it reads, the hello included.
fn wrong_key_impostor(
    path: &std::path::Path,
) -> (std::thread::JoinHandle<()>, Arc<Mutex<Vec<u8>>>) {
    use ccsd_core::codec;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};
    use std::io::Write;
    let l = UnixListener::bind(path).unwrap();
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = got.clone();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(PEER_READ_LIMIT)).ok();
        let mut len = [0u8; 4];
        s.read_exact(&mut len).unwrap();
        let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
        s.read_exact(&mut body).unwrap();
        g.lock().unwrap().extend_from_slice(&len);
        g.lock().unwrap().extend_from_slice(&body);
        let v = codec::decode_canonical(&body, 4096).unwrap();
        let ciborium::Value::Array(f) = v else {
            panic!("the hello is not an array")
        };
        let (Some(ciborium::Value::Bytes(instance)), Some(ciborium::Value::Bytes(nonce))) =
            (f.get(1), f.get(2))
        else {
            panic!("the hello has no instance and nonce")
        };
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let other = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        assert_ne!(other.public_key().as_ref(), [0x11u8; 32]);
        let mut m = b"ccsd-seal-hello-v1\0".to_vec();
        m.extend_from_slice(nonce);
        m.extend_from_slice(instance);
        let sig = other.sign(&m);
        let reply = codec::encode(&codec::array(vec![
            codec::uint(0),
            codec::bytes(sig.as_ref()),
        ]));
        s.write_all(&(reply.len() as u32).to_be_bytes()).unwrap();
        s.write_all(&reply).unwrap();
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

/// The hello frame `ccsd-ctl` sends a pinned-key peer: `[14, instance, nonce]`.
fn is_only_a_hello(got: &[u8]) -> bool {
    if got.len() < 4 {
        return false;
    }
    let n = u32::from_be_bytes(got[..4].try_into().unwrap()) as usize;
    if got.len() != 4 + n {
        return false;
    }
    match ccsd_core::codec::decode_canonical(&got[4..], 4096) {
        Ok(ciborium::Value::Array(f)) => f.len() == 3 && f[0] == ccsd_core::codec::uint(14),
        _ => false,
    }
}

fn ctl(socket: &std::path::Path, extra: &[&str], defeat: bool) -> Output {
    let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak());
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
    let (t, got) = wrong_key_impostor(&sock);
    let uid = me().to_string();
    let key = "11".repeat(32);
    let o = ctl(
        &sock,
        &["--service-uid", &uid, "--service-key", &key],
        false,
    );
    t.join().unwrap();
    assert!(!o.status.success());
    // The peer answered, with a signature from another key: refused by name.
    assert!(text(&o).contains("ServiceNotAuthenticated"), "{}", text(&o));
    // Only the hello (op, instance, nonce) was sent, never the status request.
    assert!(
        is_only_a_hello(&got.lock().unwrap()),
        "more than a hello was sent"
    );
}

#[test]
fn a_silent_peer_is_unavailable_and_no_request_is_sent() {
    let d = private_dir("silent");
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
    assert!(text(&o).contains("Unavailable"), "{}", text(&o));
    assert!(
        is_only_a_hello(&got.lock().unwrap()),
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
