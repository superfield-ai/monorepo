//! Leases over a real melt-cred Unix socket: issue, read, expiry, revoke, kernel uid refusal, a leak scan, and the
//! fail-closed audit sink.
//!
//! The clock is a `ManualClock` shared with the store, so expiry is driven by the test and not by sleeping.
//! The socket lives under `$XDG_RUNTIME_DIR` or `$HOME/tmp`, never in a root directory.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use melt_cred::kms::{Kms, KEY_LEN};
use melt_cred::lease::{LeaseError, LeasePolicy, LeaseStore, ManualClock};
use melt_cred::socket::{
    AuditRecord, AuditSink, ClientError, LeaseClient, LeaseServer, ServerHandle, ServerOptions,
};

const SECRET: &[u8] = b"lease-socket-canary-7f3a9c";
const OTHER: &[u8] = b"second-scope-canary-41be02";

fn me() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

fn socket_base() -> PathBuf {
    if let Some(d) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        if d.is_dir() {
            return d;
        }
    }
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME is set"));
    let d = home.join("tmp");
    std::fs::create_dir_all(&d).unwrap();
    d
}

// Fields drop in order: the server stops before its directory is removed.
struct Rig {
    server: ServerHandle,
    store: Arc<LeaseStore>,
    clock: ManualClock,
    log: Arc<Mutex<Vec<String>>>,
    _dir: tempfile::TempDir,
}

impl Rig {
    fn new(policy: LeasePolicy) -> Rig {
        Rig::with_audit(policy, None)
    }

    /// With `audit`, the server sends its records there instead of to the log.
    fn with_audit(policy: LeasePolicy, audit: Option<AuditSink>) -> Rig {
        let dir = tempfile::Builder::new()
            .prefix("mcl")
            .tempdir_in(socket_base())
            .unwrap();
        let clock = ManualClock::starting_at(Duration::from_secs(1_800_000_000));
        let kms = Kms::new(vec![(1, [42u8; KEY_LEN])]).unwrap();
        let store = Arc::new(LeaseStore::new(kms, policy, Arc::new(clock.clone())));
        store.put("db", SECRET).unwrap();
        store.put("api", OTHER).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let server = LeaseServer::bind(
            &dir.path().join("cred.sock"),
            store.clone(),
            ServerOptions::default(),
        )
        .unwrap()
        .with_log(Arc::new(move |l: &str| {
            sink.lock().unwrap().push(l.to_string())
        }));
        let server = match audit {
            Some(a) => server.with_audit(a),
            None => server,
        }
        .spawn()
        .unwrap();
        Rig {
            _dir: dir,
            store,
            clock,
            server,
            log,
        }
    }

    fn allowed() -> Rig {
        Rig::new(
            LeasePolicy::new()
                .allow(me(), "db", Duration::from_secs(60))
                .allow(me(), "api", Duration::from_secs(60)),
        )
    }

    fn client(&self) -> LeaseClient {
        LeaseClient::connect(self.server.path()).unwrap()
    }
}

fn refused(r: Result<impl std::fmt::Debug, ClientError>) -> LeaseError {
    match r {
        Err(ClientError::Refused(e)) => e,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_lease_obtained_on_the_socket_reads_before_expiry() {
    let rig = Rig::allowed();
    let mut c = rig.client();
    let g = c.issue("db", Duration::from_secs(30)).unwrap();
    assert_eq!(g.scope, "db");
    assert_eq!(g.expires_at, 1_800_000_030);
    rig.clock.advance(Duration::from_secs(29));
    assert_eq!(c.read(&g.id).unwrap().expose(), SECRET);
    // A second connection from the same uid reads it too: the lease is bound to the uid, not the connection.
    assert_eq!(rig.client().read(&g.id).unwrap().expose(), SECRET);
}

#[test]
fn a_read_after_the_ttl_is_refused_as_expired() {
    let rig = Rig::allowed();
    let mut c = rig.client();
    let g = c.issue("db", Duration::from_secs(10)).unwrap();
    assert_eq!(c.read(&g.id).unwrap().expose(), SECRET);
    rig.clock.advance(Duration::from_secs(10));
    assert_eq!(refused(c.read(&g.id)), LeaseError::Expired);
    rig.clock.advance(Duration::from_secs(100));
    assert_eq!(refused(c.read(&g.id)), LeaseError::Expired);
    // A fresh lease still works after the old one expired.
    let g2 = c.issue("db", Duration::from_secs(10)).unwrap();
    assert_eq!(c.read(&g2.id).unwrap().expose(), SECRET);
}

#[test]
fn revoke_refuses_that_lease_and_leaves_the_others() {
    let rig = Rig::allowed();
    let mut c = rig.client();
    let a = c.issue("db", Duration::from_secs(60)).unwrap();
    let b = c.issue("db", Duration::from_secs(60)).unwrap();
    let d = c.issue("api", Duration::from_secs(60)).unwrap();
    assert_ne!(a.id, b.id);
    c.revoke(&a.id).unwrap();
    assert_eq!(refused(c.read(&a.id)), LeaseError::Revoked);
    assert_eq!(c.read(&b.id).unwrap().expose(), SECRET);
    assert_eq!(c.read(&d.id).unwrap().expose(), OTHER);
    // Revoking twice is not an error, and the lease stays refused.
    c.revoke(&a.id).unwrap();
    assert_eq!(refused(rig.client().read(&a.id)), LeaseError::Revoked);
    assert!(!rig.store.live().contains(&a.id));
    assert!(rig.store.live().contains(&b.id));
}

#[test]
fn a_peer_whose_kernel_uid_is_not_allowed_is_refused() {
    let other = me().wrapping_add(1);
    let rig = Rig::new(LeasePolicy::new().allow(other, "db", Duration::from_secs(60)));
    let mut c = rig.client();
    assert_eq!(
        refused(c.issue("db", Duration::from_secs(5))),
        LeaseError::Forbidden { uid: me() }
    );
    assert!(rig.store.live().is_empty());
}

#[test]
fn defeat_run_a_forged_uid_field_does_not_change_the_peer() {
    let other = me().wrapping_add(1);
    let rig = Rig::new(LeasePolicy::new().allow(other, "db", Duration::from_secs(60)));
    let mut c = rig.client();
    // The request names the allowed uid. The server must still see the kernel's uid and refuse.
    for line in [
        format!("ISSUE scope=db ttl=5 uid={other}"),
        format!("ISSUE uid={other} scope=db ttl=5"),
        format!("ISSUE scope=db ttl=5 peer_uid={other} as={other}"),
    ] {
        let reply = c.request_line(&line).unwrap();
        assert_eq!(
            reply.as_str(),
            format!("ERR forbidden uid={}", me()),
            "{line}"
        );
    }
    assert!(rig.store.live().is_empty());
    // And a lease issued to the other uid (straight on the store) cannot be read from this peer by naming it.
    let g = rig
        .store
        .issue(other, "db", Duration::from_secs(60))
        .unwrap();
    let reply = c
        .request_line(&format!("READ lease={} uid={other}", g.id))
        .unwrap();
    assert_eq!(reply.as_str(), format!("ERR forbidden uid={}", me()));
    let reply = c
        .request_line(&format!("REVOKE lease={} uid={other}", g.id))
        .unwrap();
    assert_eq!(reply.as_str(), format!("ERR forbidden uid={}", me()));
    assert!(rig.store.live().contains(&g.id));
}

#[test]
fn no_lease_secret_appears_in_argv_env_debug_or_log() {
    let rig = Rig::allowed();
    let mut c = rig.client();
    let g = c.issue("db", Duration::from_secs(10)).unwrap();
    let secret = c.read(&g.id).unwrap();
    assert_eq!(secret.expose(), SECRET);
    rig.clock.advance(Duration::from_secs(11));
    let expired = c.read(&g.id).unwrap_err();
    let g2 = c.issue("api", Duration::from_secs(10)).unwrap();
    c.revoke(&g2.id).unwrap();
    let revoked = c.read(&g2.id).unwrap_err();
    c.request_line("READ lease=nothex").unwrap();

    let needles: Vec<Vec<u8>> = {
        use base64::Engine;
        let mut v = Vec::new();
        for s in [SECRET, OTHER] {
            v.push(s.to_vec());
            v.push(
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(s)
                    .into_bytes(),
            );
        }
        v
    };
    let scan = |what: &str, hay: &[u8]| {
        for n in &needles {
            assert!(
                !hay.windows(n.len()).any(|w| w == n.as_slice()),
                "a secret appears in {what}"
            );
        }
    };

    scan("argv", &std::fs::read("/proc/self/cmdline").unwrap());
    scan("environ", &std::fs::read("/proc/self/environ").unwrap());
    for (k, v) in std::env::vars_os() {
        scan("the environment", k.as_encoded_bytes());
        scan("the environment", v.as_encoded_bytes());
    }
    let debug = format!(
        "{:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?} {expired} {revoked}",
        rig.store, g, g2, secret, expired, revoked, rig.server, c
    );
    scan("Debug and Display output", debug.as_bytes());
    let log = rig.log.lock().unwrap().join("\n");
    assert!(
        log.contains("op=read"),
        "the server logged the reads: {log}"
    );
    assert!(log.contains("outcome=expired"), "{log}");
    assert!(log.contains("outcome=revoked"), "{log}");
    scan("the server log", log.as_bytes());
}

#[test]
fn a_socket_path_holding_a_regular_file_is_refused() {
    let dir = tempfile::Builder::new()
        .prefix("mcl")
        .tempdir_in(socket_base())
        .unwrap();
    let path = dir.path().join("cred.sock");
    std::fs::write(&path, b"not a socket").unwrap();
    let kms = Kms::new(vec![(1, [1u8; KEY_LEN])]).unwrap();
    let store = Arc::new(LeaseStore::new(
        kms,
        LeasePolicy::new(),
        Arc::new(ManualClock::default()),
    ));
    let err = LeaseServer::bind(&path, store, ServerOptions::default()).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&path).unwrap(), b"not a socket");
}

/// An audit sink that refuses every record after `ok` records, and keeps the ones it accepted.
fn failing_after(ok: usize) -> (AuditSink, Arc<Mutex<Vec<AuditRecord>>>) {
    let kept = Arc::new(Mutex::new(Vec::new()));
    let k = kept.clone();
    let sink: AuditSink = Arc::new(move |r: &AuditRecord| {
        let mut g = k.lock().unwrap();
        if g.len() >= ok {
            return Err(std::io::Error::other("audit store gone"));
        }
        g.push(r.clone());
        Ok(())
    });
    (sink, kept)
}

fn allow_all() -> LeasePolicy {
    LeasePolicy::new()
        .allow(me(), "db", Duration::from_secs(60))
        .allow(me(), "api", Duration::from_secs(60))
}

/// Feature `melt-deploy-scheduler-lease-audit-durable-sink`. A sink that errs refuses the ISSUE with
/// `ERR audit_unavailable` and revokes the lease it granted, and a READ of a lease issued while the sink still worked
/// gets no SECRET line. Defeat run: ignoring the sink's `Err` in `serve_connection` sends the SECRET line.
#[test]
fn a_failed_audit_write_refuses_issue_and_read() {
    // The first record (one ISSUE) is accepted, every later one is refused.
    let (sink, kept) = failing_after(1);
    let rig = Rig::with_audit(allow_all(), Some(sink));
    let mut c = rig.client();
    let early = c.issue("db", Duration::from_secs(30)).unwrap();
    assert_eq!(kept.lock().unwrap().len(), 1);

    let reply = c.request_line("ISSUE scope=db ttl=30").unwrap();
    assert_eq!(reply.as_str(), "ERR audit_unavailable");
    // The lease the store granted for that ISSUE is revoked: only the early lease is live.
    assert_eq!(
        rig.store.live().into_iter().collect::<Vec<_>>(),
        vec![early.id.clone()]
    );

    let reply = c.request_line(&format!("READ lease={}", early.id)).unwrap();
    assert_eq!(reply.as_str(), "ERR audit_unavailable");
    assert!(!reply.starts_with("SECRET"), "{}", reply.as_str());
    // The same through the client: a refusal, never the bytes.
    assert!(matches!(
        c.read(&early.id),
        Err(ClientError::Refused(LeaseError::Malformed(code))) if code == "audit_unavailable"
    ));
    assert_eq!(kept.lock().unwrap().len(), 1, "nothing more was recorded");
}

/// Feature `melt-deploy-scheduler-lease-audit-durable-sink`. A sink that errs does not keep a lease alive: the
/// REVOKE takes effect, and a later READ (with the sink working again) is refused as revoked.
#[test]
fn a_failed_audit_write_still_revokes() {
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let f = fail.clone();
    let sink: AuditSink = Arc::new(move |_: &AuditRecord| {
        if f.load(std::sync::atomic::Ordering::SeqCst) {
            Err(std::io::Error::other("audit store gone"))
        } else {
            Ok(())
        }
    });
    let rig = Rig::with_audit(allow_all(), Some(sink));
    let mut c = rig.client();
    let g = c.issue("db", Duration::from_secs(30)).unwrap();
    assert!(rig.store.live().contains(&g.id));
    fail.store(true, std::sync::atomic::Ordering::SeqCst);
    c.revoke(&g.id).unwrap();
    assert!(!rig.store.live().contains(&g.id), "the revoke took effect");
    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(refused(c.read(&g.id)), LeaseError::Revoked);
}
