// policy_tightening_planes.rs — the mediated planes of the policy-tightening transaction, each over the
// authority it wraps: child tokens (the socket-grant authority), credential activation, relays.
//
// Canonical docs:
//   - docs/technical/fastenv-nesting.md ("Revocation is an observed transaction")
//   - crates/fastenv/docs/service-seam.md ("Policy tightening, as implemented")
//
// Plan: fastenv-policy-tightening-transaction
//
// Fixture tier, advisory: the real authorities (a real journal, a real activation store on disk, a real
// relay with its socketpairs) driven directly, not through a daemon or a running workload. The
// controller-lease plane is tested beside the reservation store, in src/reservations.rs. A consumed
// credential receipt stands for a credential the workload already holds: the plane reports it as not
// claimed, and this file asserts that it does.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fastenv::activation::fixture::FixtureSigner;
use fastenv::activation::{
    Activation, ActivationConfig, Enrollment as ActEnrollment, ReceiptFault,
};
use fastenv::backend::{DeploymentId, Generation, IncarnationId, Scope};
use fastenv::journal::{Clock, Journal, Options, SystemClock};
use fastenv::ns::nest::tighten::{Narrowing, Plane};
use fastenv::quota::admission::{DomainConfig, Ledger, Resources};
use fastenv::relay::{
    self, Class, Declarations, Declared, Defeat, Open, Setup, SystemResolver, Target, RELAY_FD_BASE,
};
use fastenv::reservations::{ControllerIdentity, DurableRecord, Liveness, Reservations, Settings};
use fastenv::socket_grant::{Authority, Enrollment, Grant, Peer, PeerProof, POLICY_FENCED};
use fastenv::tighten_planes::{ControllerPlane, CredentialPlane, RelayPlane, TokenPlane};

fn narrowing(txn: &str, scopes: &[&str], revoke: &[&str]) -> Narrowing {
    Narrowing {
        txn: txn.into(),
        scope: scopes[0].into(),
        subtree: scopes.iter().map(|s| s.to_string()).collect(),
        revoke_scopes: revoke.iter().map(|s| s.to_string()).collect(),
    }
}

// ---- child tokens --------------------------------------------------------------------------------------------

struct Clk(AtomicU64);
impl Clock for Clk {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Option<Peer>>>);
impl PeerProof for Fake {
    fn now(&self) -> std::io::Result<Option<Peer>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

#[test]
fn the_token_plane_fences_revokes_and_reads_back_the_authority_left() {
    let dir = tempfile::tempdir().unwrap();
    let clk = Arc::new(Clk(AtomicU64::new(1_000_000)));
    let mut o = Options::new("boot-1", "/fastenv");
    o.clock = clk.clone();
    o.reserve_bytes = 4096;
    let (j, _) = Journal::open(dir.path(), o).unwrap();
    let j = Arc::new(j);
    let a = Authority::new(j.clone(), clk.clone(), uid()).unwrap();
    let peer = Peer {
        uid: uid(),
        pid: 4242,
        start_time: 9,
        cgroup: "/fastenv/ctl".into(),
    };
    a.enroll(Enrollment::controller("ctl", &peer, "boot-1"))
        .unwrap();
    a.mark_recovered();
    let grant = Grant {
        ops: ["status".to_owned()].into_iter().collect(),
        ..Grant::default()
    };
    let t1 = a
        .issue_root("ctl", "job-c1", grant.clone(), None, None)
        .unwrap();
    let t2 = a
        .issue_root("ctl", "job-c2", grant.clone(), None, None)
        .unwrap();
    let plane = TokenPlane {
        authority: a.clone(),
        jobs: vec![
            ("c1".into(), "job-c1".into()),
            ("c2".into(), "job-c2".into()),
        ],
    };
    let n = narrowing("t1", &["c1", "c2"], &["c1"]);
    let fake = Fake(Arc::new(Mutex::new(Some(peer.clone()))));
    let req = serde_json::json!({"op": "status"});
    // Before the fence the token passes the gate's checks (it may still be refused for its scope, but
    // not for the fence).
    let before = a.recheck_read(t1.token.expose(), &fake, &req);
    assert!(
        before
            .as_ref()
            .err()
            .is_none_or(|r| !r.to_string().contains(POLICY_FENCED)),
        "{before:?}"
    );
    plane.fence(&n).unwrap();
    // Fenced: no new token for the job, no mediated operation under an existing one.
    let issue = a.issue_root("ctl", "job-c1", grant.clone(), None, None);
    assert!(issue.unwrap_err().to_string().contains(POLICY_FENCED));
    let fenced = a.recheck_read(t1.token.expose(), &fake, &req).unwrap_err();
    assert!(fenced.to_string().contains(POLICY_FENCED), "{fenced}");
    // The other job is in the fenced subtree too (it was named), so it is fenced as well.
    assert!(a
        .recheck_read(t2.token.expose(), &fake, &req)
        .unwrap_err()
        .to_string()
        .contains(POLICY_FENCED));
    // Enforcement revokes only the affected scope's job, and the read-back is from the authority.
    assert_eq!(
        plane.residual(&n).unwrap().len(),
        1,
        "usable before enforcement"
    );
    plane.enforce(&n).unwrap();
    assert!(plane.residual(&n).unwrap().is_empty());
    assert!(a.usable_tokens_of_job("job-c1").is_empty());
    assert_eq!(
        a.usable_tokens_of_job("job-c2").len(),
        1,
        "c2 was not affected"
    );
    assert!(!plane.not_claimed(&n).is_empty());
    // Release lifts the fence for the job that survived.
    plane.release(&n).unwrap();
    let after = a.recheck_read(t2.token.expose(), &fake, &req);
    assert!(
        after
            .as_ref()
            .err()
            .is_none_or(|r| !r.to_string().contains(POLICY_FENCED)),
        "{after:?}"
    );
    // And the revoked token is revoked, not fenced.
    let gone = a.recheck_read(t1.token.expose(), &fake, &req).unwrap_err();
    assert!(gone.to_string().contains("grant-revoked"), "{gone}");
}

// ---- credentials ---------------------------------------------------------------------------------------------

const INC: &str = "00000000-0000-4000-8000-000000000042";

#[test]
fn the_credential_plane_withdraws_prepared_records_and_reports_a_consumed_receipt_as_not_claimed() {
    let dir = tempfile::tempdir().unwrap();
    let signer = FixtureSigner::generate();
    let cfg = ActivationConfig {
        enrollment: ActEnrollment {
            issuer_id: [7; 16],
            key_epoch: 3,
            audience: "fastenv-native@host-1".into(),
            domain: "domain-a".into(),
            public_key: signer.public_key(),
        },
        policy_epoch: 9,
        slots: vec!["proxy".into()],
        resources: BTreeSet::from(["mount".to_owned()]),
        prepare_ttl_ms: 60_000,
    };
    let act = Arc::new(Activation::open(dir.path(), cfg).unwrap());
    let rec = act
        .record_prepared(INC, [1; 32], "svc", "shop", 1, 1000)
        .unwrap();
    assert!(act.prepared(INC).is_some());
    let plane = CredentialPlane {
        activation: act.clone(),
        incarnations: vec![("c1".into(), INC.into())],
    };
    let n = narrowing("t1", &["c1"], &["c1"]);
    // A nonce consumed before the transaction: the credential reached the workload.
    act.consume(&[5; 16], INC).unwrap().unwrap();
    plane.fence(&n).unwrap();
    // Fenced: no further receipt is consumed for the incarnation.
    assert_eq!(
        act.consume(&rec.nonce, INC).unwrap(),
        Err(ReceiptFault::PolicyFenced)
    );
    assert_eq!(plane.residual(&n).unwrap().len(), 1, "still prepared");
    plane.enforce(&n).unwrap();
    assert!(plane.residual(&n).unwrap().is_empty());
    assert!(act.prepared(INC).is_none());
    let nc = plane.not_claimed(&n);
    assert_eq!(nc.len(), 1, "{nc:?}");
    assert!(nc[0].contains("already consumed") && nc[0].contains("destination-side"));
    plane.release(&n).unwrap();
    // The fence is gone. (The prepared record is gone too, so nothing can be consumed from it.)
    assert!(act.consume(&[6; 16], INC).unwrap().is_ok());
}

// ---- relays --------------------------------------------------------------------------------------------------

#[test]
fn the_relay_plane_fences_revokes_and_releases() {
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let pairs = Setup {
        incarnation: "inc-plane".into(),
        declarations: Arc::new(Declarations::load(vec![]).unwrap()),
        granted: vec![],
        health: None,
        expires_unix_ms: clock.now_ms() + 60_000,
        clock,
        resolver: Arc::new(SystemResolver),
        ledger: None,
        defeat: Default::default(),
    }
    .open()
    .unwrap();
    let relay = pairs.relay.clone();
    let plane = RelayPlane {
        relays: vec![("c1".into(), relay.clone())],
    };
    let n = narrowing("t1", &["c1"], &["c1"]);
    assert!(!relay.is_fenced() && !relay.is_revoked());
    plane.fence(&n).unwrap();
    assert!(relay.is_fenced() && !relay.is_revoked());
    assert_eq!(plane.residual(&n).unwrap().len(), 1);
    plane.enforce(&n).unwrap();
    assert!(relay.is_revoked());
    assert!(plane.residual(&n).unwrap().is_empty());
    assert!(!plane.not_claimed(&n).is_empty());
    plane.release(&n).unwrap();
    assert!(!relay.is_fenced(), "the fence is lifted");
    assert!(relay.is_revoked(), "the revocation is not");
}

/// The plane reports clean only when the relay is revoked and no pair is live. The relay here is the
/// defeated one whose revocation shuts nothing, so a pair stays live after the revoke and the plane
/// must name it as residue until the pair ends.
#[test]
fn the_relay_plane_reports_a_live_pair_after_revoke_as_residue() {
    use std::os::fd::AsRawFd;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let _ = hold_rx.recv();
        drop(stream);
    });
    let free = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let decl = Declared {
        name: "app-db".into(),
        class: Class::Database,
        protocol: "tcp".into(),
        listen_port: Some(free),
        to: Target::Addr {
            addr: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            port,
        },
        slots: 1,
        max_connections: None,
        max_buffer_bytes: 65536,
        health_paths: vec![],
    };
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let pairs = Setup {
        incarnation: "inc-plane-live".into(),
        declarations: Arc::new(Declarations::load(vec![decl]).unwrap()),
        granted: vec!["app-db".into()],
        health: None,
        expires_unix_ms: clock.now_ms() + 60_000,
        clock,
        resolver: Arc::new(SystemResolver),
        ledger: None,
        defeat: Defeat::NoExpiryCheck,
    }
    .open()
    .unwrap();
    let relay = pairs.relay.clone();
    relay.start().unwrap();
    let id = relay.endpoint_ids()["app-db"];
    let row = &pairs.agent.endpoints[0];
    let fd = pairs.job_ends[(row.first_fd - RELAY_FD_BASE) as usize].as_raw_fd();
    assert!(relay::job::open(fd, &Open::of(&id, 0)).unwrap().ok);
    assert_eq!(relay.live_pairs(), 1);

    let plane = RelayPlane {
        relays: vec![("c1".into(), relay.clone())],
    };
    let n = narrowing("t-live", &["c1"], &["c1"]);
    plane.enforce(&n).unwrap();
    assert!(relay.is_revoked());
    let left = plane.residual(&n).unwrap();
    assert_eq!(
        left.len(),
        1,
        "a revoked relay with a live pair is residue: {left:?}"
    );
    assert!(left[0].contains("still live"), "{left:?}");

    // Both sides end the pair; the plane is then clean.
    let _ = hold_tx.send(());
    // SAFETY: a shutdown of the job's end, which this test holds.
    unsafe { libc::shutdown(fd, libc::SHUT_WR) };
    let deadline = Instant::now() + Duration::from_secs(5);
    while !plane.residual(&n).unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(relay.live_pairs(), 0);
    assert!(plane.residual(&n).unwrap().is_empty());
    relay.close();
}

// ---- controller leases -----------------------------------------------------------------------------------

struct NoRecord;
impl DurableRecord for NoRecord {
    fn current_generation(&self, _p: &str, _s: &Scope) -> Option<Generation> {
        None
    }
    fn holds(&self, _p: &str, _s: &Scope, _i: &IncarnationId) -> bool {
        false
    }
    fn liveness(&self, _p: &str, _s: &Scope, _i: &IncarnationId) -> Liveness {
        Liveness::Unknown
    }
}

fn some_resources() -> Resources {
    Resources {
        memory_bytes: 8 << 30,
        cpu_millis: 8_000,
        pids: 4_096,
        containers: 32,
        pulls: 4,
        expanded_bytes: 1 << 34,
        writable_bytes: 1 << 34,
        log_bytes: 1 << 24,
        records: 1 << 16,
        streams: 16,
        connections: 64,
        network_buffer_bytes: 1 << 24,
    }
}

fn reserve() -> Resources {
    Resources {
        memory_bytes: 1 << 28,
        cpu_millis: 500,
        pids: 64,
        containers: 1,
        pulls: 1,
        expanded_bytes: 1 << 28,
        writable_bytes: 1 << 28,
        log_bytes: 1 << 16,
        records: 256,
        streams: 2,
        connections: 4,
        network_buffer_bytes: 1 << 16,
    }
}

fn controller_session(deployment: &str, n: u64) -> ControllerIdentity {
    ControllerIdentity {
        principal: "ctl".into(),
        deployment: DeploymentId::parse(deployment).unwrap(),
        session: fastenv::backend::SessionId::parse(&format!("00000000-0000-4000-8000-{n:012x}"))
            .unwrap(),
    }
}

/// With the first of two selected controller expiries failing to persist, `enforce` still expires the
/// second lease and its error names the first.
#[test]
fn the_controller_plane_expires_every_selected_lease_when_the_first_expiry_fails_to_persist() {
    let dir = tempfile::tempdir().unwrap();
    let clk = Arc::new(Clk(AtomicU64::new(1_000)));
    let config = DomainConfig {
        capacity: some_resources(),
        control_plane: reserve(),
        headroom: reserve(),
    };
    let ledger = Arc::new(Ledger::open(&dir.path().join("admission"), config).unwrap());
    let (r, _) = Reservations::open(
        &dir.path().join("controllers"),
        ledger,
        Arc::new(NoRecord),
        clk.clone(),
        Settings::new("grant-root", some_resources()),
    )
    .unwrap();
    let r = Arc::new(r);
    let shop = DeploymentId::parse("shop").unwrap();
    let blog = DeploymentId::parse("blog").unwrap();
    r.acquire_controller(&controller_session("shop", 1))
        .unwrap();
    r.acquire_controller(&controller_session("blog", 2))
        .unwrap();
    assert!(r.controller_live("ctl", &shop) && r.controller_live("ctl", &blog));

    let plane = ControllerPlane {
        reservations: r.clone(),
        controllers: vec![
            ("c1".into(), ("ctl".into(), shop.clone())),
            ("c2".into(), ("ctl".into(), blog.clone())),
        ],
    };
    let n = narrowing("t-ctl", &["c1", "c2"], &["c1", "c2"]);
    r.fail_next_writes(1);
    let err = plane
        .enforce(&n)
        .expect_err("the first expiry did not persist");
    assert!(
        err.contains("ctl/shop"),
        "the error names the first controller: {err}"
    );
    assert!(!err.contains("ctl/blog"), "the second one succeeded: {err}");
    assert!(
        !r.controller_live("ctl", &blog),
        "the second selected lease is expired although the first failed"
    );
    assert!(
        r.controller_live("ctl", &shop),
        "the first lease could not be written and stays live"
    );
    // The transaction retries: the failed one is attempted again and now expires.
    plane.enforce(&n).unwrap();
    assert!(!r.controller_live("ctl", &shop));
}
