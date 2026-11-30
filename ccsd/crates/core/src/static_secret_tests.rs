//! Static secret store and release tests (ADR 0012).
//!
//! The password is a synthetic marker. Tests scan every file the store wrote,
//! every audit record, every refusal reason, every `Debug` output and the
//! process environment for it. The defeat run turns the policy check off and
//! shows the unauthorized-peer case then leaks.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::audit::{AuditRecord, OUTCOME_ALLOWED_WEAK_PATH};
use crate::policy::tests::policy;
use crate::policy::{Constraints, Rule, RuleKind, Selectors};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const OTHER: u32 = 1001;
const RESPONDER: u32 = 1;
const ADMIN: u32 = 2;
const BROKER: u32 = 3000;
const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-5b2e91-do-not-leak";
const ROLE: &str = "/db/app/role";

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
    }
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN]);
        c.brokers = [(BROKER, STATIC_RELEASE_PROVIDER.to_string())]
            .into_iter()
            .collect();
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c
    }

    /// A store whose policy is `rules`, with the vault initialized and the
    /// password stored for `APP`.
    fn stocked(&self, cfg: Config, rules: Vec<Rule>) -> Runtime {
        let rt = Runtime::bootstrap(cfg).unwrap();
        rt.apply_policy(ADMIN, &policy(rules).encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        assert_eq!(rt.store_static_secret(ADMIN, APP, ROLE, pw()), Ok(1));
        rt
    }
}

fn pw() -> Zeroizing<Vec<u8>> {
    Zeroizing::new(PW.to_vec())
}

fn release_rule(id: &str, action: policy::Action, uid: u32, path: &str) -> Rule {
    Rule {
        id: id.into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([action]),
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

/// The policy that lets `APP` have exactly its role password.
fn app_may_release() -> Vec<Rule> {
    vec![release_rule("app-role", policy::Action::Release, APP, ROLE)]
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
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Every audit record in the journal, decoded.
fn audit_records(e: &Env) -> Vec<AuditRecord> {
    let mut out = Vec::new();
    crate::journal::replay_readonly(&e.dir.path().join("journal.log"), |_, a| {
        if let Some(sa) = a {
            out.push(AuditRecord::decode(&sa.bytes).unwrap());
        }
        Ok(())
    })
    .unwrap();
    out
}

fn of(records: &[AuditRecord], action: AuditAction) -> Vec<&AuditRecord> {
    records
        .iter()
        .filter(|r| r.action == action as u8)
        .collect()
}

#[test]
fn store_then_release_to_the_authorized_peer() {
    let e = env();
    let rt = e.stocked(e.cfg(), app_may_release());
    let got = rt.release_static_secret(APP, ROLE).unwrap();
    assert_eq!(got.expose(), PW);
    assert_eq!((got.path.as_str(), got.version), (ROLE, 1));
    // A new version replaces the old one, and the peer gets the new one.
    let next = Zeroizing::new(b"SYNTHETIC-DB-PASSWORD-rotated-77".to_vec());
    assert_eq!(rt.store_static_secret(ADMIN, APP, ROLE, next), Ok(2));
    let got = rt.release_static_secret(APP, ROLE).unwrap();
    assert_eq!(got.version, 2);
    assert_eq!(got.expose(), b"SYNTHETIC-DB-PASSWORD-rotated-77");
    // It survives a restart: encrypted at rest, opened again by the KEK.
    drop(got);
    rt.shutdown_clean().unwrap();
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(rt.release_static_secret(APP, ROLE).unwrap().version, 2);
}

#[test]
fn release_to_an_unauthorized_peer_is_refused_by_name() {
    let e = env();
    // APP owns the password, but policy allows it only a different path.
    let rules = vec![release_rule(
        "other-path",
        policy::Action::Release,
        APP,
        "/db/app/other",
    )];
    let rt = e.stocked(e.cfg(), rules);
    let r = rt.release_static_secret(APP, ROLE).unwrap_err();
    assert_eq!(r, Refusal::Policy(Denial::NoApplicableAllow));
    let reason = release_refusal_reason(&r);
    assert!(reason.starts_with("unauthorized peer"), "{reason}");
    assert!(!reason.contains("SYNTHETIC"));
}

#[test]
fn defeat_run_without_the_policy_check_the_unauthorized_peer_gets_the_password() {
    let e = env();
    let rules = vec![release_rule(
        "other-path",
        policy::Action::Release,
        APP,
        "/db/app/other",
    )];
    let mut cfg = e.cfg();
    cfg.defeat_release_policy = true;
    let rt = e.stocked(cfg, rules);
    // The same request as the test above. Only the policy check stood between
    // the peer and the value.
    let got = rt.release_static_secret(APP, ROLE).unwrap();
    assert_eq!(got.expose(), PW);
}

#[test]
fn a_name_in_the_request_is_not_authority() {
    let e = env();
    // Policy would let OTHER have the path, but the entry is held for APP.
    let mut rules = app_may_release();
    rules.push(release_rule("other", policy::Action::Release, OTHER, ROLE));
    let rt = e.stocked(e.cfg(), rules);
    let r = rt.release_static_secret(OTHER, ROLE).unwrap_err();
    assert_eq!(r, Refusal::Vault(VaultFault::NoSuchSecret));
    assert_eq!(release_refusal_reason(&r), "unknown secret");
    // A missing name gives the same answer.
    let r = rt
        .release_static_secret(APP, "/db/app/missing")
        .unwrap_err();
    assert_eq!(release_refusal_reason(&r), "unknown secret");
    // An `Authorize` rule for the exact path never grants a release.
    let e2 = env();
    let rt2 = e2.stocked(
        e2.cfg(),
        vec![release_rule("auth", policy::Action::Authorize, APP, ROLE)],
    );
    let r = rt2.release_static_secret(APP, ROLE).unwrap_err();
    assert_eq!(r, Refusal::Policy(Denial::NoApplicableAllow));
    // A `Release` rule that admits only proxy delivery does not either.
    let e3 = env();
    let mut rule = release_rule("proxy-only", policy::Action::Release, APP, ROLE);
    rule.constraints.delivery_modes = Some(BTreeSet::from([DeliveryMode::CcsdProxy]));
    let rt3 = e3.stocked(e3.cfg(), vec![rule]);
    let r = rt3.release_static_secret(APP, ROLE).unwrap_err();
    assert_eq!(r, Refusal::Policy(Denial::DeliveryMode));
    // An explicit deny wins over the allow.
    let e4 = env();
    let mut rules = app_may_release();
    let mut deny = release_rule("deny", policy::Action::Release, APP, "/db/**");
    deny.kind = RuleKind::Deny;
    deny.constraints = Constraints::default();
    rules.push(deny);
    let rt4 = e4.stocked(e4.cfg(), rules);
    let r = rt4.release_static_secret(APP, ROLE).unwrap_err();
    assert_eq!(r, Refusal::Policy(Denial::ExplicitDeny));
}

#[test]
fn only_an_administrator_stores_and_no_other_path_mixes_the_kinds() {
    let e = env();
    let rt = e.stocked(e.cfg(), app_may_release());
    assert_eq!(
        rt.store_static_secret(APP, APP, ROLE, pw()),
        Err(Refusal::Unauthorized)
    );
    // The generic import cannot create a releasable entry.
    assert_eq!(
        rt.import_secret(ADMIN, APP, "/db/app/x", 0, STATIC_RELEASE_PROVIDER, pw()),
        Err(Refusal::Vault(VaultFault::BadName))
    );
    // A broker's root is not releasable, and its path cannot be overwritten
    // by a static secret.
    rt.import_secret(ADMIN, APP, "/app/key", 0, "prov-a", pw())
        .unwrap();
    assert_eq!(
        rt.store_static_secret(ADMIN, APP, "/app/key", pw()),
        Err(Refusal::Vault(VaultFault::BadName))
    );
    let e2 = env();
    let rt2 = e2.stocked(
        e2.cfg(),
        vec![release_rule("k", policy::Action::Release, APP, "/app/key")],
    );
    rt2.import_secret(ADMIN, APP, "/app/key", 0, "prov-a", pw())
        .unwrap();
    assert_eq!(
        rt2.release_static_secret(APP, "/app/key").unwrap_err(),
        Refusal::Vault(VaultFault::NoSuchSecret)
    );
}

#[test]
fn a_denial_stops_release() {
    let e = env();
    let rt = e.stocked(e.cfg(), app_may_release());
    rt.deny(RESPONDER, Scope::Principal(APP)).unwrap();
    let r = rt.release_static_secret(APP, ROLE).unwrap_err();
    assert_eq!(r, Refusal::Denied);
    assert!(release_refusal_reason(&r).starts_with("denied"));
}

#[test]
fn every_store_and_release_is_audited_by_name_digest() {
    let e = env();
    let rt = e.stocked(e.cfg(), app_may_release());
    rt.release_static_secret(APP, ROLE).unwrap();
    rt.release_static_secret(OTHER, ROLE).unwrap_err();
    rt.release_static_secret(APP, "/db/app/missing")
        .unwrap_err();
    rt.store_static_secret(ADMIN, APP, ROLE, pw()).unwrap();
    rt.verify_audit().unwrap();
    rt.shutdown_clean().unwrap();
    let records = audit_records(&e);
    let digest = secret_name_digest(ROLE);
    let stores = of(&records, AuditAction::SecretStore);
    assert_eq!(stores.len(), 2);
    assert!(stores
        .iter()
        .all(|r| r.principal_uid == ADMIN && r.outcome == OUTCOME_ALLOWED && r.detail == digest));
    let releases = of(&records, AuditAction::SecretRelease);
    assert_eq!(releases.len(), 3);
    assert_eq!(
        (
            releases[0].principal_uid,
            releases[0].outcome,
            releases[0].detail
        ),
        (APP, OUTCOME_ALLOWED_WEAK_PATH, digest)
    );
    assert_eq!(releases[1].principal_uid, OTHER);
    assert!(releases[1].outcome > crate::audit::OUTCOME_DENIED_BASE);
    assert_eq!(releases[1].detail, digest);
    assert_eq!(releases[2].detail, secret_name_digest("/db/app/missing"));
    assert!(releases[2].outcome > crate::audit::OUTCOME_DENIED_BASE);
}

#[test]
fn the_password_never_reaches_a_file_audit_text_log_or_env() {
    let e = env();
    let rt = e.stocked(e.cfg(), app_may_release());
    let got = rt.release_static_secret(APP, ROLE).unwrap();
    assert_eq!(got.expose(), PW);
    // Debug output of everything a caller might log.
    assert!(!format!("{got:?}").contains("SYNTHETIC"));
    assert!(!format!("{rt:?}").contains("SYNTHETIC"));
    let info = rt.inspect_secret(ADMIN, ROLE).unwrap();
    assert!(!format!("{info:?}").contains("SYNTHETIC"));
    // Refusal reasons.
    for r in [
        rt.release_static_secret(OTHER, ROLE).unwrap_err(),
        rt.release_static_secret(APP, "/db/app/missing")
            .unwrap_err(),
    ] {
        assert!(!release_refusal_reason(&r).contains("SYNTHETIC"));
        assert!(!format!("{r:?}").contains("SYNTHETIC"));
    }
    // The environment.
    for (k, v) in std::env::vars_os() {
        assert!(!contains(k.as_encoded_bytes(), &PW[..16]));
        assert!(!contains(v.as_encoded_bytes(), &PW[..16]));
    }
    drop(got);
    rt.shutdown_clean().unwrap();
    // Audit records hold no value.
    for rec in audit_records(&e) {
        assert!(!contains(&rec.encode(), &PW[..16]));
    }
    // Journal, latch, vault and KEK: ciphertext only.
    let all = files(e.dir.path());
    assert!(all.len() >= 4, "journal, latch, vault, kek: {all:?}");
    for f in all {
        let bytes = std::fs::read(&f).unwrap();
        assert!(!contains(&bytes, b"SYNTHETIC-DB-PASSWORD"), "{f:?}");
        assert!(!contains(&bytes, &PW[..16]), "{f:?}");
    }
}

// ---- a team policy names the mode (ADR 0012 "Tier and exposure") ----------

/// The rule of [`app_may_release`] with `delivery_modes` left unbounded.
fn unbounded() -> Vec<Rule> {
    let mut rules = app_may_release();
    rules[0].constraints.delivery_modes = None;
    rules
}

/// A stocked store whose applied policy is then `Team`. `Team` takes a quorum
/// to apply, so the mode is set in the applied policy directly.
/// `tests/team_process.rs` takes the quorum route.
fn team(e: &Env, cfg: Config, rules: Vec<Rule>) -> Runtime {
    let rt = e.stocked(cfg, rules);
    rt.inner.lock().unwrap().policy.as_mut().unwrap().mode = policy::Mode::Team;
    rt
}

fn last_release(e: &Env) -> AuditRecord {
    audit_records(e)
        .into_iter()
        .rfind(|r| r.action == AuditAction::SecretRelease as u8)
        .unwrap()
}

/// The journal's release events. Core opens a value only after it commits one.
fn release_events(e: &Env) -> usize {
    let mut n = 0;
    crate::journal::replay_readonly(&e.dir.path().join("journal.log"), |event, _| {
        if matches!(event, Event::SecretReleased { .. }) {
            n += 1;
        }
        Ok(())
    })
    .unwrap();
    n
}

#[test]
fn a_team_policy_that_names_socket_release_releases_the_secret_as_a_weak_path() {
    let e = env();
    let rt = team(&e, e.cfg(), app_may_release());
    assert_eq!(rt.release_static_secret(APP, ROLE).unwrap().expose(), PW);
    let last = last_release(&e);
    assert_eq!(
        (last.principal_uid, last.outcome, last.detail),
        (APP, OUTCOME_ALLOWED_WEAK_PATH, secret_name_digest(ROLE))
    );
    assert_eq!(release_events(&e), 1);
}

#[test]
fn a_team_policy_with_unbounded_delivery_modes_releases_nothing() {
    let e = env();
    let rt = team(&e, e.cfg(), unbounded());
    let why = Refusal::Policy(Denial::DeliveryMode);
    let r = rt.release_static_secret(APP, ROLE).unwrap_err();
    assert_eq!(r, why);
    let reason = release_refusal_reason(&r);
    assert_eq!(reason, "unauthorized peer: policy DeliveryMode");
    assert!(!contains(reason.as_bytes(), PW));
    // The refusal is audited by the name digest, never as a release.
    let last = last_release(&e);
    assert_eq!(last.detail, secret_name_digest(ROLE));
    assert_ne!(last.outcome, OUTCOME_ALLOWED_WEAK_PATH);
    assert_eq!(last.outcome, refusal_code(&why));
    // No release was journaled, so no value was opened.
    assert_eq!(release_events(&e), 0);
}

#[test]
fn defeat_run_without_the_explicit_mode_check_an_unbounded_team_rule_gets_the_plaintext() {
    let e = env();
    let mut cfg = e.cfg();
    cfg.defeat_release_explicit_mode = true;
    let rt = team(&e, cfg, unbounded());
    // The same store and request as the test above. Only the explicit-mode
    // check stood between the peer and the value.
    assert_eq!(rt.release_static_secret(APP, ROLE).unwrap().expose(), PW);
}

/// An unbounded `Allow` rule beside a `Constrain` rule that names
/// `socket-release`, so only the effective constraints name it.
fn named_by_a_constrain_rule_only() -> Vec<Rule> {
    let mut narrow = release_rule("narrow", policy::Action::Release, APP, ROLE);
    narrow.kind = RuleKind::Constrain;
    let mut rules = unbounded();
    rules.push(narrow);
    rules
}

#[test]
fn a_team_constrain_rule_naming_socket_release_grants_nothing() {
    let e = env();
    let rt = team(&e, e.cfg(), named_by_a_constrain_rule_only());
    let why = Refusal::Policy(Denial::DeliveryMode);
    assert_eq!(rt.release_static_secret(APP, ROLE).unwrap_err(), why);
    let last = last_release(&e);
    assert_eq!(
        (last.outcome, last.detail),
        (refusal_code(&why), secret_name_digest(ROLE))
    );
    assert_eq!(release_events(&e), 0);
}

#[test]
fn defeat_run_without_the_explicit_mode_check_a_team_constrain_rule_yields_the_plaintext() {
    let e = env();
    let mut cfg = e.cfg();
    cfg.defeat_release_explicit_mode = true;
    let rt = team(&e, cfg, named_by_a_constrain_rule_only());
    // The same store and request as the test above.
    assert_eq!(rt.release_static_secret(APP, ROLE).unwrap().expose(), PW);
}

#[test]
fn a_development_policy_still_releases_on_an_unbounded_rule() {
    let e = env();
    let rt = e.stocked(e.cfg(), unbounded());
    assert_eq!(rt.release_static_secret(APP, ROLE).unwrap().expose(), PW);
    assert_eq!(last_release(&e).outcome, OUTCOME_ALLOWED_WEAK_PATH);
}

// ---- explicit fallback (M2: strong mode fails closed, the weak path is named) --

/// The strong-mode policy: `APP` may use the secret only through the proxy.
fn strong_only() -> Vec<Rule> {
    vec![Rule {
        id: "app-strong".into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([policy::Action::Authorize]),
            uids: BTreeSet::from([APP]),
            paths: BTreeSet::from([ROLE.to_string()]),
            tiers: BTreeSet::from([0]),
        },
        constraints: Constraints {
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    }]
}

fn weak_outcomes(e: &Env) -> usize {
    audit_records(e)
        .iter()
        .filter(|r| r.outcome == OUTCOME_ALLOWED_WEAK_PATH)
        .count()
}

#[test]
fn strong_mode_with_the_proxy_missing_never_falls_back_to_the_value() {
    let e = env();
    let rt = e.stocked(e.cfg(), strong_only());
    // No proxy or broker runs. The workload's only other route is the weak
    // release, and strong-mode policy does not allow it.
    let r = rt.release_static_secret(APP, ROLE).unwrap_err();
    assert_eq!(r, Refusal::Policy(Denial::NoApplicableAllow));
    // The workload is not a broker, so it cannot ask for the value as one.
    let asked = rt.release_to_broker(
        APP,
        [0; 16],
        crate::runtime::BrokerRequest {
            path: ROLE.into(),
            destination: None,
            scopes: BTreeSet::new(),
        },
        crate::runtime::Liveness {
            incarnation_id: [0; 16],
            observed_at: e.time.load(Ordering::SeqCst),
        },
    );
    assert!(asked.is_err());
    // The refusal is audited, is not a weak-path record, and the value is on
    // no disk in the clear.
    assert_eq!(weak_outcomes(&e), 0);
    let last = audit_records(&e)
        .into_iter()
        .rfind(|r| r.action == AuditAction::SecretRelease as u8)
        .unwrap();
    assert_ne!(last.outcome, OUTCOME_ALLOWED_WEAK_PATH);
    for f in files(e.dir.path()) {
        assert!(!contains(&std::fs::read(f).unwrap(), PW));
    }
}

#[test]
fn the_weak_fallback_is_a_separate_explicit_policy_and_is_audited_as_weak() {
    let e = env();
    let rt = e.stocked(e.cfg(), strong_only());
    assert!(rt.release_static_secret(APP, ROLE).is_err());
    assert_eq!(weak_outcomes(&e), 0);
    // Choosing the fallback takes a new policy that names the release action
    // and the socket-release delivery mode.
    let mut p = policy(app_may_release());
    p.policy_epoch = 2;
    rt.apply_policy(ADMIN, &p.encode()).unwrap();
    let got = rt.release_static_secret(APP, ROLE).unwrap();
    assert_eq!(got.expose(), PW);
    assert_eq!(weak_outcomes(&e), 1, "exactly one weak-path record");
    let rec = audit_records(&e)
        .into_iter()
        .find(|r| r.outcome == OUTCOME_ALLOWED_WEAK_PATH)
        .unwrap();
    assert_eq!(rec.action, AuditAction::SecretRelease as u8);
    assert_eq!(rec.detail, secret_name_digest(ROLE));
}

#[test]
fn defeat_run_without_the_policy_check_strong_mode_silently_falls_back() {
    let e = env();
    let mut cfg = e.cfg();
    cfg.defeat_release_policy = true;
    let rt = e.stocked(cfg, strong_only());
    // The same request that the strong-mode test refuses.
    assert_eq!(rt.release_static_secret(APP, ROLE).unwrap().expose(), PW);
}

#[test]
fn release_static_secret_owes_the_record_of_a_replaced_seal_service() {
    let e = env();
    let rt = e.stocked(e.cfg(), app_may_release());
    // The release's own record is written, and the refusal's is not.
    crate::runtime::seal_refusal_fault::owes_its_refusal(&rt, APP, 1, || {
        rt.release_static_secret(APP, ROLE).err()
    });
}
