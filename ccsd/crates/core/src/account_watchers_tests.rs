//! One watcher enrollment per workload account ([`ByAccount`], feature
//! `melt-separate-accounts-ccsd-proxy-credentials`). Under melt's
//! `accounts: separate` each workload account runs a fastenv server of its
//! own, so CCSD's watcher is enrolled with each server, keyed by the account's
//! UID, and a bind is answered only through the server of the peer's account.
//!
//! Honest scope: a fixture [`LifecycleSource`] per account stands in for each
//! fastenv server, and the two accounts are two UIDs of one process (the
//! one-account CI host, melt `docs/decisions.md`, 25 November 2026). Core is
//! real. The real fastenv wire client and the shipped daemon are
//! `tests/fastenv_renewal.rs`. Developer-host evidence, advisory.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};
use crate::runtime::{Config, SessionIds};

const STORE: [u8; 16] = [9; 16];
const ADMIN: u32 = 2;
const RESPONDER: u32 = 3;
/// Two workload accounts, each running a fastenv server of its own.
const WA: u32 = 1000;
const WB: u32 = 1001;

/// One account's fastenv server: the records it holds, and how many times the
/// watcher read it.
#[derive(Clone)]
struct Server {
    peer: String,
    records: Arc<Mutex<BTreeMap<[u8; 16], PreparedRecord>>>,
    reads: Arc<AtomicUsize>,
    now: Arc<AtomicU64>,
}

impl LifecycleSource for Server {
    fn peer(&self) -> String {
        self.peer.clone()
    }
    fn attest(&self, inc: &[u8; 16]) -> Result<PreparedRecord, SourceError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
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

/// The pinned peer of account `uid`'s server: fastenv runs as the account.
fn peer_of(uid: u32) -> String {
    format!("fastenv uid={uid} at /run/fastenv-{uid}/fastenv.sock")
}

fn enrollment(uid: u32) -> Enrollment {
    Enrollment {
        domain: "dom".into(),
        audience: format!("fastenv-{uid}"),
        issuer_id: [7; 16],
        key_epoch: 3,
        pinned_peer: peer_of(uid),
    }
}

/// Workload `n`'s prepared incarnation on its account's server. Each account
/// is a deployment of its own.
fn record(n: u8, deployment: &str) -> PreparedRecord {
    let inc = [n + 100; 16];
    PreparedRecord {
        boot_id: [5; 16],
        pid: 4242,
        start_time: 77,
        cgroup: format!("/fastenv/dom/inc-{}", uuid_text(&inc)),
        domain: "dom".into(),
        deployment: deployment.into(),
        service_id: [n; 16],
        generation: 2,
        incarnation_id: inc,
        digest: [n + 7; 32],
        nonce: [n + 50; 16],
        state: IncarnationState::Prepared,
        observed_at: 0,
    }
}

struct Env {
    _dir: tempfile::TempDir,
    rt: Runtime,
    servers: BTreeMap<u32, Server>,
    watchers: ByAccount<Watcher<Server>>,
}

/// Core with a policy that lets both accounts prepare sessions on `/app/**`,
/// so only the watcher's routing tells the accounts apart, and the watcher
/// enrolled with the servers of `enrolled`.
fn env(enrolled: &[u32]) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let time = Arc::new(AtomicU64::new(1_000));
    let t = Arc::clone(&time);
    let mut c = Config::new(dir.path(), STORE);
    c.admins = BTreeSet::from([ADMIN]);
    c.responders = BTreeSet::from([RESPONDER]);
    c.clock = Arc::new(move || t.load(Ordering::SeqCst));
    let rt = Runtime::bootstrap(c).unwrap();
    let mut r = rule(
        "app",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    );
    r.selectors.uids = BTreeSet::from([WA, WB]);
    let mut p = policy(vec![r]);
    p.policy_epoch = 1;
    rt.apply_policy(ADMIN, &p.encode()).unwrap();
    let mut servers = BTreeMap::new();
    for (uid, n, deployment) in [(WA, 1u8, "web"), (WB, 2u8, "api")] {
        let s = Server {
            peer: peer_of(uid),
            records: Arc::new(Mutex::new(BTreeMap::new())),
            reads: Arc::new(AtomicUsize::new(0)),
            now: Arc::clone(&time),
        };
        let rec = record(n, deployment);
        s.records.lock().unwrap().insert(rec.incarnation_id, rec);
        servers.insert(uid, s);
    }
    let mut by_account = BTreeMap::new();
    for uid in enrolled {
        let t2 = Arc::clone(&time);
        by_account.insert(
            *uid,
            Watcher::new(
                servers[uid].clone(),
                enrollment(*uid),
                ReceiptSigner::generate().unwrap(),
                Arc::new(move || t2.load(Ordering::SeqCst)),
                15,
            ),
        );
    }
    Env {
        _dir: dir,
        rt,
        servers,
        watchers: ByAccount::new(by_account),
    }
}

impl Env {
    /// A session account `uid` prepares for workload `n`'s incarnation.
    fn session(&self, uid: u32, n: u8) -> [u8; 16] {
        let mut r = request();
        r.uid = uid;
        r.upstream_lifetime_secs = None;
        r.local_lifetime_secs = 60;
        self.rt
            .prepare_session(
                uid,
                SessionIds {
                    service_id: [n; 16],
                    incarnation_id: [n + 100; 16],
                    nonce: [n + 50; 16],
                    digest: [n + 7; 32],
                    job_deadline: None,
                },
                r,
            )
            .unwrap()
    }

    /// What the daemon builds from a type 67 frame: the peer is the kernel's
    /// answer for the connection, every other field an intent.
    fn intent(&self, peer_uid: u32, n: u8, deployment: &str, id: [u8; 16]) -> BindingIntent {
        BindingIntent {
            uid: peer_uid,
            session_id: id,
            domain: "dom".into(),
            deployment: deployment.into(),
            service_id: [n; 16],
            generation: 2,
            incarnation_id: [n + 100; 16],
            digest: [n + 7; 32],
            nonce: [n + 50; 16],
        }
    }

    /// The bind of the daemon's `Watches::Accounts`: routed by the peer UID.
    fn bind(&self, intent: &BindingIntent) -> Result<ActivationReceipt, BindFault> {
        self.watchers.bind(intent.uid, |w| w.bind(&self.rt, intent))
    }

    fn reads(&self, uid: u32) -> usize {
        self.servers[&uid].reads.load(Ordering::SeqCst)
    }

    fn bound(&self, uid: u32) -> Vec<([u8; 16], u32)> {
        self.watchers
            .get(uid)
            .map(|w| w.bound_sessions())
            .unwrap_or_default()
    }
}

/// Each account's bind is answered through its own server, and carries its
/// own UID as the peer: the session is bound in core under that UID, tracked
/// by that account's watcher only, and the receipt names that server.
#[test]
fn each_account_binds_through_its_own_fastenv_server_with_its_own_peer_uid() {
    let e = env(&[WA, WB]);
    let sa = e.session(WA, 1);
    let ra = e.bind(&e.intent(WA, 1, "web", sa)).expect("A binds");
    assert_eq!((e.reads(WA), e.reads(WB)), (1, 0));
    assert_eq!(ra.body.audience, "fastenv-1000");
    assert_eq!(ra.body.deployment, "web");
    assert_eq!(e.bound(WA), [(sa, WA)]);
    assert!(e.bound(WB).is_empty());
    e.rt.session_view(WA, sa).expect("A's session is A's");

    let sb = e.session(WB, 2);
    let rb = e.bind(&e.intent(WB, 2, "api", sb)).expect("B binds");
    assert_eq!((e.reads(WA), e.reads(WB)), (1, 1));
    assert_eq!(rb.body.audience, "fastenv-1001");
    assert_eq!(rb.body.deployment, "api");
    assert_eq!(e.bound(WB), [(sb, WB)]);
    assert_eq!(e.bound(WA), [(sa, WA)]);
}

/// A workload in account B cannot get a credential for account A's
/// incarnation. B's bind goes to B's server, which does not hold A's record,
/// and CCSD refuses it naming B's UID. A's server is never read and nothing
/// is bound. (Core also refuses a second prepare for one incarnation, so B
/// prepares first here: the watcher's routing is the check under test.)
#[test]
fn account_b_cannot_bind_account_a_s_incarnation_and_the_refusal_names_its_uid() {
    let e = env(&[WA, WB]);
    // B prepares a session of its own for A's incarnation, which the policy
    // allows, so only the watcher's routing stands between them.
    let sb = e.session(WB, 1);
    let f = e.bind(&e.intent(WB, 1, "web", sb)).unwrap_err();
    assert_eq!(f, BindFault::NotInAccount { peer_uid: WB });
    assert!(format!("{f:?}").contains("1001"), "{f:?}");
    assert_eq!(f.code(), 109);
    assert_eq!((e.reads(WA), e.reads(WB)), (0, 1));
    assert!(e.bound(WA).is_empty() && e.bound(WB).is_empty());
}

/// A peer whose account has no enrolled server is refused naming its UID,
/// and no server is read.
#[test]
fn a_peer_with_no_enrolled_account_server_is_refused_by_uid() {
    let e = env(&[WA, WB]);
    let f = e.bind(&e.intent(4242, 1, "web", [1; 16])).unwrap_err();
    assert_eq!(f, BindFault::NoAccountServer { peer_uid: 4242 });
    assert_eq!(f.code(), 108);
    assert!(format!("{f:?}").contains("4242"), "{f:?}");
    assert_eq!((e.reads(WA), e.reads(WB)), (0, 0));
}

/// Every other refusal of the account's own server keeps its own fault.
#[test]
fn a_refusal_other_than_an_unknown_incarnation_keeps_its_fault() {
    let e = env(&[WA, WB]);
    let sa = e.session(WA, 1);
    let mut i = e.intent(WA, 1, "web", sa);
    i.nonce = [0; 16];
    assert_eq!(e.bind(&i).unwrap_err(), BindFault::Mismatch);
}

/// Defeat run, as the test plan names it: the watcher enrolled with the first
/// account's server only, as before this feature. The second account's own
/// credential case then fails by name, `NoAccountServer` with its UID, while
/// the first account's still binds.
#[test]
fn defeat_run_one_enrolled_server_refuses_the_second_account_s_own_credential() {
    let e = env(&[WA]);
    let sa = e.session(WA, 1);
    e.bind(&e.intent(WA, 1, "web", sa)).expect("A binds");
    let sb = e.session(WB, 2);
    let f = e.bind(&e.intent(WB, 2, "api", sb)).unwrap_err();
    assert_eq!(f, BindFault::NoAccountServer { peer_uid: WB });
    assert_eq!(e.reads(WB), 0);
}
