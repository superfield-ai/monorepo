//! The SCRAM verifier at activation over the real Unix socket (ADR 0013
//! step 10, wire type 75; feature
//! `ccsd-watcher-bind-releases-scram-verifier-at-activation`).
//!
//! REAL: the daemon on its real Unix socket with a real store and a runtime,
//! the peer identified by the kernel's peer credentials, session prepare over
//! the wire (type 39) as melt-cred sends it, and core's watcher bind and
//! verifier release.
//!
//! DOUBLE: the enrolled fastenv. The daemon's verifier watcher is a closure
//! over a core `Watcher` with a fixture lifecycle source, and it records the
//! type 71 `ActivationReceiptEnv` frame it would present instead of sending
//! it. The real fastenv half is `tests/env_release_wire.rs`.
//!
//! Proves: the caller gets `ControlOk` and only the double receives the type
//! 71 frame holding the verifier; a refusal presents nothing; without a
//! watcher the daemon answers `Unavailable`; no log line, reply or store file
//! holds the password or the verifier.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ccsd_core::binding::{
    BindingIntent, Enrollment, IncarnationState, LifecycleSource, PreparedRecord, ReceiptSigner,
    Snapshot, SourceError, Watcher,
};
use ccsd_core::daemon::{Config as DaemonConfig, Daemon, LogSink};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config as RuntimeConfig, Runtime};
use ccsd_protocol::{read_frame, write_frame, ErrorCode, Frame, Message};

const STORE: [u8; 16] = [9; 16];
const PROVIDER: &str = "melt-pg";
const PW: &[u8] = b"SYNTHETIC-ADMIN-PASSWORD-activation-75-c3e1";
const ADMIN_PATH: &str = "/melt/db/postgres";
const VAR: &str = "MELT_PG_ADMIN_VERIFIER";
const PEER: &str = "fastenv@/run/fastenv.sock";

fn own_uid() -> u32 {
    let dir = tempfile::tempdir().unwrap();
    std::fs::metadata(dir.path()).unwrap().uid()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn files(dir: &Path) -> Vec<PathBuf> {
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

fn uuid_text(b: &[u8; 16]) -> String {
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// The minimal policy: session prepare's `Authorize` rule, which grants no
/// release, and, with `release`, the `Release` rule naming `scram-verifier`.
fn rules(uid: u32, release: bool) -> Vec<Rule> {
    let selectors = |action| Selectors {
        actions: BTreeSet::from([action]),
        uids: BTreeSet::from([uid]),
        paths: BTreeSet::from([ADMIN_PATH.to_string()]),
        tiers: BTreeSet::from([1]),
    };
    let mut out = vec![Rule {
        id: "session".into(),
        kind: RuleKind::Allow,
        selectors: selectors(Action::Authorize),
        constraints: Constraints {
            max_local_lifetime_secs: Some(60),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    }];
    if release {
        out.push(Rule {
            id: "boot".into(),
            kind: RuleKind::Allow,
            selectors: selectors(Action::Release),
            constraints: Constraints {
                delivery_modes: Some(BTreeSet::from([DeliveryMode::ScramVerifier])),
                ..Default::default()
            },
        });
    }
    out
}

#[derive(Clone)]
struct Source {
    records: Arc<Mutex<BTreeMap<[u8; 16], PreparedRecord>>>,
    now: Arc<AtomicU64>,
}

impl LifecycleSource for Source {
    fn peer(&self) -> String {
        PEER.into()
    }
    fn attest(&self, inc: &[u8; 16]) -> Result<PreparedRecord, SourceError> {
        let mut r = self
            .records
            .lock()
            .unwrap()
            .get(inc)
            .cloned()
            .ok_or(SourceError::NotFound)?;
        r.observed_at = self.now.load(Ordering::SeqCst);
        Ok(r)
    }
    fn snapshot(&self) -> Result<Snapshot, SourceError> {
        Ok(Snapshot {
            seq: 1,
            observed_at: self.now.load(Ordering::SeqCst),
            incarnations: self
                .records
                .lock()
                .unwrap()
                .iter()
                .map(|(k, v)| (*k, v.state))
                .collect(),
        })
    }
}

fn record(n: u8, now: u64) -> PreparedRecord {
    let inc = [n + 100; 16];
    PreparedRecord {
        boot_id: [5; 16],
        pid: 4242,
        start_time: 77,
        cgroup: format!("/fastenv/dom/inc-{}", uuid_text(&inc)),
        domain: "dom".into(),
        deployment: "dep".into(),
        service_id: [n; 16],
        generation: 2,
        incarnation_id: inc,
        digest: [n + 7; 32],
        nonce: [n + 50; 16],
        state: IncarnationState::Prepared,
        observed_at: now,
    }
}

struct Core {
    dir: tempfile::TempDir,
    socket: PathBuf,
    source: Source,
    /// Every type 71 frame payload the double was handed.
    presented: Arc<Mutex<Vec<Vec<u8>>>>,
    lines: Arc<Mutex<Vec<String>>>,
}

/// A daemon with a runtime whose policy is [`rules`]; with `watch`, its
/// verifier watcher is the fastenv double.
fn core(release: bool, watch: bool) -> Core {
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
        rules: rules(me, release),
        sources: Default::default(),
    };
    rt.apply_policy(me, &policy.encode()).unwrap();
    rt.init_vault(me).unwrap();
    rt.import_secret(
        me,
        me,
        ADMIN_PATH,
        1,
        PROVIDER,
        zeroize::Zeroizing::new(PW.to_vec()),
    )
    .unwrap();

    let now = Arc::new(AtomicU64::new(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    ));
    let source = Source {
        records: Arc::default(),
        now: Arc::clone(&now),
    };
    let watcher = Arc::new(Watcher::new(
        source.clone(),
        Enrollment {
            domain: "dom".into(),
            audience: "fastenv-dom".into(),
            issuer_id: [7; 16],
            key_epoch: 3,
            pinned_peer: PEER.into(),
        },
        ReceiptSigner::generate().unwrap(),
        Arc::new(move || now.load(Ordering::SeqCst)),
        15,
    ));
    let presented: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink: LogSink = {
        let lines = Arc::clone(&lines);
        Arc::new(move |args| lines.lock().unwrap().push(args.to_string()))
    };
    let socket = dir.path().join("c.sock");
    let tokio = tokio::runtime::Handle::current();
    let _g = tokio.enter();
    let daemon = Daemon::bind(DaemonConfig {
        socket_path: socket.clone(),
        allowed_uids: BTreeSet::from([me]),
        // SCOUT(ccsd-key-store-quota-delete-and-durability) EDIT: add `key_store_dir: None` if DaemonConfig gains the field.
        frame_deadline: Duration::from_secs(5),
    })
    .unwrap()
    .with_runtime(Arc::clone(&rt))
    .with_log_sink(sink);
    let daemon = if watch {
        let got = Arc::clone(&presented);
        daemon.with_verifier_watcher(Arc::new(
            move |rt: &Runtime, i: &BindingIntent, variable: &str, path: &str| {
                // What `FastenvWatch::bind_with_verifier` does, with the
                // type 71 frame recorded instead of sent.
                let (receipt, release) = watcher.bind_with_verifier(rt, i, variable, path)?;
                got.lock()
                    .unwrap()
                    .push(release.frame_payload(&receipt, [0x71; 16]).to_vec());
                Ok(receipt)
            },
        ))
    } else {
        daemon
    };
    tokio::spawn(daemon.run());
    Core {
        dir,
        socket,
        source,
        presented,
        lines,
    }
}

fn call(socket: &Path, message: Message) -> Message {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let frame = Frame {
        request_id: [3; 16],
        message,
    };
    write_frame(&mut s, &frame).unwrap();
    read_frame(&mut s).unwrap().message
}

/// fastenv's double prepares incarnation `n`; the workload prepares its
/// session over the wire, as melt-cred's `session_prepare` sends it, and then
/// sends type 75. Blocking: call it off the async workers.
fn prepare_and_bind(socket: &Path, source: &Source, n: u8) -> (Message, [u8; 16]) {
    let rec = record(n, source.now.load(Ordering::SeqCst));
    source
        .records
        .lock()
        .unwrap()
        .insert(rec.incarnation_id, rec.clone());
    let session = match call(
        socket,
        Message::SessionPrepare {
            service_id: rec.service_id,
            incarnation_id: rec.incarnation_id,
            nonce: rec.nonce,
            digest: rec.digest,
            job_deadline: None,
            path: ADMIN_PATH.into(),
            tier: 1,
            assurance: 0,
            local_lifetime_secs: 60,
            upstream_lifetime_secs: None,
            scopes: vec![],
            destination: None,
            delivery_mode: DeliveryMode::CcsdProxy as u8,
        },
    ) {
        Message::SessionPrepared { session_id } => session_id,
        other => panic!("prepare: {other:?}"),
    };
    let reply = call(
        socket,
        Message::WatcherSessionBindScramVerifier {
            session_id: session,
            domain: rec.domain.clone(),
            deployment: rec.deployment.clone(),
            service_id: rec.service_id,
            generation: rec.generation,
            incarnation_id: rec.incarnation_id,
            digest: rec.digest,
            nonce: rec.nonce,
            variable: VAR.into(),
            path: ADMIN_PATH.into(),
        },
    );
    (reply, session)
}

impl Core {
    /// Type 75 for incarnation `n`, off the async workers.
    async fn bind(&self, n: u8) -> (Message, [u8; 16]) {
        let (socket, source) = (self.socket.clone(), self.source.clone());
        tokio::task::spawn_blocking(move || prepare_and_bind(&socket, &source, n))
            .await
            .unwrap()
    }

    /// No log line, and no file in the store, holds the password or `secret`.
    fn holds_neither(&self, secret: &[u8]) {
        for l in self.lines.lock().unwrap().iter() {
            assert!(!contains(l.as_bytes(), &PW[..16]), "{l}");
            assert!(!contains(l.as_bytes(), secret), "{l}");
        }
        for f in files(&self.dir.path().join("store")) {
            let bytes = std::fs::read(&f).unwrap();
            assert!(!contains(&bytes, &PW[..16]), "{f:?} holds the password");
            assert!(!contains(&bytes, secret), "{f:?} holds the verifier");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_caller_gets_control_ok_and_only_fastenv_receives_the_verifier() {
    let c = core(true, true);
    let (reply, session) = c.bind(1).await;
    assert_eq!(reply, Message::ControlOk, "the caller's answer");

    // The double got exactly one type 71 frame, for that session's
    // incarnation, whose one variable is a verifier of the password.
    let frames = c.presented.lock().unwrap().clone();
    assert_eq!(frames.len(), 1);
    let frame = Frame::decode_payload(&frames[0]).unwrap();
    let Message::ActivationReceiptEnv(env) = frame.message else {
        panic!("not a type 71 frame: {frame:?}");
    };
    assert_eq!(env.receipt.session_id, session);
    assert_eq!(env.incarnation_id, [101; 16]);
    assert_eq!(env.receipt.incarnation_id, env.incarnation_id);
    assert_eq!(env.nonce, [51; 16]);
    assert_eq!(env.entries.len(), 1);
    assert_eq!(env.entries[0].name, VAR);
    let verifier = String::from_utf8(env.entries[0].value.expose().to_vec()).unwrap();
    assert!(verifier.starts_with("SCRAM-SHA-256$4096:"), "{verifier}");
    assert!(!contains(verifier.as_bytes(), PW));
    let stored_key = verifier.split('$').nth(2).unwrap().to_string();
    c.holds_neither(stored_key.as_bytes());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_release_presents_nothing_and_no_watcher_is_unavailable() {
    // The session rule alone: the bind is refused by core's policy, and the
    // double receives nothing.
    let c = core(false, true);
    match c.bind(1).await.0 {
        Message::RuntimeRefused { code, reason } => {
            assert_eq!(code, 4, "{reason}");
            assert!(reason.contains("NoApplicableAllow"), "{reason}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(c.presented.lock().unwrap().is_empty());
    c.holds_neither(b"SCRAM-SHA-256$");

    // Without a watcher the daemon serves no type 75.
    let c = core(true, false);
    assert_eq!(c.bind(2).await.0, Message::Error(ErrorCode::Unavailable));
}
