//! The SCRAM verifier release over the real Unix socket (ADR 0013, "The
//! server's own bootstrap"; wire types 68 and 69).
//!
//! The daemon runs in process with a runtime attached and a log sink that
//! captures every line. The peer is this test process, identified by the
//! kernel's peer credentials, never by a field. The admin password is a
//! synthetic marker imported as a Postgres broker's vault entry. The test
//! asserts that only a verifier reaches the authorized peer, and that the
//! password and the verifier are in no log line, no refusal reason and no
//! file in the store directory.

use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ccsd_core::daemon::{Config as DaemonConfig, Daemon, LogSink};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config as RuntimeConfig, Runtime};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

const STORE: [u8; 16] = [9; 16];
const PROVIDER: &str = "melt-pg";
const PW: &[u8] = b"SYNTHETIC-ADMIN-PASSWORD-socket-3be0a9";
const ADMIN_PATH: &str = "/melt/db/postgres";
/// Held for another UID.
const NOT_MINE: &str = "/melt/db/not-mine";
/// Held for this UID, and no rule names it.
const NO_RULE: &str = "/melt/db/no-rule";

fn own_uid() -> u32 {
    let dir = tempfile::tempdir().unwrap();
    std::fs::metadata(dir.path()).unwrap().uid()
}

fn verifier_rule(uid: u32) -> Rule {
    Rule {
        id: "boot".into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([Action::Release]),
            uids: BTreeSet::from([uid]),
            paths: BTreeSet::from([ADMIN_PATH.to_string(), NOT_MINE.to_string()]),
            tiers: BTreeSet::from([1]),
        },
        constraints: Constraints {
            delivery_modes: Some(BTreeSet::from([DeliveryMode::ScramVerifier])),
            ..Default::default()
        },
    }
}

fn call(socket: &std::path::Path, seed: u8, message: Message) -> Message {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let frame = Frame {
        request_id: [seed; 16],
        message,
    };
    write_frame(&mut stream, &frame).unwrap();
    let reply = read_frame(&mut stream).unwrap();
    assert_eq!(reply.request_id, [seed; 16]);
    reply.message
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            out.extend(files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_verifier_reaches_the_authorized_peer_and_refusals_name_why() {
    let me = own_uid();
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("store");
    std::fs::create_dir(&store_dir).unwrap();
    let mut cfg = RuntimeConfig::new(&store_dir, STORE);
    cfg.admins = BTreeSet::from([me]);
    cfg.pg_providers = BTreeSet::from([PROVIDER.to_string()]);
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    let policy = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![verifier_rule(me)],
        sources: Default::default(),
    };
    rt.apply_policy(me, &policy.encode()).unwrap();
    rt.init_vault(me).unwrap();

    let socket = dir.path().join("ccsd.sock");
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink: LogSink = {
        let lines = Arc::clone(&lines);
        Arc::new(move |args| lines.lock().unwrap().push(args.to_string()))
    };
    let daemon = Daemon::bind(DaemonConfig {
        socket_path: socket.clone(),
        allowed_uids: BTreeSet::from([me]),
        // SCOUT(ccsd-key-store-quota-delete-and-durability) EDIT: add `key_store_dir: None` if DaemonConfig gains the field.
        frame_deadline: Duration::from_secs(5),
    })
    .unwrap()
    .with_runtime(Arc::clone(&rt))
    .with_log_sink(sink);
    tokio::spawn(daemon.run());

    let replies = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        for (seed, owner, path) in [
            (1u8, me, ADMIN_PATH),
            (2, me + 1, NOT_MINE),
            (3, me, NO_RULE),
        ] {
            out.push(call(
                &socket,
                seed,
                Message::VaultImport {
                    owner_uid: owner,
                    path: path.into(),
                    tier: 1,
                    provider: PROVIDER.into(),
                    material: PW.to_vec(),
                },
            ));
        }
        for (seed, path) in [(4u8, ADMIN_PATH), (5, NOT_MINE), (6, NO_RULE)] {
            out.push(call(
                &socket,
                seed,
                Message::ScramVerifierRelease { path: path.into() },
            ));
        }
        out
    })
    .await
    .unwrap();

    for r in &replies[..3] {
        assert_eq!(r, &Message::VaultVersion { version: 1 });
    }
    let verifier = match &replies[3] {
        Message::ScramVerifierReleased {
            path,
            version,
            verifier,
        } => {
            assert_eq!((path.as_str(), *version), (ADMIN_PATH, 1));
            let v = String::from_utf8(verifier.expose().to_vec()).unwrap();
            assert!(v.starts_with("SCRAM-SHA-256$4096:"), "{v}");
            assert!(!contains(v.as_bytes(), PW));
            v
        }
        other => panic!("expected the verifier, got {other:?}"),
    };
    match &replies[4] {
        Message::RuntimeRefused { reason, .. } => assert_eq!(reason, "unknown secret"),
        other => panic!("expected an unknown-secret refusal, got {other:?}"),
    }
    match &replies[5] {
        Message::RuntimeRefused { reason, .. } => {
            assert!(reason.starts_with("unauthorized peer"), "{reason}")
        }
        other => panic!("expected an unauthorized-peer refusal, got {other:?}"),
    }
    // Refusals are logged, and no log line holds the password or the verifier.
    let stored_key = verifier.split('$').nth(2).unwrap().to_string();
    let lines = lines.lock().unwrap().clone();
    assert!(
        lines.iter().any(|l| l.contains("unauthorized peer")),
        "{lines:?}"
    );
    for l in &lines {
        assert!(!contains(l.as_bytes(), &PW[..16]), "{l}");
        assert!(!l.contains(&stored_key), "{l}");
    }
    rt.verify_audit().unwrap();
    for f in files(&store_dir) {
        let bytes = std::fs::read(&f).unwrap();
        assert!(!contains(&bytes, &PW[..16]), "{f:?}");
        assert!(!contains(&bytes, stored_key.as_bytes()), "{f:?}");
    }
}
