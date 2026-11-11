//! Static secret store and release over the real Unix socket (ADR 0012).
//!
//! The daemon runs in process with a runtime attached and a log sink that
//! captures every line. The peer is this test process, identified by the
//! kernel's peer credentials. The password is a synthetic marker, and the test
//! asserts it reaches the authorized peer's reply and nothing else: no log
//! line, no refusal reason, no file in the store directory.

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
use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};

const STORE: [u8; 16] = [9; 16];
const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-socket-0c7d1a";
const ROLE: &str = "/db/app/role";
const NOT_MINE: &str = "/db/app/not-mine";

fn own_uid() -> u32 {
    let dir = tempfile::tempdir().unwrap();
    std::fs::metadata(dir.path()).unwrap().uid()
}

fn release_rule(uid: u32, path: &str) -> Rule {
    Rule {
        id: "app-role".into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([Action::Release]),
            uids: BTreeSet::from([uid]),
            paths: BTreeSet::from([path.to_string()]),
            tiers: BTreeSet::from([0]),
        },
        constraints: Constraints {
            delivery_modes: Some(BTreeSet::from([DeliveryMode::SocketRelease])),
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
async fn store_and_release_over_the_socket_and_refusals_name_why() {
    let me = own_uid();
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("store");
    std::fs::create_dir(&store_dir).unwrap();
    let mut cfg = RuntimeConfig::new(&store_dir, STORE);
    cfg.admins = BTreeSet::from([me]);
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    // Policy lets this peer have ROLE only. NOT_MINE is stored for this peer
    // too, but no rule selects it.
    let policy = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![release_rule(me, ROLE)],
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
        for (seed, path) in [(1u8, ROLE), (2, NOT_MINE)] {
            out.push(call(
                &socket,
                seed,
                Message::SecretStore {
                    owner_uid: me,
                    path: path.into(),
                    secret: SecretBytes::new(PW.to_vec()),
                },
            ));
        }
        for (seed, path) in [(3u8, ROLE), (4, NOT_MINE), (5, "/db/app/missing")] {
            out.push(call(
                &socket,
                seed,
                Message::SecretRelease { path: path.into() },
            ));
        }
        out
    })
    .await
    .unwrap();

    assert_eq!(replies[0], Message::VaultVersion { version: 1 });
    assert_eq!(replies[1], Message::VaultVersion { version: 1 });
    match &replies[2] {
        Message::SecretReleased {
            path,
            version,
            secret,
        } => {
            assert_eq!((path.as_str(), *version), (ROLE, 1));
            assert_eq!(secret.expose(), PW);
        }
        other => panic!("expected the release, got {other:?}"),
    }
    match &replies[3] {
        Message::RuntimeRefused { reason, .. } => {
            assert!(reason.starts_with("unauthorized peer"), "{reason}")
        }
        other => panic!("expected an unauthorized-peer refusal, got {other:?}"),
    }
    match &replies[4] {
        Message::RuntimeRefused { reason, .. } => assert_eq!(reason, "unknown secret"),
        other => panic!("expected an unknown-secret refusal, got {other:?}"),
    }
    // Refusals are logged, and no log line holds the value.
    let lines = lines.lock().unwrap().clone();
    assert!(
        lines.iter().any(|l| l.contains("unauthorized peer")),
        "{lines:?}"
    );
    for l in &lines {
        assert!(!contains(l.as_bytes(), &PW[..16]), "{l}");
    }
    for (k, v) in std::env::vars_os() {
        assert!(!contains(v.as_encoded_bytes(), &PW[..16]), "{k:?}");
    }
    rt.verify_audit().unwrap();
    for f in files(&store_dir) {
        let bytes = std::fs::read(&f).unwrap();
        assert!(!contains(&bytes, &PW[..16]), "{f:?}");
    }
}
