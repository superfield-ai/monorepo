//! Provider wire tests (ADR 0002, types 76 to 85) against a FIXTURE PROVIDER.
//!
//! Honest scope: the real daemon serves the real runtime on a Unix socket and
//! the broker side is [`ProviderClient`], but the provider is a deterministic
//! in-process fixture. No real provider, network or credential is used. The
//! test process has one UID, so it is the broker, the principal and the
//! responder at once. Another peer is shown by a runtime that does not list
//! this UID as a broker. Every token is a synthetic marker string.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ccsd_protocol as p;
use zeroize::Zeroizing;

use crate::daemon::{Config as DaemonConfig, Daemon};
use crate::policy::{Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors};
use crate::provider::{
    MintIntent, ProviderAdapter, ProviderCapabilities, ProviderError, ProviderGrant,
    RevocationMode, RevokeOutcome, ScopeAssurance,
};
use crate::provider_client::{display_lease, ProviderClient, WireIssue, WireMint};
use crate::runtime::{Clock, Config, Evidence, Runtime, SessionIds};

const STORE: [u8; 16] = [9; 16];
const ROOT: &[u8] = b"SYNTHETIC-PROVIDER-ROOT-wire-7d1e";

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn caps(revocation: RevocationMode) -> ProviderCapabilities {
    ProviderCapabilities {
        scopes: set(&["contents:read", "issues:read", "admin:org"]),
        min_lifetime_secs: 60,
        max_lifetime_secs: 3600,
        revocation,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode2 {
    Honest,
    BroaderScope,
    LongerExpiry(u64),
}

struct Token {
    secret: Vec<u8>,
    handle: Vec<u8>,
    revoked: bool,
}

/// A deterministic provider fixture. It names no vendor.
pub(crate) struct Fixture {
    time: Arc<AtomicU64>,
    caps: ProviderCapabilities,
    mode: Mutex<Mode2>,
    tokens: Mutex<Vec<Token>>,
}

impl Fixture {
    fn new(time: &Arc<AtomicU64>, revocation: RevocationMode) -> Arc<Fixture> {
        Arc::new(Fixture {
            time: Arc::clone(time),
            caps: caps(revocation),
            mode: Mutex::new(Mode2::Honest),
            tokens: Mutex::new(Vec::new()),
        })
    }
    fn usable(&self, i: usize) -> bool {
        !self.tokens.lock().unwrap()[i].revoked
    }
    fn secrets(&self) -> Vec<Vec<u8>> {
        self.tokens
            .lock()
            .unwrap()
            .iter()
            .flat_map(|t| [t.secret.clone(), t.handle.clone()])
            .collect()
    }
    fn handle_of(&self, digest: &[u8; 32]) -> Option<Zeroizing<Vec<u8>>> {
        self.tokens
            .lock()
            .unwrap()
            .iter()
            .find(|t| crate::provider::handle_digest(&t.handle) == *digest)
            .map(|t| Zeroizing::new(t.handle.clone()))
    }
}

impl ProviderAdapter for Fixture {
    fn capabilities(&self, _identity: &str) -> Option<ProviderCapabilities> {
        Some(self.caps.clone())
    }
    fn mint(&self, intent: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        let mode = *self.mode.lock().unwrap();
        let mut tokens = self.tokens.lock().unwrap();
        let n = tokens.len();
        let now = self.time.load(Ordering::SeqCst);
        let mut expires = now + intent.requested_upstream_secs;
        let mut scopes = intent.scopes.clone();
        match mode {
            Mode2::BroaderScope => scopes = self.caps.scopes.clone(),
            Mode2::LongerExpiry(x) => expires += x,
            Mode2::Honest => {}
        }
        let secret = format!("FIXTURE-PROVIDER-TOKEN-{n}-wire-3b9a").into_bytes();
        let handle = format!("FIXTURE-PROVIDER-HANDLE-{n}-wire-8c2d").into_bytes();
        tokens.push(Token {
            secret: secret.clone(),
            handle: handle.clone(),
            revoked: false,
        });
        Ok(ProviderGrant {
            secret: Zeroizing::new(secret),
            handle: Zeroizing::new(handle),
            granted_scopes: scopes,
            provider_expires_at: expires,
            scope_assurance: ScopeAssurance::Verified,
        })
    }
    fn revoke(&self, handle: &[u8], _op: &[u8; 16]) -> RevokeOutcome {
        if self.caps.revocation == RevocationMode::Unsupported {
            return RevokeOutcome::Unsupported;
        }
        for t in self.tokens.lock().unwrap().iter_mut() {
            if t.handle == handle {
                t.revoked = true;
                return RevokeOutcome::Confirmed;
            }
        }
        RevokeOutcome::Failed
    }
}

pub(crate) fn own_uid() -> u32 {
    let d = tempfile::tempdir().unwrap();
    std::fs::metadata(d.path()).unwrap().uid()
}

pub(crate) struct Env {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) socket: PathBuf,
    pub(crate) rt: Arc<Runtime>,
    pub(crate) time: Arc<AtomicU64>,
    pub(crate) session: [u8; 16],
}

pub(crate) fn start(
    revocation: RevocationMode,
    as_broker: bool,
    defeat_validator: bool,
    upstream_max_secs: u64,
) -> Env {
    let me = own_uid();
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("ccsd.sock");
    let store = dir.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let time = Arc::new(AtomicU64::new(1_000));
    let t = Arc::clone(&time);
    let clock: Clock = Arc::new(move || t.load(Ordering::SeqCst));
    let mut c = Config::new(&store, STORE);
    c.admins = BTreeSet::from([me]);
    c.responders = BTreeSet::from([me]);
    if as_broker {
        c.brokers = BTreeMap::from([(me, "prov-a".to_string())]);
    }
    c.providers = BTreeMap::from([("prov-a".to_string(), caps(revocation))]);
    c.clock = clock;
    c.defeat_provider_validator = defeat_validator;
    let rt = Arc::new(Runtime::bootstrap(c).unwrap());
    let policy = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Authorize]),
                uids: BTreeSet::from([me]),
                paths: BTreeSet::from(["/app/**".to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                max_upstream_lifetime_secs: Some(upstream_max_secs),
                scopes: Some(set(&["contents:read", "issues:read"])),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        }],
        sources: BTreeMap::new(),
    };
    rt.apply_policy(me, &policy.encode()).unwrap();
    rt.init_vault(me).unwrap();
    rt.import_secret(
        me,
        me,
        "/app/key",
        1,
        "prov-a",
        Zeroizing::new(ROOT.to_vec()),
    )
    .unwrap();
    let ids = SessionIds {
        service_id: [1; 16],
        incarnation_id: [101; 16],
        nonce: [51; 16],
        digest: [8; 32],
        job_deadline: None,
    };
    let req = crate::policy::Request {
        action: Action::Authorize,
        uid: me,
        path: "/app/key".into(),
        tier: 1,
        assurance: 1,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: Some(300),
        scopes: set(&["contents:read"]),
        destination: Some("api.example".into()),
        delivery_mode: DeliveryMode::CcsdProxy,
    };
    let session = rt.prepare_session(me, ids, req).unwrap();
    rt.bind_session(
        me,
        session,
        Evidence {
            incarnation_id: [101; 16],
            nonce: [51; 16],
            service_id: [1; 16],
            digest: [8; 32],
            observed_at: 1_000,
        },
    )
    .unwrap();
    let sock = socket.clone();
    let rt2 = Arc::clone(&rt);
    std::thread::spawn(move || {
        let tr = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tr.block_on(async move {
            let d = Daemon::bind(DaemonConfig {
                socket_path: sock,
                allowed_uids: BTreeSet::from([own_uid()]),
                frame_deadline: std::time::Duration::from_secs(5),
            })
            .unwrap()
            .with_runtime(rt2);
            let _ = d.run().await;
        });
    });
    let started = std::time::Instant::now();
    while !socket.exists() {
        assert!(started.elapsed().as_secs() < 5, "daemon did not bind");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Env {
        dir,
        socket,
        rt,
        time,
        session,
    }
}

fn mint(
    e: &Env,
    client: &ProviderClient,
    adapter: &Fixture,
    secs: u64,
) -> Result<WireIssue, crate::provider_client::WireError> {
    let scopes = set(&["contents:read"]);
    client.issue(
        adapter,
        WireMint {
            session_id: e.session,
            path: "/app/key",
            scopes: &scopes,
            destination: Some("api.example"),
            upstream_lifetime_secs: secs,
            incarnation_id: [101; 16],
            observed_at: e.time.load(Ordering::SeqCst),
        },
    )
}

/// Files under the store directory, as bytes, for the credential scan.
pub(crate) fn dir_bytes(e: &Env) -> Vec<u8> {
    let mut out = Vec::new();
    let mut stack = vec![e.dir.path().to_path_buf()];
    while let Some(d) = stack.pop() {
        for ent in std::fs::read_dir(d).unwrap().flatten() {
            let p = ent.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_none_or(|x| x != "sock") {
                out.extend(std::fs::read(p).unwrap_or_default());
            }
        }
    }
    out
}

fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn a_mint_over_the_socket_is_accepted_and_the_lease_shows_both_expiries() {
    let e = start(RevocationMode::Supported, true, false, 600);
    let fx = Fixture::new(&e.time, RevocationMode::Supported);
    let client = ProviderClient::new(&e.socket);
    let WireIssue::Accepted {
        credential,
        local_expires_at,
        provider_expires_at,
        ..
    } = mint(&e, &client, &fx, 300).unwrap()
    else {
        panic!("not accepted");
    };
    assert_eq!(provider_expires_at, 1_300, "the provider's own expiry");
    assert!(local_expires_at < provider_expires_at, "local ends first");
    assert_eq!(credential.provider_expires_at, 1_300);
    let leases = client.leases().unwrap();
    assert_eq!(leases.len(), 1);
    let l = &leases[0];
    assert_eq!(l.state, p::PROVIDER_LEASE_ACCEPTED);
    assert_eq!(l.provider_expires_at, 1_300);
    assert_eq!(l.local_expires_at, local_expires_at);
    assert!(!l.non_revocable_copy);
    let shown = display_lease(l);
    assert!(shown.contains("provider_expires_at=1300"), "{shown}");
    assert!(shown.contains("state=active"), "{shown}");
    // Neither the credential nor the handle is on the wire or on disk.
    let disk = dir_bytes(&e);
    for s in fx.secrets() {
        assert!(!has(&disk, &s), "a provider secret reached the store");
        assert!(!shown.contains(&String::from_utf8_lossy(&s).into_owned()));
    }
    assert!(!has(&disk, ROOT));
}

#[test]
fn a_report_broader_in_scope_or_longer_in_expiry_is_rejected_and_revoked_over_the_wire() {
    for mode in [Mode2::BroaderScope, Mode2::LongerExpiry(500)] {
        let e = start(RevocationMode::Supported, true, false, 600);
        let fx = Fixture::new(&e.time, RevocationMode::Supported);
        *fx.mode.lock().unwrap() = mode;
        let client = ProviderClient::new(&e.socket);
        match mint(&e, &client, &fx, 300).unwrap() {
            WireIssue::Rejected { revoke, .. } => {
                assert_eq!(revoke, Some(RevokeOutcome::Confirmed));
            }
            _ => panic!("a broader or longer grant must be rejected"),
        }
        assert!(!fx.usable(0), "the rejected token was revoked");
        let l = &client.leases().unwrap()[0];
        assert_eq!(l.state, p::PROVIDER_LEASE_REJECTED);
        assert_eq!(l.revoke, p::PROVIDER_LEASE_REVOKE_CONFIRMED);
    }
}

#[test]
fn defeat_run_without_the_validator_the_broader_grant_is_accepted() {
    let e = start(RevocationMode::Supported, true, true, 600);
    let fx = Fixture::new(&e.time, RevocationMode::Supported);
    *fx.mode.lock().unwrap() = Mode2::BroaderScope;
    let client = ProviderClient::new(&e.socket);
    assert!(
        matches!(
            mint(&e, &client, &fx, 300).unwrap(),
            WireIssue::Accepted { .. }
        ),
        "the unsafe variant accepts a broader grant"
    );
    assert!(fx.usable(0));
}

#[test]
fn a_peer_that_is_not_a_configured_broker_cannot_reserve_or_report() {
    let e = start(RevocationMode::Supported, false, false, 600);
    let fx = Fixture::new(&e.time, RevocationMode::Supported);
    let client = ProviderClient::new(&e.socket);
    assert!(matches!(
        mint(&e, &client, &fx, 300),
        Err(crate::provider_client::WireError::Refused(_))
    ));
    assert_eq!(fx.secrets().len(), 0, "nothing was minted");
    assert!(client.leases().unwrap().is_empty());
    assert!(client.carry_out_revocations(&*fx, &|_| None).is_err());
}

#[test]
fn a_requested_revoke_is_carried_out_by_the_broker_and_confirmed() {
    let e = start(RevocationMode::Supported, true, false, 600);
    let fx = Fixture::new(&e.time, RevocationMode::Supported);
    let client = ProviderClient::new(&e.socket);
    let WireIssue::Accepted { operation_id, .. } = mint(&e, &client, &fx, 300).unwrap() else {
        panic!()
    };
    client.request_revoke(operation_id).unwrap();
    assert_eq!(
        client.leases().unwrap()[0].revoke,
        p::PROVIDER_LEASE_REVOKE_ORDERED
    );
    assert!(fx.usable(0), "an order alone revokes nothing");
    let n = client
        .carry_out_revocations(&*fx, &|_| {
            fx.handle_of(&crate::provider::handle_digest(
                b"FIXTURE-PROVIDER-HANDLE-0-wire-8c2d",
            ))
        })
        .unwrap();
    assert_eq!(n, 1);
    assert!(!fx.usable(0), "the provider token is revoked");
    assert_eq!(
        client.leases().unwrap()[0].revoke,
        p::PROVIDER_LEASE_REVOKE_CONFIRMED
    );
    assert_eq!(client.carry_out_revocations(&*fx, &|_| None).unwrap(), 0);
}

#[test]
fn a_provider_that_cannot_revoke_shows_a_non_revocable_copy_and_never_confirms() {
    let e = start(RevocationMode::Unsupported, true, false, 600);
    let fx = Fixture::new(&e.time, RevocationMode::Unsupported);
    let client = ProviderClient::new(&e.socket);
    let WireIssue::Accepted { operation_id, .. } = mint(&e, &client, &fx, 300).unwrap() else {
        panic!()
    };
    client.request_revoke(operation_id).unwrap();
    let l = &client.leases().unwrap()[0];
    assert!(l.non_revocable_copy);
    assert_eq!(l.revoke, p::PROVIDER_LEASE_REVOKE_UNSUPPORTED);
    assert!(display_lease(l).contains("non_revocable_copy=true"));
    assert!(
        fx.usable(0),
        "a copy stays usable until the provider's expiry"
    );
    // A report of Confirmed is refused for such a provider.
    assert!(client
        .report_revoke(operation_id, RevokeOutcome::Confirmed)
        .is_err());
}

#[test]
fn unknown_wire_codes_are_refused_and_never_defaulted() {
    let e = start(RevocationMode::Supported, true, false, 600);
    let client = ProviderClient::new(&e.socket);
    let r = client.call(p::Message::ProviderMintComplete {
        operation_id: [1; 16],
        outcome: 9,
        granted_scopes: vec![],
        provider_expires_at: 0,
        handle_digest: [0; 32],
        scope_assurance: 0,
    });
    assert!(matches!(
        r,
        Err(crate::provider_client::WireError::Refused(_))
    ));
    let r = client.call(p::Message::ProviderRevokeReport {
        operation_id: [1; 16],
        outcome: 77,
    });
    assert!(matches!(
        r,
        Err(crate::provider_client::WireError::Refused(_))
    ));
    // A daemon-to-client message sent as a request is refused too.
    let r = client.call(p::Message::ProviderLeases { leases: vec![] });
    assert!(r.is_err());
}

#[test]
fn only_the_principal_the_broker_and_a_responder_may_see_or_revoke_a_lease() {
    let e = start(RevocationMode::Supported, true, false, 600);
    let fx = Fixture::new(&e.time, RevocationMode::Supported);
    let client = ProviderClient::new(&e.socket);
    let WireIssue::Accepted { operation_id, .. } = mint(&e, &client, &fx, 300).unwrap() else {
        panic!()
    };
    // Another UID, asked directly on the runtime: it sees nothing and cannot revoke.
    assert!(e.rt.provider_leases_for(424_242).unwrap().is_empty());
    assert!(e.rt.request_revoke(424_242, operation_id).is_err());
    assert_eq!(e.rt.provider_leases_for(own_uid()).unwrap().len(), 1);
}
