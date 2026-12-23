//! A local two-process deployment: the sink process and the verifier process
//! have disjoint 0700 directories and separate keys. One UID runs both.

mod common;
use common::*;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

use ccsd_audit::sink::{hex, AuditSink, RemoteSink, SinkError};
use ccsd_core::platform::Profile;
use ccsd_core::receipt::{PinnedKey, ReceiptConfig, ReceiptIssuer, ReceiptTracker, SignedReceipt};

fn private(p: &std::path::Path) {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn two_processes_retain_confirm_and_core_accepts_the_receipt() {
    let root = scratch("two");
    let sink_dir = root.join("sink");
    let ver_dir = root.join("verifier");
    private(&sink_dir);
    private(&ver_dir);
    let sock = root.join("s.sock");
    let seed_file = ver_dir.join("seed");
    std::fs::write(&seed_file, hex(&SEED)).unwrap();
    std::fs::set_permissions(&seed_file, std::fs::Permissions::from_mode(0o600)).unwrap();

    let mut sink_proc = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-audit-sink")
            .unwrap()
            .leak(),
    )
    .args([
        "--dir",
        sink_dir.to_str().unwrap(),
        "--socket",
        sock.to_str().unwrap(),
    ])
    .stdout(Stdio::piped())
    .spawn()
    .unwrap();
    let mut line = String::new();
    BufReader::new(sink_proc.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");

    let c = Chain::new(2, 3);
    let remote = RemoteSink::new(&sock);
    for s in 1..=2 {
        remote.append(c.stream, s, &c.object(s)).unwrap();
    }
    // The sink process refuses change from outside, over its socket.
    assert_eq!(remote.delete(c.stream, 1), Err(SinkError::Immutable));
    assert_eq!(
        remote.overwrite(c.stream, 1, b"x"),
        Err(SinkError::Immutable)
    );
    assert_eq!(remote.sequences(c.stream).unwrap(), vec![1, 2]);

    let run = |seq: u64| {
        Command::new(
            &*std::env::var("CARGO_BIN_EXE_ccsd-audit-verifier")
                .unwrap()
                .leak(),
        )
        .args([
            "--sink",
            sock.to_str().unwrap(),
            "--seed-file",
            seed_file.to_str().unwrap(),
            "--key-id",
            &hex(&KEY_ID),
            "--audit-key",
            &hex(&c.signer.public_key()),
            "--stream",
            &format!(
                "{}:{}:{}",
                hex(&STORE),
                c.stream.incarnation,
                c.stream.epoch
            ),
            "--sequence",
            &seq.to_string(),
            "--hash",
            &hex(&c.hash(seq)),
            "--now",
            "5000",
        ])
        .output()
        .unwrap()
    };

    let ok = run(2);
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stdout)
    );
    let text = String::from_utf8(ok.stdout).unwrap();
    let (b, s) = text.trim().split_once(' ').unwrap();
    let signed = SignedReceipt {
        bytes: ccsd_audit::sink::unhex(b).unwrap(),
        signature: ccsd_audit::sink::unhex(s).unwrap().try_into().unwrap(),
    };
    let issuer = ReceiptIssuer::from_seed(&SEED, KEY_ID).unwrap();
    let cfg = ReceiptConfig::new(
        STORE,
        2,
        1,
        vec![PinnedKey {
            key_id: KEY_ID,
            public_key: issuer.public_key(),
        }],
        Profile::Hardened,
    );
    let mut t = ReceiptTracker::new(cfg, 5000).unwrap();
    t.note_head(3, 5000);
    assert_eq!(t.accept(&signed, &c, 5000), Ok(2));

    // Record 3 was never shipped: the verifier process signs nothing.
    let none = run(3);
    assert!(!none.status.success());
    assert!(String::from_utf8_lossy(&none.stdout).contains("NotRetained"));

    sink_proc.kill().unwrap();
    sink_proc.wait().unwrap();
}
