//! Environment delivery tests: the lower-security opt-in of runtime chapter 7
//! (owner decision, 6 November 2026).
//!
//! Honest scope: a fixture lifecycle source stands in for fastenv, as in the
//! binding tests. The fastenv half, which sets the variable at the barrier
//! release, is proven in `crates/fastenv/tests/credential_activation.rs`.
//! Developer-host evidence, advisory.
//!
//! The password is a synthetic marker. Tests scan every file the store wrote,
//! every audit record, every refusal and every `Debug` output for it. The
//! defeat run turns the policy check off and shows the workload without the
//! opt-in then receives the variable.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::*;
use crate::audit::{AuditRecord, OUTCOME_ALLOWED_WEAK_PATH};
use crate::binding::{
    BindFault, BindingIntent, Enrollment, IncarnationState, LifecycleSource, PreparedRecord,
    ReceiptSigner, Snapshot, SourceError, Watcher,
};
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, Rule, RuleKind, Selectors};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const ADMIN: u32 = 2;
const PEER: &str = "fastenv@/run/fastenv.sock";
const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-env-4c1d77-do-not-leak";
const ROLE: &str = "/db/app/role";
const VAR: &str = "DATABASE_PASSWORD";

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

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    rt: Runtime,
    source: Source,
    watcher: Watcher<Source>,
}

fn enrollment() -> Enrollment {
    Enrollment {
        domain: "dom".into(),
        audience: "fastenv-dom".into(),
        issuer_id: [7; 16],
        key_epoch: 3,
        pinned_peer: PEER.into(),
    }
}

/// A `Release` rule for `APP` and the role password, with `modes` as its
/// delivery-mode constraint.
fn release(id: &str, modes: Option<BTreeSet<DeliveryMode>>) -> Rule {
    Rule {
        id: id.into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([policy::Action::Release]),
            uids: BTreeSet::from([APP]),
            paths: BTreeSet::from([ROLE.to_string()]),
            tiers: BTreeSet::from([0]),
        },
        constraints: Constraints {
            delivery_modes: modes,
            ..Default::default()
        },
    }
}

fn opted_in() -> Rule {
    release("app-env", Some(BTreeSet::from([DeliveryMode::Environment])))
}

fn env_with(release_rules: Vec<Rule>, tweak: impl FnOnce(&mut Config)) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let time = Arc::new(AtomicU64::new(1_000));
    let t = Arc::clone(&time);
    let mut c = Config::new(dir.path(), STORE);
    c.admins = BTreeSet::from([ADMIN]);
    c.clock = Arc::new(move || t.load(Ordering::SeqCst));
    tweak(&mut c);
    let rt = Runtime::bootstrap(c).unwrap();
    // The session itself is an ordinary proxy session for the workload.
    let mut rules = vec![rule(
        "app",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    )];
    rules.extend(release_rules);
    rt.apply_policy(ADMIN, &policy(rules).encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    rt.store_static_secret(ADMIN, APP, ROLE, Zeroizing::new(PW.to_vec()))
        .unwrap();
    let source = Source {
        records: Arc::new(Mutex::new(BTreeMap::new())),
        now: Arc::clone(&time),
    };
    let t2 = Arc::clone(&time);
    let watcher = Watcher::new(
        source.clone(),
        enrollment(),
        ReceiptSigner::generate().unwrap(),
        Arc::new(move || t2.load(Ordering::SeqCst)),
        15,
    );
    Env {
        dir,
        time,
        rt,
        source,
        watcher,
    }
}

fn record(n: u8, now: u64) -> PreparedRecord {
    let inc = [n + 100; 16];
    PreparedRecord {
        boot_id: [5; 16],
        pid: 4242,
        start_time: 77,
        cgroup: format!("/fastenv/dom/inc-{}", crate::binding::uuid_text(&inc)),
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

impl Env {
    /// A prepared incarnation and an inactive session for it.
    fn prepared(&self, n: u8) -> [u8; 16] {
        let r = record(n, self.time.load(Ordering::SeqCst));
        self.source
            .records
            .lock()
            .unwrap()
            .insert(r.incarnation_id, r);
        let mut req = request();
        req.upstream_lifetime_secs = None;
        req.local_lifetime_secs = 60;
        self.rt
            .prepare_session(
                APP,
                SessionIds {
                    service_id: [n; 16],
                    incarnation_id: [n + 100; 16],
                    nonce: [n + 50; 16],
                    digest: [n + 7; 32],
                    job_deadline: None,
                },
                req,
            )
            .unwrap()
    }

    fn intent(&self, n: u8, id: [u8; 16]) -> BindingIntent {
        BindingIntent {
            uid: APP,
            session_id: id,
            domain: "dom".into(),
            deployment: "dep".into(),
            service_id: [n; 16],
            generation: 2,
            incarnation_id: [n + 100; 16],
            digest: [n + 7; 32],
            nonce: [n + 50; 16],
        }
    }

    fn bind_env(&self, n: u8) -> Result<(ActivationReceiptOf, EnvRelease), BindFault> {
        let id = self.prepared(n);
        self.watcher
            .bind_with_env(&self.rt, &self.intent(n, id), &[(VAR.into(), ROLE.into())])
    }

    fn audit(&self) -> Vec<AuditRecord> {
        let mut out = Vec::new();
        crate::journal::replay_readonly(&self.dir.path().join("journal.log"), |_, a| {
            if let Some(sa) = a {
                out.push(AuditRecord::decode(&sa.bytes).unwrap());
            }
            Ok(())
        })
        .unwrap();
        out
    }
}

type ActivationReceiptOf = crate::binding::ActivationReceipt;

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
    hay.windows(needle.len()).any(|w| w == needle)
}

fn releases(e: &Env) -> Vec<AuditRecord> {
    e.audit()
        .into_iter()
        .filter(|r| r.action == AuditAction::SecretRelease as u8)
        .collect()
}

/// The refusal a no-opt-in bind gives, from a policy whose release rules are
/// `rules`.
fn refused_with(rules: Vec<Rule>) -> Refusal {
    let e = env_with(rules, |_| {});
    match e.bind_env(1) {
        Err(BindFault::Runtime(r)) => r,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

// ---- the opt-in ----------------------------------------------------------------

#[test]
fn an_opted_in_workload_gets_its_variable_bound_to_its_own_incarnation() {
    let e = env_with(vec![opted_in()], |_| {});
    let (receipt, rel) = e.bind_env(1).unwrap();
    assert_eq!(rel.entries.len(), 1);
    let entry = &rel.entries[0];
    assert_eq!((entry.name.as_str(), entry.path.as_str()), (VAR, ROLE));
    assert_eq!(entry.expose(), PW);
    // Bound to exactly the incarnation and nonce the receipt names.
    assert_eq!(rel.incarnation_id, receipt.body.incarnation_id);
    assert_eq!(rel.nonce, receipt.body.nonce);
    assert_eq!(rel.incarnation_id, [101; 16]);
    // Audited as a weak-path release of that session, by name digest.
    let recs = releases(&e);
    let ok: Vec<_> = recs
        .iter()
        .filter(|r| r.outcome == OUTCOME_ALLOWED_WEAK_PATH)
        .collect();
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0].detail, secret_name_digest(ROLE));
    assert_eq!(ok[0].session_id, rel.session_id);
    assert!(e.rt.verify_audit().unwrap() > 0);
}

#[test]
fn a_workload_without_the_opt_in_gets_no_variable_and_no_receipt() {
    // No release rule for the environment at all.
    assert_eq!(
        refused_with(vec![]),
        Refusal::Policy(Denial::NoApplicableAllow)
    );
    // A socket-release rule does not opt in to the environment.
    assert_eq!(
        refused_with(vec![release(
            "socket",
            Some(BTreeSet::from([DeliveryMode::SocketRelease]))
        )]),
        Refusal::Policy(Denial::DeliveryMode)
    );
    // An unbounded rule does not opt in either: policy must name it.
    assert_eq!(
        refused_with(vec![release("unbounded", None)]),
        Refusal::Policy(Denial::DeliveryMode)
    );
    // A Constrain rule that drops the mode takes the opt-in away again.
    let both = release(
        "both",
        Some(BTreeSet::from([
            DeliveryMode::SocketRelease,
            DeliveryMode::Environment,
        ])),
    );
    let mut narrow = release(
        "narrow",
        Some(BTreeSet::from([DeliveryMode::SocketRelease])),
    );
    narrow.kind = RuleKind::Constrain;
    assert_eq!(
        refused_with(vec![both, narrow]),
        Refusal::Policy(Denial::DeliveryMode)
    );
}

#[test]
fn defeat_run_without_the_policy_check_the_workload_without_the_opt_in_gets_the_variable() {
    // The unbounded rule of the test above, with the policy check turned off.
    let e = env_with(vec![release("unbounded", None)], |c| {
        c.defeat_env_policy = true
    });
    let (_, rel) = e.bind_env(1).unwrap();
    assert_eq!(rel.entries[0].expose(), PW);
}

#[test]
fn only_a_session_bound_to_the_prepared_incarnation_releases() {
    let e = env_with(vec![opted_in()], |_| {});
    // Prepared, not bound: the session names no workload yet.
    let id = e.prepared(1);
    assert_eq!(
        e.rt.release_static_secret_env(APP, id, VAR, ROLE)
            .unwrap_err(),
        Refusal::Replay
    );
    // Another UID cannot use the session, and cannot name the secret.
    assert_eq!(
        e.rt.release_static_secret_env(APP + 1, id, VAR, ROLE)
            .unwrap_err(),
        Refusal::UnknownSession
    );
    // Once bound, an expired session releases nothing.
    let id2 = e.prepared(2);
    e.watcher.bind(&e.rt, &e.intent(2, id2)).unwrap();
    e.time.fetch_add(120, Ordering::SeqCst);
    assert_eq!(
        e.rt.release_static_secret_env(APP, id2, VAR, ROLE)
            .unwrap_err(),
        Refusal::Expired
    );
}

#[test]
fn a_name_the_loader_or_launcher_owns_and_a_missing_secret_are_refused() {
    let e = env_with(vec![opted_in()], |_| {});
    for (i, bad) in ["LD_PRELOAD", "PATH", "HOME", "lower", "1X", "", "A-B"]
        .into_iter()
        .enumerate()
    {
        let n = 10 + i as u8;
        let id = e.prepared(n);
        e.watcher.bind(&e.rt, &e.intent(n, id)).unwrap();
        assert_eq!(
            e.rt.release_static_secret_env(APP, id, bad, ROLE)
                .unwrap_err(),
            Refusal::Vault(VaultFault::BadName),
            "{bad}"
        );
    }
    let id = e.prepared(3);
    e.watcher.bind(&e.rt, &e.intent(3, id)).unwrap();
    assert_eq!(
        e.rt.release_static_secret_env(APP, id, VAR, "/db/app/missing")
            .unwrap_err(),
        Refusal::Vault(VaultFault::NoSuchSecret)
    );
    // The same variable twice in one bind is refused, never last-one-wins.
    let id = e.prepared(4);
    let twice = [
        (VAR.to_string(), ROLE.to_string()),
        (VAR.to_string(), ROLE.to_string()),
    ];
    assert!(matches!(
        e.watcher.bind_with_env(&e.rt, &e.intent(4, id), &twice),
        Err(BindFault::Runtime(Refusal::Vault(VaultFault::BadName)))
    ));
}

#[test]
fn every_release_and_refusal_is_audited_by_name_digest_and_no_record_or_file_holds_the_value() {
    let e = env_with(vec![opted_in()], |_| {});
    let (_, rel) = e.bind_env(1).unwrap();
    // A refusal too: a prepared session that is not bound.
    let id = e.prepared(2);
    let _ = e.rt.release_static_secret_env(APP, id, VAR, ROLE);
    let recs = releases(&e);
    assert!(recs.len() >= 2);
    for r in &recs {
        assert_eq!(r.detail, secret_name_digest(ROLE));
        assert!(!contains(&r.encode(), PW));
    }
    assert!(!format!("{rel:?}").contains("SYNTHETIC"));
    for f in files(e.dir.path()) {
        assert!(
            !contains(&std::fs::read(&f).unwrap(), PW),
            "{} holds the value",
            f.display()
        );
    }
    assert!(std::env::vars_os().all(|(_, v)| !contains(v.as_encoded_bytes(), PW)));
    assert!(!ENV_EXPOSURE.is_empty() && ENV_EXPOSURE.contains("lower security"));
}

// ---- development only, and the wire form (`ccsd-env-release-wire-message`) ------------

#[test]
fn a_policy_not_in_development_mode_never_releases_to_the_environment_and_names_why() {
    // ADR 0008: environment delivery of a static secret is development-only.
    // `Team` cannot be applied without quorum today, so the mode is set in the
    // applied policy directly: the check must hold for every mode that is not
    // `Development`, whatever path set it.
    let e = env_with(vec![opted_in()], |_| {});
    let id = e.prepared(1);
    e.watcher.bind(&e.rt, &e.intent(1, id)).unwrap();
    e.rt.inner.lock().unwrap().policy.as_mut().unwrap().mode = policy::Mode::Team;
    assert_eq!(
        e.rt.release_static_secret_env(APP, id, VAR, ROLE)
            .unwrap_err(),
        Refusal::DevelopmentOnly
    );
    // The refusal is audited by the same name digest, with no value.
    let recs = releases(&e);
    let last = recs.last().unwrap();
    assert_eq!(last.detail, secret_name_digest(ROLE));
    assert_ne!(last.outcome, OUTCOME_ALLOWED_WEAK_PATH);
    assert!(!contains(&last.encode(), PW));
    assert_eq!(Refusal::DevelopmentOnly.code(), 21);
}

#[test]
fn the_release_goes_on_the_wire_as_type_71_for_the_receipt_s_own_incarnation() {
    let e = env_with(vec![opted_in()], |_| {});
    let (receipt, rel) = e.bind_env(1).unwrap();
    let payload = rel.frame_payload(&receipt, [1; 16]);
    let frame = ccsd_protocol::Frame::decode_payload(&payload).unwrap();
    let ccsd_protocol::Message::ActivationReceiptEnv(w) = frame.message else {
        panic!("not type 71");
    };
    assert_eq!(w.receipt, receipt.to_wire());
    assert_eq!(w.incarnation_id, receipt.body.incarnation_id);
    assert_eq!(w.nonce, receipt.body.nonce);
    assert_eq!(w.entries.len(), 1);
    assert_eq!(w.entries[0].name, VAR);
    assert_eq!(w.entries[0].value.expose(), PW);
    assert!(!format!("{w:?}").contains("SYNTHETIC"));
}

#[test]
fn the_environment_release_owes_the_record_of_a_replaced_seal_service() {
    let e = env_with(vec![opted_in()], |_| {});
    // The session and the prepared record are in place, then the one
    // release by its variable.
    let (_, rel) = e.bind_env(1).unwrap();
    crate::runtime::seal_refusal_fault::owes_its_refusal(&e.rt, APP, 1, || {
        e.rt.release_static_secret_env(APP, rel.session_id, VAR, ROLE)
            .err()
    });
}
