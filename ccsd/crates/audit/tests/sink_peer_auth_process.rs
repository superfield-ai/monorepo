//! The verifier authenticates the sink, and the sink and verifier sockets open
//! to a group (review finding R4 of the 11 December 2026 AI agent security
//! review, feature `ccsd-review-audit-socket-group-and-sink-peer-auth`; ADR 0038
//! for the group).
//!
//! Tier: advisory, local, ONE UID. A foreign sink is a configured sink UID that
//! is not ours, as `checkpoint_auth.rs` does for core: the process at the sink
//! path then runs under a UID that is not the configured one.
//!
//! * `a_fake_sink_under_a_uid_that_is_not_the_sinks_is_refused`: the real
//!   `ccsd-audit-verifier` signs no receipt for a record a fake sink serves.
//! * `defeat_without_the_peer_check_the_fake_sinks_record_is_receipted`: with
//!   `--test-skip-sink-peer-check` the same run prints a receipt, so the test
//!   above fails without the check.
//! * `the_refusal_comes_before_a_byte_is_sent`: the process at the sink path
//!   reads nothing from a refused client, and the request from an accepted one.
//! * `the_verifier_server_answers_only_allowed_uids`: `--allow-uid` decides
//!   who gets a receipt, and the default is the verifier's own UID.
//! * `the_sink_and_verifier_bind_0660_to_the_socket_gid` and
//!   `a_socket_gid_they_cannot_set_leaves_no_socket`.
//!
//! Not proven: two real accounts. The CI image runs one user.

mod common;
use common::*;

use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

use ccsd_audit::sink::{hex, AuditSink, LocalSink, RemoteSink, SinkServer};
use ccsd_audit::verifier_server::RemoteVerifier;

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn egid() -> u32 {
    // SAFETY: getegid has no preconditions.
    unsafe { libc::getegid() }
}

/// The supplementary groups of this process.
fn groups() -> Vec<u32> {
    // SAFETY: a zero-length call returns the count, and the second call writes
    // at most `n` entries into a buffer of `n`.
    unsafe {
        let n = libc::getgroups(0, std::ptr::null_mut());
        let mut v = vec![0 as libc::gid_t; n.max(0) as usize];
        let got = libc::getgroups(n, v.as_mut_ptr());
        v.truncate(got.max(0) as usize);
        v
    }
}

fn private(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
}

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn ready(mut c: Command) -> Proc {
    let mut child = c.stdout(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    Proc(child)
}

/// A process at the sink path that serves a record the real sink never kept:
/// an in-process sink of its own, bound before anyone else.
fn fake_sink(root: &Path, chain: &Chain) -> PathBuf {
    let dir = root.join("fake");
    private(&dir);
    let local = LocalSink::open(&dir).unwrap();
    for s in 1..=chain.records.len() as u64 {
        local.append(chain.stream, s, &chain.object(s)).unwrap();
    }
    let sock = root.join("sink.sock");
    let listener = ccsd_peercred::bind_private(&sock).unwrap();
    std::thread::spawn(move || {
        let _ = SinkServer::new(local).serve(&listener);
    });
    sock
}

/// The one-shot verifier: a receipt for `seq` of `chain`, read from `sink`.
fn verify(root: &Path, sink: &Path, chain: &Chain, seq: u64, extra: &[&str]) -> Output {
    let vdir = root.join("v");
    private(&vdir);
    let seed = vdir.join("seed");
    std::fs::write(&seed, hex(&SEED)).unwrap();
    std::fs::set_permissions(&seed, std::fs::Permissions::from_mode(0o600)).unwrap();
    Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-audit-verifier")
            .unwrap()
            .leak(),
    )
    .args([
        "--sink",
        sink.to_str().unwrap(),
        "--seed-file",
        seed.to_str().unwrap(),
        "--key-id",
        &hex(&KEY_ID),
        "--audit-key",
        &hex(&chain.signer.public_key()),
        "--stream",
        &format!(
            "{}:{}:{}",
            hex(&STORE),
            chain.stream.incarnation,
            chain.stream.epoch
        ),
        "--sequence",
        &seq.to_string(),
        "--hash",
        &hex(&chain.hash(seq)),
        "--now",
        "5000",
    ])
    .args(extra)
    .output()
    .unwrap()
}

#[test]
fn a_fake_sink_under_a_uid_that_is_not_the_sinks_is_refused() {
    let root = scratch("peer-fake");
    let chain = Chain::new(2, 2);
    let sock = fake_sink(&root, &chain);
    let other = (me() + 1).to_string();
    let out = verify(&root, &sock, &chain, 2, &["--sink-uid", &other]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success(), "a receipt was signed: {text}");
    assert!(
        text.contains(&format!("runs as uid {}, not the sink's {other}", me())),
        "{text}"
    );
    // The configured UID is ours: the same process is the sink and is believed.
    let ok = verify(&root, &sock, &chain, 2, &["--sink-uid", &me().to_string()]);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stdout)
    );
}

#[test]
fn defeat_without_the_peer_check_the_fake_sinks_record_is_receipted() {
    let root = scratch("peer-defeat");
    let chain = Chain::new(2, 2);
    let sock = fake_sink(&root, &chain);
    let other = (me() + 1).to_string();
    let out = verify(
        &root,
        &sock,
        &chain,
        2,
        &["--sink-uid", &other, "--test-skip-sink-peer-check", "1"],
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    let (bytes, sig) = text.trim().split_once(' ').unwrap();
    assert!(!bytes.is_empty() && sig.len() == 128, "{text}");
}

/// What a client sent to the process at the sink path in one read.
fn bytes_seen(name: &str, client: impl FnOnce(&Path)) -> usize {
    let root = scratch(name);
    let sock = root.join("sink.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    std::thread::scope(|s| {
        let server = s.spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut buf = [0u8; 256];
            c.read(&mut buf).unwrap_or(0)
        });
        client(&sock);
        server.join().unwrap()
    })
}

#[test]
fn the_refusal_comes_before_a_byte_is_sent() {
    let s = stream(1);
    let refused = bytes_seen("peer-bytes-no", |sock| {
        let r = RemoteSink::new(sock).with_sink_uid(me() + 1).read(s, 1);
        let e = format!("{:?}", r.unwrap_err());
        assert!(e.contains("not the sink's"), "{e}");
    });
    assert_eq!(refused, 0, "a refused client sent bytes");
    // An accepted client sends its request (and then fails on the empty reply).
    let accepted = bytes_seen("peer-bytes-yes", |sock| {
        assert!(RemoteSink::new(sock).read(s, 1).is_err());
    });
    assert!(accepted > 0, "the accepted client sent nothing");
}

/// The real sink with `chain` shipped, and a verifier serving receipts.
fn serve_verifier(root: &Path, chain: &Chain, extra: &[&str]) -> (Proc, Proc, PathBuf) {
    let sdir = root.join("s");
    private(&sdir);
    let sink_sock = root.join("sink.sock");
    let mut c = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-audit-sink")
            .unwrap()
            .leak(),
    );
    c.args([
        "--dir",
        sdir.to_str().unwrap(),
        "--socket",
        sink_sock.to_str().unwrap(),
    ]);
    let sink = ready(c);
    let remote = RemoteSink::new(&sink_sock);
    for s in 1..=chain.records.len() as u64 {
        remote.append(chain.stream, s, &chain.object(s)).unwrap();
    }
    let vdir = root.join("v");
    private(&vdir);
    std::fs::write(vdir.join("seed"), hex(&SEED)).unwrap();
    std::fs::set_permissions(vdir.join("seed"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(vdir.join("key"), hex(&chain.signer.public_key())).unwrap();
    let vsock = root.join("v.sock");
    let mut c = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-audit-verifier")
            .unwrap()
            .leak(),
    );
    c.args([
        "--serve",
        vsock.to_str().unwrap(),
        "--sink",
        sink_sock.to_str().unwrap(),
        "--seed-file",
        vdir.join("seed").to_str().unwrap(),
        "--key-id",
        &hex(&KEY_ID),
        "--audit-key-file",
        vdir.join("key").to_str().unwrap(),
    ]);
    c.args(extra);
    let verifier = ready(c);
    (sink, verifier, vsock)
}

#[test]
fn the_verifier_server_answers_only_allowed_uids() {
    let chain = Chain::new(2, 2);
    let root = scratch("peer-allow-default");
    let (_s, _v, vsock) = serve_verifier(&root, &chain, &[]);
    let r = RemoteVerifier::new(&vsock).request(chain.stream, 2, chain.hash(2));
    assert!(r.is_ok(), "{r:?}");

    let root = scratch("peer-allow-foreign");
    let list = format!("{},{}", me() + 1, me() + 2);
    let (_s, _v, vsock) = serve_verifier(&root, &chain, &["--allow-uid", &list]);
    let r = RemoteVerifier::new(&vsock).request(chain.stream, 2, chain.hash(2));
    let e = r.unwrap_err();
    assert!(
        e.contains(&format!("peer uid {} is not allowed", me())),
        "{e}"
    );

    let root = scratch("peer-allow-listed");
    let list = format!("{},{}", me() + 1, me());
    let (_s, _v, vsock) = serve_verifier(&root, &chain, &["--allow-uid", &list]);
    let r = RemoteVerifier::new(&vsock).request(chain.stream, 2, chain.hash(2));
    assert!(r.is_ok(), "{r:?}");
}

fn mode_and_gid(p: &Path) -> (u32, u32) {
    let m = std::fs::symlink_metadata(p).unwrap();
    assert!(m.file_type().is_socket());
    (m.permissions().mode() & 0o7777, m.gid())
}

#[test]
fn the_sink_and_verifier_bind_0660_to_the_socket_gid() {
    // A group other than the effective one, so the chown changes something. An
    // account with no other group (the CI image's user) uses the effective one.
    let gid = groups()
        .into_iter()
        .find(|g| *g != egid())
        .unwrap_or_else(egid);
    eprintln!("socket gid {gid}, effective gid {}", egid());
    let chain = Chain::new(2, 2);
    let root = scratch("peer-gid");
    // The sink with --socket-gid, then a verifier with --socket-gid on top.
    let sdir = root.join("s");
    private(&sdir);
    let sink_sock = root.join("sink.sock");
    let mut c = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-audit-sink")
            .unwrap()
            .leak(),
    );
    c.args([
        "--dir",
        sdir.to_str().unwrap(),
        "--socket",
        sink_sock.to_str().unwrap(),
        "--socket-gid",
        &gid.to_string(),
    ]);
    let _sink = ready(c);
    assert_eq!(mode_and_gid(&sink_sock), (0o660, gid), "sink socket");
    // Without --socket-gid the sink stays 0600.
    let root0 = scratch("peer-gid-none");
    let (_s0, _v0, vsock0) = serve_verifier(&root0, &chain, &[]);
    assert_eq!(mode_and_gid(&root0.join("sink.sock")).0, 0o600);
    assert_eq!(mode_and_gid(&vsock0).0, 0o600);

    let root2 = scratch("peer-gid-v");
    let (_s, _v, vsock) = serve_verifier(&root2, &chain, &["--socket-gid", &gid.to_string()]);
    assert_eq!(mode_and_gid(&vsock), (0o660, gid), "verifier socket");
    let r = RemoteVerifier::new(&vsock).request(chain.stream, 2, chain.hash(2));
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn a_socket_gid_they_cannot_set_leaves_no_socket() {
    let mine = groups();
    // u32::MAX means "leave the group" to chown, so it is never picked.
    let foreign = (60_000..u32::MAX)
        .find(|g| *g != egid() && !mine.contains(g))
        .unwrap();
    let root = scratch("peer-gid-bad");
    let sdir = root.join("s");
    private(&sdir);
    let sock = root.join("sink.sock");
    let out = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-audit-sink")
            .unwrap()
            .leak(),
    )
    .args([
        "--dir",
        sdir.to_str().unwrap(),
        "--socket",
        sock.to_str().unwrap(),
        "--socket-gid",
        &foreign.to_string(),
    ])
    .output()
    .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains(&format!("--socket-gid {foreign}")), "{err}");
    assert!(
        std::fs::symlink_metadata(&sock).is_err(),
        "a socket was left"
    );

    let chain = Chain::new(2, 1);
    let root2 = scratch("peer-gid-bad-v");
    let (_s, _v, _) = serve_verifier(&root2, &chain, &[]);
    let vsock = root2.join("v2.sock");
    let out = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-audit-verifier")
            .unwrap()
            .leak(),
    )
    .args([
        "--serve",
        vsock.to_str().unwrap(),
        "--sink",
        root2.join("sink.sock").to_str().unwrap(),
        "--seed-file",
        root2.join("v/seed").to_str().unwrap(),
        "--key-id",
        &hex(&KEY_ID),
        "--audit-key-file",
        root2.join("v/key").to_str().unwrap(),
        "--socket-gid",
        &foreign.to_string(),
    ])
    .output()
    .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains(&format!("--socket-gid {foreign}")), "{err}");
    assert!(
        std::fs::symlink_metadata(&vsock).is_err(),
        "a socket was left"
    );
}
