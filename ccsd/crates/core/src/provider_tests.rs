//! Provider adapter tests, against a LOCAL FAKE PROVIDER.
//!
//! Honest scope: no real provider, no network and no real credential is used
//! anywhere. The fake provider below is a deterministic in-process fixture
//! with switchable misbehavior. Passing here shows the contract, the
//! validator and the lifecycle behave against that fixture. It shows nothing
//! about GitHub, AWS or any live provider. Every token is a synthetic marker
//! string, and tests scan the files on disk for them.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use zeroize::Zeroizing;

use super::*;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, RuleKind};
use crate::provider::{InspectOutcome, InspectReport, MintReport, ProviderGrant, ScopeAssurance};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const OTHER: u32 = 1001;
const RESPONDER: u32 = 1;
const ADMIN: u32 = 2;
const BROKER: u32 = 3000;
const BROKER_NOREV: u32 = 3001;
const BROKER_NOCAPS: u32 = 3002;
const ROOT: &[u8] = b"SYNTHETIC-PROVIDER-ROOT-5e1c-do-not-leak";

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

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    defeat_validator: bool,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
        defeat_validator: false,
    }
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN]);
        c.brokers = [
            (BROKER, "prov-a".to_string()),
            (BROKER_NOREV, "prov-b".to_string()),
            (BROKER_NOCAPS, "prov-c".to_string()),
        ]
        .into_iter()
        .collect();
        c.providers = [
            ("prov-a".to_string(), caps(RevocationMode::Supported)),
            ("prov-b".to_string(), caps(RevocationMode::Unsupported)),
        ]
        .into_iter()
        .collect();
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c.defeat_provider_validator = self.defeat_validator;
        c
    }

    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }

    fn advance(&self, secs: u64) {
        self.time.fetch_add(secs, Ordering::SeqCst);
    }

    fn reopen(&self) -> Result<(Runtime, RecoveryReport), Refusal> {
        Runtime::open(self.cfg())
    }
}

/// Policy: `/app/**` for tier 1 may use the proxy, a one hour provider window
/// and two named scopes. `admin:org` is in the provider's capability but not
/// in policy.
fn std_policy(epoch: u64) -> Policy {
    let mut p = policy(vec![rule(
        "app",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            max_upstream_lifetime_secs: Some(600),
            scopes: Some(set(&["contents:read", "issues:read"])),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    )]);
    p.policy_epoch = epoch;
    p
}

fn stocked(e: &Env) -> Runtime {
    let rt = Runtime::bootstrap(e.cfg()).unwrap();
    rt.apply_policy(ADMIN, &std_policy(1).encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    let v = || Zeroizing::new(ROOT.to_vec());
    rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", v())
        .unwrap();
    rt.import_secret(ADMIN, APP, "/app/keyb", 1, "prov-b", v())
        .unwrap();
    rt.import_secret(ADMIN, OTHER, "/app/theirs", 1, "prov-a", v())
        .unwrap();
    rt
}

fn ids(n: u8) -> SessionIds {
    SessionIds {
        service_id: [n; 16],
        incarnation_id: [n + 100; 16],
        nonce: [n + 50; 16],
        digest: [n + 7; 32],
        job_deadline: None,
    }
}

fn live(e: &Env, n: u8) -> Liveness {
    Liveness {
        incarnation_id: [n + 100; 16],
        observed_at: e.now(),
    }
}

fn sess_req() -> policy::Request {
    let mut r = request();
    r.upstream_lifetime_secs = Some(300);
    r.scopes = set(&["contents:read"]);
    r.local_lifetime_secs = 60;
    r
}

fn session(e: &Env, rt: &Runtime, n: u8) -> [u8; 16] {
    let r = sess_req();
    let id = rt.prepare_session(APP, ids(n), r).unwrap();
    rt.bind_session(
        APP,
        id,
        Evidence {
            incarnation_id: [n + 100; 16],
            nonce: [n + 50; 16],
            service_id: [n; 16],
            digest: [n + 7; 32],
            observed_at: e.now(),
        },
    )
    .unwrap();
    id
}

fn mreq(path: &str, scopes: &[&str], secs: u64) -> MintRequest {
    MintRequest {
        path: path.into(),
        scopes: set(scopes),
        destination: Some("api.example".into()),
        upstream_lifetime_secs: secs,
    }
}

fn good(secs: u64) -> MintRequest {
    mreq("/app/key", &["contents:read"], secs)
}

// ---- the local fake provider -------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Honest,
    /// Grants every scope the identity has, not the one asked for.
    BroaderScope,
    /// Expires `extra` seconds later than asked.
    LongerExpiry(u64),
    UnverifiedScope,
    NoHandle,
    /// Refuses before issuing anything.
    Outage,
    /// Issues, then the answer is lost.
    Timeout,
    /// The request is lost before it creates anything.
    TimeoutBeforeCreate,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RevokeMode {
    Confirm,
    Pend,
    Fail,
}

struct Token {
    op: [u8; 16],
    secret: Vec<u8>,
    handle: Vec<u8>,
    expires: u64,
    revoked: bool,
}

struct Fake {
    time: Arc<AtomicU64>,
    caps: ProviderCapabilities,
    state: Mutex<FakeState>,
}

struct FakeState {
    mode: Mode,
    revoke: RevokeMode,
    tokens: Vec<Token>,
    mints: u32,
}

impl Fake {
    fn new(e: &Env, revocation: RevocationMode) -> Fake {
        Fake {
            time: Arc::clone(&e.time),
            caps: caps(revocation),
            state: Mutex::new(FakeState {
                mode: Mode::Honest,
                revoke: RevokeMode::Confirm,
                tokens: Vec::new(),
                mints: 0,
            }),
        }
    }

    fn mode(&self, m: Mode) {
        self.state.lock().unwrap().mode = m;
    }

    fn revoke_mode(&self, m: RevokeMode) {
        self.state.lock().unwrap().revoke = m;
    }

    fn mints(&self) -> u32 {
        self.state.lock().unwrap().mints
    }

    /// Whether the fixture would still honor this secret.
    fn usable(&self, secret: &[u8]) -> bool {
        let now = self.time.load(Ordering::SeqCst);
        self.state
            .lock()
            .unwrap()
            .tokens
            .iter()
            .any(|t| t.secret == secret && !t.revoked && now < t.expires)
    }

    fn all_tokens(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.state
            .lock()
            .unwrap()
            .tokens
            .iter()
            .map(|t| (t.secret.clone(), t.handle.clone()))
            .collect()
    }
}

impl ProviderAdapter for Fake {
    fn capabilities(&self, _identity: &str) -> Option<ProviderCapabilities> {
        Some(self.caps.clone())
    }

    fn mint(&self, intent: &MintIntent) -> Result<ProviderGrant, ProviderError> {
        let mut st = self.state.lock().unwrap();
        st.mints += 1;
        if st.mode == Mode::Outage {
            return Err(ProviderError::NotIssued);
        }
        if st.mode == Mode::TimeoutBeforeCreate {
            return Err(ProviderError::Ambiguous);
        }
        let n = st.tokens.len();
        let now = self.time.load(Ordering::SeqCst);
        let mut expires = now + intent.requested_upstream_secs;
        let mut scopes = intent.scopes.clone();
        match st.mode {
            Mode::BroaderScope => scopes = self.caps.scopes.clone(),
            Mode::LongerExpiry(x) => expires += x,
            _ => {}
        }
        let secret = format!("FAKE-PROVIDER-TOKEN-{n}-SYNTHETIC-9d2b").into_bytes();
        let handle = if st.mode == Mode::NoHandle {
            Vec::new()
        } else {
            format!("FAKE-PROVIDER-HANDLE-{n}-SYNTHETIC-4c7e").into_bytes()
        };
        st.tokens.push(Token {
            op: intent.operation_id,
            secret: secret.clone(),
            handle: handle.clone(),
            expires,
            revoked: false,
        });
        if st.mode == Mode::Timeout {
            return Err(ProviderError::Ambiguous);
        }
        Ok(ProviderGrant {
            secret: Zeroizing::new(secret),
            handle: Zeroizing::new(handle),
            granted_scopes: scopes,
            provider_expires_at: expires,
            scope_assurance: if st.mode == Mode::UnverifiedScope {
                ScopeAssurance::Unverified
            } else {
                ScopeAssurance::Verified
            },
        })
    }

    fn inspect(&self, operation_id: &[u8; 16]) -> InspectOutcome {
        let st = self.state.lock().unwrap();
        match st.tokens.iter().find(|t| &t.op == operation_id) {
            Some(t) => InspectOutcome::Issued {
                handle: Zeroizing::new(t.handle.clone()),
                provider_expires_at: t.expires,
            },
            None => InspectOutcome::NotIssued,
        }
    }

    fn revoke(&self, handle: &[u8], _operation_id: &[u8; 16]) -> RevokeOutcome {
        let mut st = self.state.lock().unwrap();
        if self.caps.revocation == RevocationMode::Unsupported {
            return RevokeOutcome::Unsupported;
        }
        match st.revoke {
            RevokeMode::Fail => RevokeOutcome::Failed,
            RevokeMode::Pend => RevokeOutcome::Pending,
            RevokeMode::Confirm => {
                for t in st.tokens.iter_mut().filter(|t| t.handle == handle) {
                    t.revoked = true;
                }
                RevokeOutcome::Confirmed
            }
        }
    }
}

fn issue(
    e: &Env,
    rt: &Runtime,
    fake: &Fake,
    id: [u8; 16],
    n: u8,
    req: MintRequest,
) -> Result<IssuedCredential, IssueError> {
    issue_with_adapter(rt, fake, BROKER, id, req, live(e, n))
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

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

fn assert_no_marker_on_disk(e: &Env, fake: &Fake) {
    for f in files(e.dir.path()) {
        let bytes = std::fs::read(&f).unwrap();
        for (secret, handle) in fake.all_tokens() {
            assert!(!contains(&bytes, &secret), "token in {f:?}");
            assert!(!contains(&bytes, &handle), "handle in {f:?}");
        }
        assert!(
            !contains(&bytes, b"FAKE-PROVIDER-"),
            "provider marker in {f:?}"
        );
    }
}

fn revoked_by(rt: &Runtime, status: ProviderStatus, id: [u8; 16]) -> bool {
    rt.denial_report()
        .unwrap()
        .iter()
        .any(|d| d.session_id == id && d.provider == status)
}

// ---- issuance, scope, expiry -------------------------------------------------

#[test]
fn issue_use_and_audit_with_separate_local_and_provider_expiry() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    let id = session(&e, &rt, 1);
    let before = rt.verify_audit().unwrap();
    let cred = issue(&e, &rt, &fake, id, 1, good(300)).unwrap();
    // Local authority ends with the session, the provider window is longer.
    assert_eq!(cred.local_expires_at, e.now() + 60);
    assert_eq!(cred.provider_expires_at, e.now() + 300);
    assert_eq!(cred.granted_scopes, set(&["contents:read"]));
    assert!(fake.usable(cred.expose_secret()));
    // The session is used through core's normal path.
    assert!(rt.authorize_use(APP, id, live(&e, 1)).is_ok());
    // Two signed records: the intent and the outcome. The chain verifies.
    assert_eq!(rt.verify_audit().unwrap(), before + 3);
    let l = rt.provider_leases().unwrap();
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].state, LeaseState::Accepted);
    assert_eq!(l[0].provider_expires_at, Some(e.now() + 300));
    assert!(!l[0].non_revocable_copy);
    // Nothing secret reached any file or any Debug output.
    assert_no_marker_on_disk(&e, &fake);
    let dbg = format!("{cred:?} {l:?} {:?}", rt);
    assert!(!dbg.contains("FAKE-PROVIDER-") && !dbg.contains("SYNTHETIC-PROVIDER-ROOT"));
}

#[test]
fn the_root_is_never_opened_or_exported_by_a_mint() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    let id = session(&e, &rt, 1);
    let cred = issue(&e, &rt, &fake, id, 1, good(300)).unwrap();
    assert_ne!(cred.expose_secret(), ROOT);
    let mut released = 0;
    crate::journal::replay_readonly(&e.dir.path().join("journal.log"), |ev, _| {
        if matches!(ev, Event::SecretReleased { .. }) {
            released += 1;
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(released, 0, "a mint must not release the root");
    assert_no_marker_on_disk(&e, &fake);
}

#[test]
fn excessive_scope_ttl_and_shape_are_refused_before_the_provider_is_called() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    let id = session(&e, &rt, 1);
    let refused = |req: MintRequest| match issue(&e, &rt, &fake, id, 1, req) {
        Err(IssueError::Refused(r)) => r,
        other => panic!("expected a refusal, got {other:?}"),
    };
    use ProviderFault as F;
    // In the provider's capability, outside policy.
    assert_eq!(
        refused(mreq("/app/key", &["admin:org"], 300)),
        Refusal::Policy(Denial::Scope)
    );
    assert_eq!(
        refused(mreq("/app/key", &["contents:read", "admin:org"], 300)),
        Refusal::Policy(Denial::Scope)
    );
    // Outside the provider's capability.
    assert_eq!(
        refused(mreq("/app/key", &["repo:delete"], 300)),
        Refusal::Provider(F::ScopeNotSupported)
    );
    // More than policy allows, and more than the provider allows. Never clamped.
    assert_eq!(
        refused(good(601)),
        Refusal::Policy(Denial::UpstreamLifetime)
    );
    assert_eq!(
        refused(good(3601)),
        Refusal::Provider(F::LifetimeNotSupported)
    );
    // Less than the provider's minimum is not raised.
    assert_eq!(
        refused(good(59)),
        Refusal::Provider(F::LifetimeNotSupported)
    );
    // Shape.
    assert_eq!(
        refused(mreq("/app/key", &[], 300)),
        Refusal::Provider(F::BadRequest)
    );
    assert_eq!(
        refused(mreq("/app/key", &["a b"], 300)),
        Refusal::Provider(F::BadRequest)
    );
    assert_eq!(refused(good(0)), Refusal::Provider(F::BadRequest));
    // A path outside policy.
    assert_eq!(
        refused(mreq("/other/key", &["contents:read"], 300)),
        Refusal::Vault(VaultFault::NoSuchSecret)
    );
    assert_eq!(fake.mints(), 0, "the provider must not be called");
    assert!(rt.provider_leases().unwrap().is_empty());
}

#[test]
fn a_window_beyond_the_local_session_needs_an_explicit_policy_bound() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    let mut p = std_policy(2);
    p.rules[0].constraints.max_upstream_lifetime_secs = None;
    rt.apply_policy(ADMIN, &p.encode()).unwrap();
    let id = session(&e, &rt, 2);
    match issue(&e, &rt, &fake, id, 2, good(300)) {
        Err(IssueError::Refused(Refusal::Provider(ProviderFault::ExposureNotExplicit))) => {}
        other => panic!("expected ExposureNotExplicit, got {other:?}"),
    }
    assert_eq!(fake.mints(), 0);
}

#[test]
fn another_principals_root_a_wrong_provider_and_unknown_brokers_are_refused() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    let id = session(&e, &rt, 1);
    // Another principal's root looks absent.
    let r = rt.begin_mint(
        BROKER,
        id,
        mreq("/app/theirs", &["contents:read"], 300),
        live(&e, 1),
    );
    assert_eq!(r.unwrap_err(), Refusal::Vault(VaultFault::NoSuchSecret));
    // The root belongs to prov-b, the broker serves prov-a.
    let r = rt.begin_mint(
        BROKER,
        id,
        mreq("/app/keyb", &["contents:read"], 300),
        live(&e, 1),
    );
    assert_eq!(r.unwrap_err(), Refusal::Unauthorized);
    // Not a broker at all.
    let r = rt.begin_mint(APP, id, good(300), live(&e, 1));
    assert_eq!(r.unwrap_err(), Refusal::Unauthorized);
    // A broker whose identity has no configured capability.
    let r = rt.begin_mint(BROKER_NOCAPS, id, good(300), live(&e, 1));
    assert_eq!(
        r.unwrap_err(),
        Refusal::Provider(ProviderFault::Unsupported)
    );
    // Unknown session.
    let r = rt.begin_mint(BROKER, [7; 16], good(300), live(&e, 1));
    assert_eq!(r.unwrap_err(), Refusal::UnknownSession);
    assert_eq!(fake.mints(), 0);
}

#[test]
fn session_state_gates_the_mint() {
    let e = env();
    let rt = stocked(&e);
    // Prepared, never bound.
    let unbound = rt.prepare_session(APP, ids(5), sess_req()).unwrap();
    assert_eq!(
        rt.begin_mint(BROKER, unbound, good(300), live(&e, 5))
            .unwrap_err(),
        Refusal::Replay
    );
    let id = session(&e, &rt, 1);
    // Stale liveness, wrong incarnation.
    e.advance(6);
    assert_eq!(
        rt.begin_mint(
            BROKER,
            id,
            good(300),
            Liveness {
                incarnation_id: [101; 16],
                observed_at: e.now() - 6
            }
        )
        .unwrap_err(),
        Refusal::StaleLiveness
    );
    assert_eq!(
        rt.begin_mint(
            BROKER,
            id,
            good(300),
            Liveness {
                incarnation_id: [1; 16],
                observed_at: e.now()
            }
        )
        .unwrap_err(),
        Refusal::IncarnationMismatch
    );
    // Expired.
    e.advance(60);
    assert_eq!(
        rt.begin_mint(BROKER, id, good(300), live(&e, 1))
            .unwrap_err(),
        Refusal::Expired
    );
    // Denied.
    let id2 = session(&e, &rt, 2);
    rt.deny(RESPONDER, Scope::Session(id2)).unwrap();
    assert_eq!(
        rt.begin_mint(BROKER, id2, good(300), live(&e, 2))
            .unwrap_err(),
        Refusal::Denied
    );
}

// ---- the response validator and its defeat run -------------------------------

#[test]
fn a_lying_provider_is_detected_and_its_credential_revoked() {
    let lies = [
        (Mode::BroaderScope, Violation::ScopeBroader),
        (Mode::LongerExpiry(1), Violation::ExpiryTooLong),
        (
            Mode::LongerExpiry(86_400),
            Violation::ExpiryBeyondCapability,
        ),
        (Mode::UnverifiedScope, Violation::ScopeUnverified),
        (Mode::NoHandle, Violation::NoHandle),
    ];
    for (mode, want) in lies {
        let e = env();
        let rt = stocked(&e);
        let fake = Fake::new(&e, RevocationMode::Supported);
        fake.mode(mode);
        let id = session(&e, &rt, 1);
        match issue(&e, &rt, &fake, id, 1, good(300)) {
            Err(IssueError::Rejected { violation, revoke }) => {
                assert_eq!(violation, want, "{mode:?}");
                if mode == Mode::NoHandle {
                    // Nothing to revoke with. The fixture cannot match it.
                    assert_eq!(revoke, None);
                } else {
                    assert_eq!(revoke, Some(RevokeOutcome::Confirmed), "{mode:?}");
                }
            }
            other => panic!("{mode:?}: expected a rejection, got {other:?}"),
        }
        // The unsafe token is not usable (revoked), except where no handle
        // existed: that residue is reported, not hidden.
        let l = rt.provider_leases().unwrap();
        assert_eq!(l[0].state, LeaseState::Rejected);
        assert_eq!(l[0].violation, Some(want));
        assert!(l[0].granted_scopes.is_empty());
        if mode != Mode::NoHandle {
            assert_eq!(l[0].revoke, RevokeState::Confirmed);
            let toks = fake.all_tokens();
            assert!(!fake.usable(&toks[0].0), "{mode:?}");
        }
        rt.verify_audit().unwrap();
        assert_no_marker_on_disk(&e, &fake);
    }
}

#[test]
fn a_failed_or_pending_revocation_of_a_rejected_grant_stays_visible_and_retried() {
    for (rm, want_outcome, want_state, want_status) in [
        (
            RevokeMode::Fail,
            RevokeOutcome::Failed,
            RevokeState::Failed,
            ProviderStatus::Failed,
        ),
        (
            RevokeMode::Pend,
            RevokeOutcome::Pending,
            RevokeState::Pending,
            ProviderStatus::Pending,
        ),
    ] {
        let e = env();
        let rt = stocked(&e);
        let fake = Fake::new(&e, RevocationMode::Supported);
        fake.mode(Mode::BroaderScope);
        fake.revoke_mode(rm);
        let id = session(&e, &rt, 1);
        match issue(&e, &rt, &fake, id, 1, good(300)) {
            Err(IssueError::Rejected { revoke, .. }) => assert_eq!(revoke, Some(want_outcome)),
            other => panic!("expected a rejection, got {other:?}"),
        }
        let toks = fake.all_tokens();
        // The unsafe token is still honored: the revocation did not happen.
        assert!(fake.usable(&toks[0].0));
        assert_eq!(rt.provider_leases().unwrap()[0].revoke, want_state);
        rt.deny(RESPONDER, Scope::Session(id)).unwrap();
        assert!(revoked_by(&rt, want_status, id));
        // A failure is listed for retry, a pending revocation is not.
        let listed = rt.pending_revocations(BROKER).unwrap().len();
        assert_eq!(listed, usize::from(rm == RevokeMode::Fail));
    }
}

#[test]
fn defeat_run_without_the_response_validator_unsafe_issuance_goes_through() {
    for mode in [Mode::BroaderScope, Mode::LongerExpiry(86_400)] {
        let mut e = env();
        e.defeat_validator = true;
        let rt = stocked(&e);
        let fake = Fake::new(&e, RevocationMode::Supported);
        fake.mode(mode);
        let id = session(&e, &rt, 1);
        // With the validator removed, the lie is accepted and recorded as good.
        let cred = issue(&e, &rt, &fake, id, 1, good(300)).expect("defeated validator accepts");
        match mode {
            Mode::BroaderScope => {
                assert!(cred.granted_scopes.contains("admin:org"));
            }
            _ => assert!(cred.provider_expires_at > e.now() + 3600),
        }
        assert!(fake.usable(cred.expose_secret()));
        assert_eq!(rt.provider_leases().unwrap()[0].state, LeaseState::Accepted);
    }
}

#[test]
fn a_hostile_report_cannot_smuggle_oversized_or_invalid_scopes() {
    let e = env();
    let rt = stocked(&e);
    let id = session(&e, &rt, 1);
    let intent = rt.begin_mint(BROKER, id, good(300), live(&e, 1)).unwrap();
    let mut granted = set(&["contents:read"]);
    granted.insert("line\nbreak".into());
    let v = rt
        .complete_mint(
            BROKER,
            intent.operation_id,
            MintResult::Minted(MintReport {
                granted_scopes: granted,
                provider_expires_at: e.now() + 300,
                handle_digest: crate::provider::handle_digest(b"h"),
                scope_assurance: ScopeAssurance::Verified,
            }),
        )
        .unwrap();
    assert!(matches!(
        v,
        MintVerdict::Rejected {
            violation: Violation::ScopeBroader,
            revoke_required: true
        }
    ));
    // The invalid text was not stored.
    assert!(rt.provider_leases().unwrap()[0].granted_scopes.is_empty());
    rt.verify_audit().unwrap();
}

#[test]
fn late_completion_and_a_session_that_ended_mid_mint_are_rejected() {
    let e = env();
    let rt = stocked(&e);
    let id = session(&e, &rt, 1);
    let intent = rt.begin_mint(BROKER, id, good(300), live(&e, 1)).unwrap();
    e.advance(11);
    let report = |e: &Env| {
        MintResult::Minted(MintReport {
            granted_scopes: set(&["contents:read"]),
            provider_expires_at: e.now() + 300,
            handle_digest: crate::provider::handle_digest(b"h1"),
            scope_assurance: ScopeAssurance::Verified,
        })
    };
    let v = rt
        .complete_mint(BROKER, intent.operation_id, report(&e))
        .unwrap();
    assert_eq!(
        v,
        MintVerdict::Rejected {
            violation: Violation::Late,
            revoke_required: true
        }
    );
    // Denied while the broker called the provider.
    let id2 = session(&e, &rt, 2);
    let i2 = rt.begin_mint(BROKER, id2, good(300), live(&e, 2)).unwrap();
    rt.deny(RESPONDER, Scope::Session(id2)).unwrap();
    let v = rt
        .complete_mint(BROKER, i2.operation_id, report(&e))
        .unwrap();
    assert_eq!(
        v,
        MintVerdict::Rejected {
            violation: Violation::SessionEnded,
            revoke_required: true
        }
    );
}

#[test]
fn completion_authority_and_replay() {
    let e = env();
    let rt = stocked(&e);
    let id = session(&e, &rt, 1);
    let intent = rt.begin_mint(BROKER, id, good(300), live(&e, 1)).unwrap();
    let op = intent.operation_id;
    assert_eq!(
        rt.complete_mint(BROKER_NOREV, op, MintResult::NotIssued)
            .unwrap_err(),
        Refusal::Provider(ProviderFault::UnknownOperation)
    );
    assert_eq!(
        rt.complete_mint(BROKER, [4; 16], MintResult::NotIssued)
            .unwrap_err(),
        Refusal::Provider(ProviderFault::UnknownOperation)
    );
    assert_eq!(
        rt.complete_mint(BROKER, op, MintResult::NotIssued),
        Ok(MintVerdict::NotIssued)
    );
    assert_eq!(
        rt.complete_mint(BROKER, op, MintResult::NotIssued)
            .unwrap_err(),
        Refusal::Replay
    );
}

// ---- outage and ambiguity ----------------------------------------------------

#[test]
fn provider_outage_issues_nothing_and_may_retry() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    fake.mode(Mode::Outage);
    let id = session(&e, &rt, 1);
    assert_eq!(
        issue(&e, &rt, &fake, id, 1, good(300)).unwrap_err(),
        IssueError::NotIssued
    );
    assert_eq!(
        rt.provider_leases().unwrap()[0].state,
        LeaseState::NotIssued
    );
    fake.mode(Mode::Honest);
    assert!(issue(&e, &rt, &fake, id, 1, good(300)).is_ok());
    // An outage leaves no provider status to claim.
    rt.deny(RESPONDER, Scope::Session(id)).unwrap();
    assert!(revoked_by(&rt, ProviderStatus::Pending, id));
}

#[test]
fn an_ambiguous_mint_blocks_blind_retry_until_its_exposure_ends() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    fake.mode(Mode::Timeout);
    let id = session(&e, &rt, 1);
    let err = issue(&e, &rt, &fake, id, 1, good(300)).unwrap_err();
    assert_eq!(
        err,
        IssueError::Unknown {
            exposure_until: e.now() + 300
        }
    );
    fake.mode(Mode::Honest);
    // The fixture really did issue a token nobody holds.
    assert_eq!(fake.all_tokens().len(), 1);
    assert_eq!(
        issue(&e, &rt, &fake, id, 1, good(300)).unwrap_err(),
        IssueError::Refused(Refusal::Provider(ProviderFault::UnknownOutcomePending))
    );
    assert_eq!(fake.mints(), 1, "no blind retry reached the provider");
    // Another session is not blocked by it.
    let id2 = session(&e, &rt, 2);
    assert!(issue(&e, &rt, &fake, id2, 2, good(300)).is_ok());
    // The unknown lease is never reported confirmed.
    rt.deny(RESPONDER, Scope::Session(id)).unwrap();
    assert!(revoked_by(&rt, ProviderStatus::Pending, id));
    // After the exposure window passes, it is reported as expired, not revoked.
    e.advance(301);
    assert!(revoked_by(&rt, ProviderStatus::Expired, id));
}

/// The id of the one lease an ambiguous mint left.
fn only_lease(rt: &Runtime) -> [u8; 16] {
    let l = rt.provider_leases().unwrap();
    assert_eq!(l.len(), 1);
    l[0].operation_id
}

#[test]
fn inspect_finds_the_lost_credential_orders_its_revocation_and_unblocks_the_session() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    fake.mode(Mode::Timeout);
    let id = session(&e, &rt, 1);
    assert!(matches!(
        issue(&e, &rt, &fake, id, 1, good(300)),
        Err(IssueError::Unknown { .. })
    ));
    fake.mode(Mode::Honest);
    let op = only_lease(&rt);
    let secret = fake.all_tokens()[0].0.clone();
    // Without inspect the token stays live and nobody holds it.
    assert!(fake.usable(&secret));
    assert!(rt.pending_revocations(BROKER).unwrap().is_empty());

    let found = fake.inspect(&op);
    let verdict = rt
        .record_inspect(BROKER, op, found.report().unwrap())
        .unwrap();
    assert_eq!(
        verdict,
        InspectVerdict::Revoke {
            exposure_until: e.now() + 300
        }
    );
    // Core tracks it by digest and expiry, still unknown, and orders the revoke.
    let l = &rt.provider_leases().unwrap()[0];
    assert_eq!(l.state, LeaseState::Unknown);
    assert_eq!(l.provider_expires_at, Some(e.now() + 300));
    let orders = rt.pending_revocations(BROKER).unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].operation_id, op);
    // The session stays blocked until the revocation is confirmed.
    assert_eq!(
        issue(&e, &rt, &fake, id, 1, good(300)).unwrap_err(),
        IssueError::Refused(Refusal::Provider(ProviderFault::UnknownOutcomePending))
    );
    let InspectOutcome::Issued { handle, .. } = found else {
        panic!("inspect must find the token")
    };
    assert_eq!(fake.revoke(&handle, &op), RevokeOutcome::Confirmed);
    rt.record_revoke(BROKER, op, RevokeOutcome::Confirmed)
        .unwrap();
    assert!(!fake.usable(&secret), "the found token is revoked");
    assert_eq!(
        rt.provider_leases().unwrap()[0].revoke,
        RevokeState::Confirmed
    );
    assert!(issue(&e, &rt, &fake, id, 1, good(300)).is_ok());
    rt.verify_audit().unwrap();
    // The record survives a crash: still tracked, revoke confirmed.
    drop(rt);
    let (rt, _) = e.reopen().unwrap();
    let l = rt
        .provider_leases()
        .unwrap()
        .into_iter()
        .find(|l| l.operation_id == op)
        .unwrap();
    assert_eq!(l.state, LeaseState::Unknown);
    assert_eq!(l.revoke, RevokeState::Confirmed);
    assert_eq!(l.provider_expires_at, Some(1_300));
    rt.verify_audit().unwrap();
    assert_no_marker_on_disk(&e, &fake);
}

#[test]
fn inspect_closes_the_exposure_when_the_provider_never_created_a_credential() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    fake.mode(Mode::TimeoutBeforeCreate);
    let id = session(&e, &rt, 1);
    assert!(matches!(
        issue(&e, &rt, &fake, id, 1, good(300)),
        Err(IssueError::Unknown { .. })
    ));
    fake.mode(Mode::Honest);
    let op = only_lease(&rt);
    // Blocked until inspect answers.
    assert!(issue(&e, &rt, &fake, id, 1, good(300)).is_err());
    let verdict = rt
        .record_inspect(BROKER, op, fake.inspect(&op).report().unwrap())
        .unwrap();
    assert_eq!(verdict, InspectVerdict::Closed);
    let l = &rt.provider_leases().unwrap()[0];
    assert_eq!(l.state, LeaseState::NotIssued);
    assert_eq!(l.provider_expires_at, None);
    assert!(issue(&e, &rt, &fake, id, 1, good(300)).is_ok());
    // Restart keeps the closed lease and replays cleanly.
    drop(rt);
    let (rt, _) = e.reopen().unwrap();
    assert_eq!(
        rt.provider_leases()
            .unwrap()
            .iter()
            .find(|l| l.operation_id == op)
            .unwrap()
            .state,
        LeaseState::NotIssued
    );
    rt.verify_audit().unwrap();
}

#[test]
fn an_inspect_that_learns_nothing_changes_nothing_and_the_exposure_runs_to_its_deadline() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    fake.mode(Mode::Timeout);
    let id = session(&e, &rt, 1);
    let _ = issue(&e, &rt, &fake, id, 1, good(300));
    let op = only_lease(&rt);
    // The adapter's answer for a failed inspect, and the default of an
    // adapter that cannot inspect, carry no report.
    assert!(InspectOutcome::Unknown.report().is_none());
    assert!(InspectOutcome::Unsupported.report().is_none());
    assert_eq!(
        rt.record_inspect(BROKER, op, InspectReport::Unknown),
        Ok(InspectVerdict::Unknown {
            exposure_until: e.now() + 300
        })
    );
    let l = &rt.provider_leases().unwrap()[0];
    assert_eq!(l.state, LeaseState::Unknown);
    assert_eq!(l.provider_expires_at, Some(e.now() + 300));
    fake.mode(Mode::Honest);
    assert!(issue(&e, &rt, &fake, id, 1, good(300)).is_err());
    rt.deny(RESPONDER, Scope::Session(id)).unwrap();
    assert!(revoked_by(&rt, ProviderStatus::Pending, id));
    e.advance(301);
    assert!(revoked_by(&rt, ProviderStatus::Expired, id));
}

#[test]
fn inspect_reports_are_authority_checked_replay_refused_and_never_overwrite_a_credential() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    fake.mode(Mode::Timeout);
    let id = session(&e, &rt, 1);
    let _ = issue(&e, &rt, &fake, id, 1, good(300));
    let op = only_lease(&rt);
    let found = fake.inspect(&op).report().unwrap();
    // Another broker, and an operation that does not exist.
    assert_eq!(
        rt.record_inspect(BROKER_NOREV, op, found),
        Err(Refusal::Provider(ProviderFault::UnknownOperation))
    );
    assert_eq!(
        rt.record_inspect(BROKER, [7; 16], found),
        Err(Refusal::Provider(ProviderFault::UnknownOperation))
    );
    // A claimed credential with no digest is malformed.
    assert_eq!(
        rt.record_inspect(
            BROKER,
            op,
            InspectReport::Issued {
                handle_digest: [0; 32],
                provider_expires_at: 2000
            }
        ),
        Err(Refusal::Provider(ProviderFault::BadRequest))
    );
    assert!(rt.record_inspect(BROKER, op, found).is_ok());
    // A second report cannot swap the handle or close a found credential.
    assert_eq!(rt.record_inspect(BROKER, op, found), Err(Refusal::Replay));
    assert_eq!(
        rt.record_inspect(BROKER, op, InspectReport::NotIssued),
        Err(Refusal::Replay)
    );
    // An accepted lease is not unknown, so inspect has nothing to settle.
    fake.mode(Mode::Honest);
    let id2 = session(&e, &rt, 2);
    let _cred = issue(&e, &rt, &fake, id2, 2, good(300)).unwrap();
    let accepted = rt
        .provider_leases()
        .unwrap()
        .into_iter()
        .find(|l| l.state == LeaseState::Accepted)
        .unwrap();
    assert_eq!(
        rt.record_inspect(BROKER, accepted.operation_id, InspectReport::NotIssued),
        Err(Refusal::Replay)
    );
    rt.verify_audit().unwrap();
}

#[test]
fn a_found_credential_at_a_provider_that_cannot_revoke_stays_unknown_and_labeled() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Unsupported);
    fake.mode(Mode::Timeout);
    let id = session(&e, &rt, 1);
    let _ = issue_with_adapter(
        &rt,
        &fake,
        BROKER_NOREV,
        id,
        mreq("/app/keyb", &["contents:read"], 300),
        live(&e, 1),
    );
    let op = only_lease(&rt);
    let verdict = rt
        .record_inspect(BROKER_NOREV, op, fake.inspect(&op).report().unwrap())
        .unwrap();
    assert_eq!(
        verdict,
        InspectVerdict::Unknown {
            exposure_until: e.now() + 300
        }
    );
    let l = &rt.provider_leases().unwrap()[0];
    assert!(l.non_revocable_copy);
    assert_eq!(l.provider_expires_at, Some(e.now() + 300));
    assert!(rt.pending_revocations(BROKER_NOREV).unwrap().is_empty());
}

#[test]
fn a_crash_between_intent_and_outcome_leaves_an_unknown_mint_after_restart() {
    let e = env();
    let rt = stocked(&e);
    let id = session(&e, &rt, 1);
    let intent = rt.begin_mint(BROKER, id, good(300), live(&e, 1)).unwrap();
    drop(rt); // crash
    let (rt, rep) = e.reopen().unwrap();
    assert!(rep.unclean_shutdown);
    let l = rt.provider_leases().unwrap();
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].operation_id, intent.operation_id);
    assert_eq!(l[0].state, LeaseState::Unknown);
    // The latest the credential could live: the deadline plus the window.
    assert_eq!(
        l[0].provider_expires_at,
        Some(intent.deadline + intent.requested_upstream_secs)
    );
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert!(revoked_by(&rt, ProviderStatus::Pending, id));
    rt.verify_audit().unwrap();
}

#[test]
fn a_restart_requires_reconcile_before_any_mint() {
    let e = env();
    let rt = stocked(&e);
    let _ = session(&e, &rt, 1);
    drop(rt);
    let (rt, _) = e.reopen().unwrap();
    assert_eq!(
        rt.begin_mint(BROKER, [1; 16], good(300), live(&e, 1))
            .unwrap_err(),
        Refusal::State(State::ReconcileRequired)
    );
}

#[test]
fn per_session_lease_count_is_bounded() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    fake.mode(Mode::Outage);
    let id = session(&e, &rt, 1);
    for _ in 0..crate::provider::MAX_LEASES_PER_SESSION {
        assert_eq!(
            issue(&e, &rt, &fake, id, 1, good(300)).unwrap_err(),
            IssueError::NotIssued
        );
    }
    assert_eq!(
        issue(&e, &rt, &fake, id, 1, good(300)).unwrap_err(),
        IssueError::Refused(Refusal::Provider(ProviderFault::TooManyLeases))
    );
}

// ---- revocation --------------------------------------------------------------

#[test]
fn local_denial_is_not_provider_revocation() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    let id = session(&e, &rt, 1);
    let cred = issue(&e, &rt, &fake, id, 1, good(300)).unwrap();
    rt.deny(RESPONDER, Scope::Session(id)).unwrap();
    // Core denies further use at once. The fixture still honors the copy.
    assert_eq!(
        rt.authorize_use(APP, id, live(&e, 1)).unwrap_err(),
        Refusal::Denied
    );
    assert!(fake.usable(cred.expose_secret()), "a copy stays valid");
    assert!(revoked_by(&rt, ProviderStatus::Pending, id));
    assert!(!revoked_by(&rt, ProviderStatus::Confirmed, id));
    // The broker is told to revoke, then does.
    let orders = rt.pending_revocations(BROKER).unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(
        orders[0].handle_digest,
        crate::provider::handle_digest(cred.handle())
    );
    let out = fake.revoke(cred.handle(), &orders[0].operation_id);
    assert_eq!(out, RevokeOutcome::Confirmed);
    rt.record_revoke(BROKER, orders[0].operation_id, out)
        .unwrap();
    assert!(revoked_by(&rt, ProviderStatus::Confirmed, id));
    assert!(!fake.usable(cred.expose_secret()));
    assert!(rt.pending_revocations(BROKER).unwrap().is_empty());
    // Terminal: no second report.
    assert_eq!(
        rt.record_revoke(BROKER, orders[0].operation_id, RevokeOutcome::Failed)
            .unwrap_err(),
        Refusal::Replay
    );
    rt.verify_audit().unwrap();
}

#[test]
fn revocation_failure_and_pending_are_reported_honestly() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    let id = session(&e, &rt, 1);
    let cred = issue(&e, &rt, &fake, id, 1, good(300)).unwrap();
    let op = cred.operation_id;
    // No order yet: a report is refused.
    assert_eq!(
        rt.record_revoke(BROKER, op, RevokeOutcome::Confirmed)
            .unwrap_err(),
        Refusal::Provider(ProviderFault::NotOrdered)
    );
    // The principal asks. A stranger gets the answer for a missing operation.
    assert_eq!(
        rt.request_revoke(OTHER, op).unwrap_err(),
        Refusal::Provider(ProviderFault::UnknownOperation)
    );
    rt.request_revoke(APP, op).unwrap();
    assert_eq!(rt.pending_revocations(BROKER).unwrap().len(), 1);
    // Wrong broker.
    assert_eq!(
        rt.record_revoke(BROKER_NOREV, op, RevokeOutcome::Confirmed)
            .unwrap_err(),
        Refusal::Provider(ProviderFault::UnknownOperation)
    );
    rt.record_revoke(BROKER, op, RevokeOutcome::Failed).unwrap();
    rt.deny(RESPONDER, Scope::Session(id)).unwrap();
    assert!(revoked_by(&rt, ProviderStatus::Failed, id));
    // A failure is retried: it is listed again.
    assert_eq!(rt.pending_revocations(BROKER).unwrap().len(), 1);
    rt.record_revoke(BROKER, op, RevokeOutcome::Pending)
        .unwrap();
    assert!(revoked_by(&rt, ProviderStatus::Pending, id));
    assert!(rt.pending_revocations(BROKER).unwrap().is_empty());
    // After the provider's own expiry, it is expired and nothing is owed.
    e.advance(301);
    assert!(revoked_by(&rt, ProviderStatus::Expired, id));
}

#[test]
fn unsupported_revocation_stays_labeled_and_never_confirms() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Unsupported);
    let id = session(&e, &rt, 1);
    let cred = issue_with_adapter(
        &rt,
        &fake,
        BROKER_NOREV,
        id,
        mreq("/app/keyb", &["contents:read"], 300),
        live(&e, 1),
    )
    .unwrap();
    let l = rt.provider_leases().unwrap();
    assert!(l[0].non_revocable_copy);
    rt.deny(RESPONDER, Scope::Session(id)).unwrap();
    assert!(revoked_by(&rt, ProviderStatus::Unsupported, id));
    // Nothing to order: the provider cannot revoke one credential.
    assert!(rt.pending_revocations(BROKER_NOREV).unwrap().is_empty());
    // A broker claiming confirmation is refused, and a request records the limit.
    rt.request_revoke(APP, cred.operation_id).unwrap();
    assert_eq!(
        rt.provider_leases().unwrap()[0].revoke,
        RevokeState::Unsupported
    );
    assert_eq!(
        rt.record_revoke(BROKER_NOREV, cred.operation_id, RevokeOutcome::Confirmed)
            .unwrap_err(),
        Refusal::Replay
    );
    // The copy is still honored by the fixture until its own expiry.
    assert!(fake.usable(cred.expose_secret()));
    e.advance(301);
    assert!(!fake.usable(cred.expose_secret()));
    // It expired by itself. That is not a revocation.
    assert!(revoked_by(&rt, ProviderStatus::Expired, id));
}

#[test]
fn a_broker_cannot_claim_confirmed_for_an_unsupported_identity() {
    let e = env();
    let rt = stocked(&e);
    let id = session(&e, &rt, 1);
    let intent = rt
        .begin_mint(
            BROKER_NOREV,
            id,
            mreq("/app/keyb", &["contents:read"], 300),
            live(&e, 1),
        )
        .unwrap();
    rt.complete_mint(
        BROKER_NOREV,
        intent.operation_id,
        MintResult::Minted(MintReport {
            granted_scopes: set(&["contents:read"]),
            provider_expires_at: e.now() + 300,
            handle_digest: crate::provider::handle_digest(b"x"),
            scope_assurance: ScopeAssurance::Verified,
        }),
    )
    .unwrap();
    rt.deny(RESPONDER, Scope::Session(id)).unwrap();
    assert_eq!(
        rt.record_revoke(BROKER_NOREV, intent.operation_id, RevokeOutcome::Confirmed)
            .unwrap_err(),
        Refusal::Provider(ProviderFault::RevocationUnsupported)
    );
    assert!(!revoked_by(&rt, ProviderStatus::Confirmed, id));
}

#[test]
fn leases_and_revocation_orders_survive_a_restart() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    let id = session(&e, &rt, 1);
    let cred = issue(&e, &rt, &fake, id, 1, good(300)).unwrap();
    drop(rt); // crash
    let (rt, rep) = e.reopen().unwrap();
    assert!(rep.invalidated.contains(&id));
    let l = rt.provider_leases().unwrap();
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].state, LeaseState::Accepted);
    // The invalidated session owes a revocation. Core knows only the digest.
    let orders = rt.pending_revocations(BROKER).unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(
        orders[0].handle_digest,
        crate::provider::handle_digest(cred.handle())
    );
    assert!(revoked_by(&rt, ProviderStatus::Pending, id));
    rt.record_revoke(BROKER, orders[0].operation_id, RevokeOutcome::Confirmed)
        .unwrap();
    assert!(revoked_by(&rt, ProviderStatus::Confirmed, id));
    rt.verify_audit().unwrap();
    assert_no_marker_on_disk(&e, &fake);
}

#[test]
fn a_clean_restart_keeps_the_lease_record() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    let id = session(&e, &rt, 1);
    issue(&e, &rt, &fake, id, 1, good(300)).unwrap();
    rt.shutdown_clean().unwrap();
    let (rt, _) = e.reopen().unwrap();
    let l = rt.provider_leases().unwrap();
    assert_eq!((l.len(), l[0].state), (1, LeaseState::Accepted));
    assert_eq!(l[0].granted_scopes, set(&["contents:read"]));
}

#[test]
fn a_failed_journal_write_records_nothing_and_stays_minting() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    let id = session(&e, &rt, 1);
    let intent = rt.begin_mint(BROKER, id, good(300), live(&e, 1)).unwrap();
    let grant = fake.mint(&intent).unwrap();
    rt.inner
        .lock()
        .unwrap()
        .journal
        .fail_appends
        .store(true, Ordering::SeqCst);
    let r = rt.complete_mint(
        BROKER,
        intent.operation_id,
        MintResult::Minted(grant.report()),
    );
    assert_eq!(r.unwrap_err(), Refusal::JournalFault);
    // And a begin with a broken journal issues no intent.
    assert_eq!(
        rt.begin_mint(BROKER, id, good(300), live(&e, 1))
            .unwrap_err(),
        Refusal::JournalFault
    );
    // Nothing is shown either until the journal writes again.
    assert_eq!(rt.provider_leases().unwrap_err(), Refusal::JournalFault);
    rt.journal_fail_appends().store(false, Ordering::SeqCst);
    // Still minting: nothing was claimed. A restart sees an unknown mint.
    let leases = rt.provider_leases().unwrap();
    assert_eq!((leases.len(), leases[0].state), (1, LeaseState::Minting));
}

// ---- workload session renewal keeps provider state apart ---------------------

#[test]
fn renewal_extends_only_the_local_session_and_expiry_leaves_the_provider_pending() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    let id = session(&e, &rt, 1);
    let cred = issue(&e, &rt, &fake, id, 1, good(300)).unwrap();
    let provider_deadline = cred.provider_expires_at;
    // A renewal moves the local deadline. The provider deadline stays.
    e.advance(20);
    let r = rt
        .renew_session(
            APP,
            id,
            Presence {
                incarnation_id: [101; 16],
                service_id: [1; 16],
                digest: [8; 32],
                observed_at: e.now(),
            },
        )
        .unwrap();
    assert_eq!(r.expires_at, e.now() + 60);
    assert_eq!(
        rt.provider_leases().unwrap()[0].provider_expires_at,
        Some(provider_deadline)
    );
    assert!(rt.pending_revocations(BROKER).unwrap().is_empty());
    // Without another renewal the local session ends. The copy lives on and
    // the provider status is Pending, not Confirmed.
    e.advance(60);
    let v = rt.session_view(APP, id).unwrap();
    assert_eq!(v.local, LocalState::Expired);
    assert_eq!(v.provider, ProviderStatus::Pending);
    assert!(fake.usable(cred.expose_secret()), "a copy stays valid");
    let orders = rt.pending_revocations(BROKER).unwrap();
    assert_eq!(orders.len(), 1);
    // Confirmation changes the provider side only.
    let out = fake.revoke(cred.handle(), &orders[0].operation_id);
    rt.record_revoke(BROKER, orders[0].operation_id, out)
        .unwrap();
    let v = rt.session_view(APP, id).unwrap();
    assert_eq!(v.local, LocalState::Expired);
    assert_eq!(v.provider, ProviderStatus::Confirmed);
    assert!(!fake.usable(cred.expose_secret()));
}

#[test]
fn a_denied_session_cannot_be_renewed_and_the_provider_stays_pending_until_confirmed() {
    let e = env();
    let rt = stocked(&e);
    let fake = Fake::new(&e, RevocationMode::Supported);
    let id = session(&e, &rt, 1);
    issue(&e, &rt, &fake, id, 1, good(300)).unwrap();
    rt.deny(RESPONDER, Scope::Session(id)).unwrap();
    e.advance(20);
    let p = Presence {
        incarnation_id: [101; 16],
        service_id: [1; 16],
        digest: [8; 32],
        observed_at: e.now(),
    };
    assert_eq!(rt.renew_session(APP, id, p), Err(Refusal::Denied));
    let v = rt.session_view(APP, id).unwrap();
    assert_eq!(
        (v.local, v.provider),
        (LocalState::Denied, ProviderStatus::Pending)
    );
}
