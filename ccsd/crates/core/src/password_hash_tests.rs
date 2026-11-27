//! Argon2id hash release tests (ADR 0012, "The administrator's hash release").
//!
//! The password is a synthetic marker. The first test verifies the released
//! PHC string against the password core kept, with the bought `argon2`
//! crate's own verifier, and checks its cost and its fresh salt. The others
//! scan every file the store wrote, every audit record, every refusal reason
//! and every `Debug` output for the password and the hash. The defeat run
//! turns the policy check off and shows the peer whose rule does not name the
//! mode then gets a hash.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use argon2::password_hash::{PasswordHash, PasswordVerifier};
use argon2::{Argon2, Params};

use super::*;
use crate::audit::{AuditRecord, OUTCOME_DENIED_BASE};
use crate::policy::tests::policy;
use crate::policy::{Constraints, Rule, RuleKind, Selectors};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const OTHER: u32 = 1001;
const RESPONDER: u32 = 1;
const ADMIN: u32 = 2;
const PW: &[u8] = b"SYNTHETIC-FIRST-ADMIN-PASSWORD-3a9f17-do-not-leak";
const ADMIN_PATH: &str = "/melt/app/first-admin";
const TIER: u8 = 1;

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
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c
    }

    /// A store whose policy is `rules`, with the vault initialized and the
    /// first administrator's password imported for `APP` as a Tier 1 entry of
    /// the password-hash provider, as `ccsd-ctl vault import` imports it.
    fn stocked(&self, cfg: Config, rules: Vec<Rule>) -> Runtime {
        let rt = Runtime::bootstrap(cfg).unwrap();
        rt.apply_policy(ADMIN, &policy(rules).encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        let pw = Zeroizing::new(PW.to_vec());
        assert_eq!(
            rt.import_new_secret(ADMIN, APP, ADMIN_PATH, TIER, PASSWORD_HASH_PROVIDER, pw),
            Ok(1)
        );
        rt
    }
}

fn rule(id: &str, action: policy::Action, uid: u32, modes: Option<&[DeliveryMode]>) -> Rule {
    Rule {
        id: id.into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([action]),
            uids: BTreeSet::from([uid]),
            paths: BTreeSet::from([ADMIN_PATH.to_string()]),
            tiers: BTreeSet::from([0, TIER]),
        },
        constraints: Constraints {
            delivery_modes: modes.map(|m| m.iter().copied().collect()),
            ..Default::default()
        },
    }
}

/// The policy that lets `APP` have the hash of its first administrator's
/// password, and nothing else.
fn app_may_bootstrap() -> Vec<Rule> {
    vec![rule(
        "first-admin",
        policy::Action::Release,
        APP,
        Some(&[DeliveryMode::Argon2idHash]),
    )]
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

#[test]
fn the_released_hash_is_argon2id_at_the_release_cost_and_verifies_only_the_stored_password() {
    let e = env();
    let rt = e.stocked(e.cfg(), app_may_bootstrap());
    let got = rt.release_password_hash(APP, ADMIN_PATH).unwrap();
    assert_eq!((got.path.as_str(), got.version), (ADMIN_PATH, 1));
    let phc = got.expose().to_string();
    assert!(phc.starts_with("$argon2id$v=19$"), "{phc:?}");
    assert!(!contains(phc.as_bytes(), PW));
    let parsed = PasswordHash::new(&phc).unwrap();
    let params = Params::try_from(&parsed).unwrap();
    assert_eq!(
        (params.m_cost(), params.t_cost(), params.p_cost()),
        (HASH_MEMORY_KIB, HASH_PASSES, HASH_LANES)
    );
    // The bought crate's own verifier: the stored password matches, nothing
    // else does, and the hash itself is not a password.
    assert!(Argon2::default().verify_password(PW, &parsed).is_ok());
    assert!(Argon2::default()
        .verify_password(b"SYNTHETIC-another-password", &parsed)
        .is_err());
    assert!(Argon2::default()
        .verify_password(phc.as_bytes(), &parsed)
        .is_err());
    // Each release has a fresh salt.
    let again = rt.release_password_hash(APP, ADMIN_PATH).unwrap();
    assert_ne!(again.expose(), phc);
    // The release cost is at or above the OWASP floor melt-auth enforces
    // (19,456 KiB, 2 passes).
    const { assert!(HASH_MEMORY_KIB >= 19_456 && HASH_PASSES >= 2 && HASH_LANES >= 1) };
}

#[test]
fn only_the_owner_whose_rule_names_the_mode_gets_a_hash() {
    let e = env();
    // OTHER has a rule naming the mode, but the entry is held for APP.
    let mut rules = app_may_bootstrap();
    rules.push(rule(
        "other",
        policy::Action::Release,
        OTHER,
        Some(&[DeliveryMode::Argon2idHash]),
    ));
    let rt = e.stocked(e.cfg(), rules);
    let r = rt.release_password_hash(OTHER, ADMIN_PATH).unwrap_err();
    assert_eq!(r, Refusal::Vault(VaultFault::NoSuchSecret));
    assert_eq!(release_refusal_reason(&r), "unknown secret");
    let r = rt
        .release_password_hash(APP, "/melt/app/missing")
        .unwrap_err();
    assert_eq!(r, Refusal::Vault(VaultFault::NoSuchSecret));
    assert!(rt.release_password_hash(APP, ADMIN_PATH).is_ok());
}

#[test]
fn a_rule_that_does_not_name_the_mode_grants_nothing() {
    let cases: [(&str, policy::Action, Option<&[DeliveryMode]>); 5] = [
        // Unbounded delivery modes: explicit only, as for the verifier.
        ("unbounded", policy::Action::Release, None),
        (
            "socket-release",
            policy::Action::Release,
            Some(&[DeliveryMode::SocketRelease]),
        ),
        (
            "environment",
            policy::Action::Release,
            Some(&[DeliveryMode::Environment]),
        ),
        (
            "scram-verifier",
            policy::Action::Release,
            Some(&[DeliveryMode::ScramVerifier]),
        ),
        (
            "authorize",
            policy::Action::Authorize,
            Some(&[DeliveryMode::CcsdProxy, DeliveryMode::Argon2idHash]),
        ),
    ];
    for (id, action, modes) in cases {
        let e = env();
        let rt = e.stocked(e.cfg(), vec![rule(id, action, APP, modes)]);
        let r = rt.release_password_hash(APP, ADMIN_PATH).unwrap_err();
        assert!(
            matches!(r, Refusal::Policy(_)),
            "{id}: {r:?} should be a policy refusal"
        );
        let reason = release_refusal_reason(&r);
        assert!(reason.starts_with("unauthorized peer"), "{id}: {reason}");
    }
}

#[test]
fn defeat_run_without_the_policy_check_an_unbounded_rule_yields_a_hash() {
    let e = env();
    let mut cfg = e.cfg();
    cfg.defeat_hash_policy = true;
    // The same unbounded rule the test above refuses. Only the policy check
    // and its explicit opt-in stood between the peer and the hash.
    let rt = e.stocked(
        cfg,
        vec![rule("unbounded", policy::Action::Release, APP, None)],
    );
    let got = rt.release_password_hash(APP, ADMIN_PATH).unwrap();
    assert!(got.expose().starts_with("$argon2id$"));
}

#[test]
fn a_password_hash_entry_never_leaves_as_plaintext_or_a_verifier_and_a_denial_stops_it() {
    let e = env();
    // Even a configuration that names the reserved provider a Postgres one,
    // and a policy that grants every other release mode, get nothing.
    let mut cfg = e.cfg();
    cfg.pg_providers = BTreeSet::from([PASSWORD_HASH_PROVIDER.to_string()]);
    let rt = e.stocked(
        cfg,
        vec![rule(
            "everything",
            policy::Action::Release,
            APP,
            Some(&[
                DeliveryMode::SocketRelease,
                DeliveryMode::ScramVerifier,
                DeliveryMode::Argon2idHash,
            ]),
        )],
    );
    assert_eq!(
        rt.release_static_secret(APP, ADMIN_PATH).unwrap_err(),
        Refusal::Vault(VaultFault::NoSuchSecret)
    );
    assert_eq!(
        rt.release_scram_verifier(APP, ADMIN_PATH).unwrap_err(),
        Refusal::Vault(VaultFault::NoSuchSecret)
    );
    // A static secret at another path is not a password-hash entry.
    rt.store_static_secret(ADMIN, APP, "/melt/app/static", Zeroizing::new(PW.to_vec()))
        .unwrap();
    assert_eq!(
        rt.release_password_hash(APP, "/melt/app/static")
            .unwrap_err(),
        Refusal::Vault(VaultFault::NoSuchSecret)
    );
    // The hash still leaves, until a standing denial of the principal.
    assert!(rt.release_password_hash(APP, ADMIN_PATH).is_ok());
    rt.deny(RESPONDER, Scope::Principal(APP)).unwrap();
    assert_eq!(
        rt.release_password_hash(APP, ADMIN_PATH).unwrap_err(),
        Refusal::Denied
    );
}

#[test]
fn every_release_is_audited_by_name_digest_and_nothing_holds_the_password_or_hash() {
    let e = env();
    let rt = e.stocked(e.cfg(), app_may_bootstrap());
    let got = rt.release_password_hash(APP, ADMIN_PATH).unwrap();
    let phc = got.expose().to_string();
    assert!(!format!("{got:?}").contains("argon2"));
    assert!(!format!("{got:?}").contains("SYNTHETIC"));
    let refused = rt.release_password_hash(OTHER, ADMIN_PATH).unwrap_err();
    assert!(!release_refusal_reason(&refused).contains("SYNTHETIC"));
    drop(got);
    rt.verify_audit().unwrap();
    rt.shutdown_clean().unwrap();

    let records = audit_records(&e);
    let digest = secret_name_digest(ADMIN_PATH);
    let releases: Vec<&AuditRecord> = records
        .iter()
        .filter(|r| r.action == AuditAction::PasswordHashRelease as u8)
        .collect();
    assert_eq!(releases.len(), 2);
    assert_eq!(
        (
            releases[0].principal_uid,
            releases[0].outcome,
            releases[0].detail
        ),
        (APP, OUTCOME_ALLOWED, digest)
    );
    assert_eq!(releases[1].principal_uid, OTHER);
    assert!(releases[1].outcome > OUTCOME_DENIED_BASE);
    assert_eq!(releases[1].detail, digest);
    // A hash release is never recorded as a plaintext release.
    assert!(records
        .iter()
        .all(|r| r.action != AuditAction::SecretRelease as u8));
    // No file the store wrote, and no audit record, holds the password or the
    // hash.
    let hash_part = phc.rsplit('$').next().unwrap().to_string();
    for f in files(e.dir.path()) {
        let bytes = std::fs::read(&f).unwrap();
        assert!(!contains(&bytes, PW), "{} holds the password", f.display());
        assert!(
            !contains(&bytes, hash_part.as_bytes()),
            "{} holds the hash",
            f.display()
        );
    }
    for r in &records {
        let bytes = r.encode();
        assert!(!contains(&bytes, PW));
        assert!(!contains(&bytes, hash_part.as_bytes()));
    }
}

#[test]
fn release_password_hash_owes_the_record_of_a_replaced_seal_service() {
    let e = env();
    let rt = e.stocked(e.cfg(), app_may_bootstrap());
    crate::runtime::seal_refusal_fault::owes_its_refusal(&rt, APP, 1, || {
        rt.release_password_hash(APP, ADMIN_PATH).err()
    });
}
