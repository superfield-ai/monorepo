//! Custody tests: encrypted vault, broker release, tamper, rollback, restore.
//!
//! Every provider root here is a synthetic marker string. Tests scan the
//! files on disk for it, and the marker must never appear outside a broker
//! release. A crash is dropping the [`Runtime`] without `shutdown_clean`.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, RuleKind};
use crate::vault::VAULT_FILE;

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const OTHER: u32 = 1001;
const RESPONDER: u32 = 1;
const ADMIN: u32 = 2;
const BROKER: u32 = 3000;
const BROKER_B: u32 = 3001;
const ROOT: &[u8] = b"SYNTHETIC-PROVIDER-ROOT-7f3a9c-do-not-leak";
const ROOT2: &[u8] = b"SYNTHETIC-PROVIDER-ROOT-SECOND-VERSION-b81d";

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
        c.brokers = [
            (BROKER, "prov-a".to_string()),
            (BROKER_B, "prov-b".to_string()),
        ]
        .into_iter()
        .collect();
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c
    }

    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }

    fn advance(&self, secs: u64) {
        self.time.fetch_add(secs, Ordering::SeqCst);
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }

    /// A store with policy and an initialized vault.
    fn fresh(&self) -> Runtime {
        let rt = Runtime::bootstrap(self.cfg()).unwrap();
        rt.apply_policy(ADMIN, &std_policy(1).encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        rt
    }

    fn reopen(&self) -> Result<(Runtime, RecoveryReport), Refusal> {
        Runtime::open(self.cfg())
    }
}

fn std_policy(epoch: u64) -> Policy {
    let mut p = policy(vec![rule(
        "app",
        RuleKind::Allow,
        "/app/**",
        Constraints {
            max_local_lifetime_secs: Some(60),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    )]);
    p.policy_epoch = epoch;
    p
}

fn value(v: &[u8]) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(v.to_vec())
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

fn req() -> policy::Request {
    let mut r = request();
    r.upstream_lifetime_secs = None;
    r.local_lifetime_secs = 60;
    r
}

fn live(e: &Env, n: u8) -> Liveness {
    Liveness {
        incarnation_id: [n + 100; 16],
        observed_at: e.now(),
    }
}

fn active_as(e: &Env, rt: &Runtime, uid: u32, n: u8) -> [u8; 16] {
    let id = rt.prepare_session(uid, ids(n), req()).unwrap();
    rt.bind_session(
        uid,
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

fn active(e: &Env, rt: &Runtime, n: u8) -> [u8; 16] {
    active_as(e, rt, APP, n)
}

fn breq(path: &str) -> BrokerRequest {
    BrokerRequest {
        path: path.into(),
        destination: Some("api.example".into()),
        scopes: BTreeSet::new(),
    }
}

fn release(e: &Env, rt: &Runtime, id: [u8; 16], n: u8) -> Result<BrokerSecret, Refusal> {
    rt.release_to_broker(BROKER, id, breq("/app/key"), live(e, n))
}

/// A store holding `ROOT` at `/app/key` for `APP`, provider `prov-a`.
fn stocked(e: &Env) -> Runtime {
    let rt = e.fresh();
    assert_eq!(
        rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", value(ROOT)),
        Ok(1)
    );
    rt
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

fn vault_fault(r: Result<(Runtime, RecoveryReport), Refusal>) -> VaultFault {
    match r {
        Err(Refusal::Vault(f)) => f,
        Err(other) => panic!("expected a vault fault, got {other:?}"),
        Ok(_) => panic!("store started with a bad vault"),
    }
}

fn faults(rt: &Runtime) -> Arc<std::sync::atomic::AtomicBool> {
    Arc::clone(&rt.inner.lock().unwrap().journal.fail_appends)
}

// ---- import, restart, authorized use ---------------------------------------

#[test]
fn import_restart_sealed_and_unsealed_then_authorized_broker_use() {
    let e = env();
    let rt = stocked(&e);
    let id = active(&e, &rt, 1);
    let got = release(&e, &rt, id, 1).unwrap();
    assert_eq!(got.expose(), ROOT);
    assert_eq!((got.path.as_str(), got.version), ("/app/key", 1));
    // The value is good for no longer than the session.
    assert_eq!(got.expires_at, e.now() + 60);
    drop(got);

    // Clean restart: the vault reopens from ciphertext and the KEK file.
    rt.shutdown_clean().unwrap();
    let (rt, report) = e.reopen().unwrap();
    assert_eq!(report.state, State::Normal);
    let id2 = active(&e, &rt, 2);
    assert_eq!(release(&e, &rt, id2, 2).unwrap().expose(), ROOT);

    // Crash restart: no authority until a responder confirms, then the
    // vault is intact. The old session is gone.
    drop(rt);
    let (rt, report) = e.reopen().unwrap();
    assert_eq!(report.state, State::ReconcileRequired);
    assert_eq!(
        release(&e, &rt, id2, 2).unwrap_err(),
        Refusal::State(State::ReconcileRequired)
    );
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(release(&e, &rt, id2, 2).unwrap_err(), Refusal::Denied);
    let id3 = active(&e, &rt, 3);
    assert_eq!(release(&e, &rt, id3, 3).unwrap().expose(), ROOT);
    assert!(rt.verify_audit().unwrap() > 0);
}

#[test]
fn no_provider_root_reaches_any_file_or_debug_output() {
    let e = env();
    let rt = stocked(&e);
    let id = active(&e, &rt, 1);
    let got = release(&e, &rt, id, 1).unwrap();
    assert!(!format!("{got:?}").contains("SYNTHETIC"));
    assert!(!format!("{rt:?}").contains("SYNTHETIC"));
    let info = rt.inspect_secret(ADMIN, "/app/key").unwrap();
    assert!(!format!("{info:?}").contains("SYNTHETIC"));
    rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", value(ROOT2))
        .unwrap();
    let backup = e.path("backup.vault");
    rt.backup_vault(ADMIN, &backup).unwrap();
    drop(got);
    rt.shutdown_clean().unwrap();
    // Journal, latch, audit, vault, backup and every temp file: ciphertext only.
    let all = files(e.dir.path());
    assert!(all.len() >= 5, "journal, latch, vault, kek, backup");
    for f in all {
        let bytes = std::fs::read(&f).unwrap();
        assert!(!contains(&bytes, b"SYNTHETIC-PROVIDER-ROOT"), "{f:?}");
        assert!(!contains(&bytes, &ROOT[..16]), "{f:?}");
    }
    // The KEK is not in the backup, and the backup is not usable without it.
    let kek = std::fs::read(e.cfg().kek_dir.join("software.kek")).unwrap();
    let backup_bytes = std::fs::read(&backup).unwrap();
    assert!(!contains(&backup_bytes, &kek[16..]));
}

#[test]
fn files_are_private() {
    let e = env();
    let _rt = stocked(&e);
    for name in [
        "journal.log",
        "denial.latch",
        "vault.db",
        "kek/software.kek",
    ] {
        let m = std::fs::metadata(e.path(name))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(m & 0o077, 0, "{name} is accessible to others: {m:o}");
    }
    let m = std::fs::metadata(e.path("kek"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(m & 0o077, 0);
}

// ---- authorization: who can get a value ------------------------------------

#[test]
fn only_a_configured_broker_for_the_provider_gets_a_value() {
    let e = env();
    let rt = stocked(&e);
    let id = active(&e, &rt, 1);
    // Not a broker: the principal itself, an admin, a responder, a stranger.
    for uid in [APP, ADMIN, RESPONDER, 4242] {
        assert_eq!(
            rt.release_to_broker(uid, id, breq("/app/key"), live(&e, 1))
                .unwrap_err(),
            Refusal::Unauthorized,
            "uid {uid}"
        );
    }
    // A broker for another provider identity.
    assert_eq!(
        rt.release_to_broker(BROKER_B, id, breq("/app/key"), live(&e, 1))
            .unwrap_err(),
        Refusal::Unauthorized
    );
    assert!(release(&e, &rt, id, 1).is_ok());
}

#[test]
fn export_by_other_means_does_not_exist() {
    let e = env();
    let rt = stocked(&e);
    // Non-admins cannot import, retire, back up, or init.
    for uid in [APP, BROKER, RESPONDER] {
        assert_eq!(
            rt.import_secret(uid, APP, "/app/x", 1, "prov-a", value(ROOT)),
            Err(Refusal::Unauthorized)
        );
        assert_eq!(
            rt.retire_secret(uid, "/app/key", 1),
            Err(Refusal::Unauthorized)
        );
        assert_eq!(
            rt.backup_vault(uid, &e.path("b")),
            Err(Refusal::Unauthorized)
        );
        assert_eq!(rt.init_vault(uid), Err(Refusal::Unauthorized));
    }
    // Inspection is metadata only, for the owner or an admin.
    assert!(rt.inspect_secret(APP, "/app/key").is_ok());
    assert!(rt.inspect_secret(ADMIN, "/app/key").is_ok());
    assert_eq!(
        rt.inspect_secret(OTHER, "/app/key"),
        Err(Refusal::Vault(VaultFault::NoSuchSecret))
    );
    assert_eq!(
        rt.inspect_secret(OTHER, "/app/missing"),
        Err(Refusal::Vault(VaultFault::NoSuchSecret))
    );
}

#[test]
fn release_checks_session_policy_and_ownership() {
    let e = env();
    let rt = stocked(&e);
    // A prepared but unbound session.
    let unbound = rt.prepare_session(APP, ids(1), req()).unwrap();
    assert_eq!(release(&e, &rt, unbound, 1).unwrap_err(), Refusal::Replay);
    // Unknown session.
    assert_eq!(
        release(&e, &rt, [7; 16], 1).unwrap_err(),
        Refusal::UnknownSession
    );
    let id = active(&e, &rt, 2);
    // Wrong incarnation and stale liveness.
    assert_eq!(
        rt.release_to_broker(BROKER, id, breq("/app/key"), live(&e, 9))
            .unwrap_err(),
        Refusal::IncarnationMismatch
    );
    let old = live(&e, 2);
    e.advance(6);
    assert_eq!(
        rt.release_to_broker(BROKER, id, breq("/app/key"), old)
            .unwrap_err(),
        Refusal::StaleLiveness
    );
    // Another principal's session cannot reach APP's secret. It looks absent.
    let theirs = {
        let mut p = std_policy(2);
        p.rules[0].selectors.uids.insert(OTHER);
        rt.apply_policy(ADMIN, &p.encode()).unwrap();
        active_as(&e, &rt, OTHER, 3)
    };
    assert_eq!(
        rt.release_to_broker(BROKER, theirs, breq("/app/key"), live(&e, 3))
            .unwrap_err(),
        Refusal::Vault(VaultFault::NoSuchSecret)
    );
    // The first session now has a stale policy epoch.
    assert_eq!(
        rt.release_to_broker(BROKER, id, breq("/app/key"), live(&e, 2))
            .unwrap_err(),
        Refusal::StaleEpoch
    );
    // Expiry.
    let fresh = active(&e, &rt, 4);
    e.advance(61);
    assert_eq!(
        rt.release_to_broker(BROKER, fresh, breq("/app/key"), live(&e, 4))
            .unwrap_err(),
        Refusal::Expired
    );
}

#[test]
fn typed_policy_bounds_release() {
    let e = env();
    let rt = stocked(&e);
    rt.import_secret(ADMIN, APP, "/app/t0", 0, "prov-a", value(ROOT))
        .unwrap();
    let id = active(&e, &rt, 1);
    assert!(release(&e, &rt, id, 1).is_ok());
    // Tier 0 matches no rule (the rule selects tier 1).
    let r = rt.release_to_broker(BROKER, id, breq("/app/t0"), live(&e, 1));
    assert_eq!(r.unwrap_err(), Refusal::Policy(Denial::NoApplicableAllow));
    // A path outside the rule.
    rt.import_secret(ADMIN, APP, "/other/key", 1, "prov-a", value(ROOT))
        .unwrap();
    let r = rt.release_to_broker(BROKER, id, breq("/other/key"), live(&e, 1));
    assert_eq!(r.unwrap_err(), Refusal::Policy(Denial::NoApplicableAllow));
    // A destination bound: the request must name an allowed one.
    let mut dest = std_policy(3);
    dest.rules[0].constraints.destinations = Some(BTreeSet::from(["api.example".to_string()]));
    rt.apply_policy(ADMIN, &dest.encode()).unwrap();
    let id3 = active(&e, &rt, 3);
    let mut bad = breq("/app/key");
    bad.destination = Some("evil.example".into());
    assert_eq!(
        rt.release_to_broker(BROKER, id3, bad, live(&e, 3))
            .unwrap_err(),
        Refusal::Policy(Denial::Destination)
    );
    let mut none = breq("/app/key");
    none.destination = None;
    assert_eq!(
        rt.release_to_broker(BROKER, id3, none, live(&e, 3))
            .unwrap_err(),
        Refusal::Policy(Denial::MissingValue)
    );
    assert!(release(&e, &rt, id3, 3).is_ok());
    // An explicit deny rule wins. The session was approved for /app/key only.
    rt.import_secret(ADMIN, APP, "/app/secret", 1, "prov-a", value(ROOT))
        .unwrap();
    let mut deny = std_policy(4);
    deny.rules.push(rule(
        "deny",
        RuleKind::Deny,
        "/app/secret",
        Constraints::default(),
    ));
    rt.apply_policy(ADMIN, &deny.encode()).unwrap();
    let id4 = active(&e, &rt, 4);
    assert_eq!(
        rt.release_to_broker(BROKER, id4, breq("/app/secret"), live(&e, 4))
            .unwrap_err(),
        Refusal::Policy(Denial::ExplicitDeny)
    );
    assert!(release(&e, &rt, id4, 4).is_ok());
    // Identity assurance is 0, so a rule that needs more denies.
    let mut assur = std_policy(5);
    assur.rules[0].constraints.min_assurance = Some(1);
    rt.apply_policy(ADMIN, &assur.encode()).unwrap();
    let id5 = active(&e, &rt, 5);
    assert_eq!(
        release(&e, &rt, id5, 5).unwrap_err(),
        Refusal::Policy(Denial::Assurance)
    );
}

#[test]
fn denial_stops_release_and_store_denial_stops_import() {
    let e = env();
    let rt = stocked(&e);
    let id = active(&e, &rt, 1);
    rt.deny(RESPONDER, Scope::Session(id)).unwrap();
    assert_eq!(release(&e, &rt, id, 1).unwrap_err(), Refusal::Denied);
    let id2 = active(&e, &rt, 2);
    rt.deny(RESPONDER, Scope::Principal(APP)).unwrap();
    assert_eq!(release(&e, &rt, id2, 2).unwrap_err(), Refusal::Denied);
    rt.deny(RESPONDER, Scope::Store).unwrap();
    assert_eq!(
        rt.import_secret(ADMIN, APP, "/app/n", 1, "prov-a", value(ROOT)),
        Err(Refusal::Denied)
    );
    // Denials survive a restart (the latch), and so does the vault.
    rt.shutdown_clean().unwrap();
    let (rt, _) = e.reopen().unwrap();
    assert_eq!(
        rt.import_secret(ADMIN, APP, "/app/n", 1, "prov-a", value(ROOT)),
        Err(Refusal::Denied)
    );
}

#[test]
fn use_intent_is_durable_before_the_value_exists() {
    let e = env();
    let rt = stocked(&e);
    let id = active(&e, &rt, 1);
    let fail = faults(&rt);
    fail.store(true, Ordering::SeqCst);
    assert_eq!(release(&e, &rt, id, 1).unwrap_err(), Refusal::JournalFault);
    fail.store(false, Ordering::SeqCst);
    let before = std::fs::metadata(e.path("journal.log")).unwrap().len();
    let got = release(&e, &rt, id, 1).unwrap();
    drop(got);
    // Each success wrote a journaled, signed use-intent.
    assert!(std::fs::metadata(e.path("journal.log")).unwrap().len() > before);
    let journal = std::fs::read(e.path("journal.log")).unwrap();
    assert!(contains(&journal, b"/app/key"));
    assert!(!contains(&journal, b"SYNTHETIC"));
    rt.verify_audit().unwrap();
}

#[test]
fn uninitialized_and_duplicate_init() {
    let e = env();
    let rt = Runtime::bootstrap(e.cfg()).unwrap();
    rt.apply_policy(ADMIN, &std_policy(1).encode()).unwrap();
    assert_eq!(
        rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", value(ROOT)),
        Err(Refusal::Vault(VaultFault::NotInitialized))
    );
    let id = active(&e, &rt, 1);
    assert_eq!(
        release(&e, &rt, id, 1).unwrap_err(),
        Refusal::Vault(VaultFault::NotInitialized)
    );
    rt.init_vault(ADMIN).unwrap();
    assert_eq!(
        rt.init_vault(ADMIN),
        Err(Refusal::Vault(VaultFault::Exists))
    );
}

// ---- versions, ownership, tiers --------------------------------------------

#[test]
fn versions_ownership_tier_and_retirement() {
    let e = env();
    let rt = stocked(&e);
    assert_eq!(
        rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", value(ROOT2)),
        Ok(2)
    );
    let info = rt.inspect_secret(ADMIN, "/app/key").unwrap();
    assert_eq!(info.len(), 2);
    assert_eq!(info[0].state, vault::EntryState::Retired);
    assert_eq!(info[1].state, vault::EntryState::Active);
    let id = active(&e, &rt, 1);
    let got = release(&e, &rt, id, 1).unwrap();
    assert_eq!((got.version, got.expose()), (2, ROOT2));
    drop(got);
    // Ownership and tier do not change by importing a new version.
    assert_eq!(
        rt.import_secret(ADMIN, OTHER, "/app/key", 1, "prov-a", value(ROOT)),
        Err(Refusal::Vault(VaultFault::OwnerMismatch))
    );
    assert_eq!(
        rt.import_secret(ADMIN, APP, "/app/key", 0, "prov-a", value(ROOT)),
        Err(Refusal::Vault(VaultFault::TierChange))
    );
    // Tier 2 shared custody is not implemented.
    assert_eq!(
        rt.import_secret(ADMIN, APP, "/app/t2", 2, "prov-a", value(ROOT)),
        Err(Refusal::Vault(VaultFault::UnsupportedTier))
    );
    // Bad names and sizes.
    for bad in ["app/key", "/", "/app//key", "/app/../key", "/app/*"] {
        assert_eq!(
            rt.import_secret(ADMIN, APP, bad, 1, "prov-a", value(ROOT)),
            Err(Refusal::Vault(VaultFault::BadName)),
            "{bad}"
        );
    }
    assert_eq!(
        rt.import_secret(ADMIN, APP, "/app/e", 1, "prov-a", value(b"")),
        Err(Refusal::Vault(VaultFault::TooLarge))
    );
    assert_eq!(
        rt.import_secret(
            ADMIN,
            APP,
            "/app/e",
            1,
            "prov-a",
            value(&vec![1u8; vault::MAX_SECRET_LEN + 1])
        ),
        Err(Refusal::Vault(VaultFault::TooLarge))
    );
    // Retire the active version: nothing is left to release.
    rt.retire_secret(ADMIN, "/app/key", 2).unwrap();
    assert_eq!(
        release(&e, &rt, id, 1).unwrap_err(),
        Refusal::Vault(VaultFault::NoSuchSecret)
    );
    assert_eq!(
        rt.retire_secret(ADMIN, "/app/key", 2),
        Err(Refusal::Vault(VaultFault::NoSuchSecret))
    );
    // A retired version is erased from the file, not just flagged.
    rt.shutdown_clean().unwrap();
    let (rt, _) = e.reopen().unwrap();
    let info = rt.inspect_secret(ADMIN, "/app/key").unwrap();
    assert!(info.iter().all(|i| i.state == vault::EntryState::Retired));
}

// ---- tamper and rollback at rest -------------------------------------------

#[test]
fn every_single_bit_flip_in_the_vault_file_is_refused() {
    let e = env();
    let rt = stocked(&e);
    rt.import_secret(ADMIN, OTHER, "/app/second", 1, "prov-b", value(ROOT2))
        .unwrap();
    rt.shutdown_clean().unwrap();
    let path = e.path(VAULT_FILE);
    let good = std::fs::read(&path).unwrap();
    assert!(good.len() > 300);
    for i in 0..good.len() {
        let mut bad = good.clone();
        bad[i] ^= 0x01;
        std::fs::write(&path, &bad).unwrap();
        let r = e.reopen();
        assert!(r.is_err(), "bit flip at byte {i} was accepted");
    }
    std::fs::write(&path, &good).unwrap();
    assert!(e.reopen().is_ok(), "the untouched file still opens");
}

#[test]
fn truncated_extended_empty_and_missing_vault_files_are_refused() {
    let e = env();
    let rt = stocked(&e);
    rt.shutdown_clean().unwrap();
    let path = e.path(VAULT_FILE);
    let good = std::fs::read(&path).unwrap();
    for bad in [
        good[..good.len() - 1].to_vec(),
        good[..20].to_vec(),
        [good.clone(), vec![0]].concat(),
        Vec::new(),
    ] {
        std::fs::write(&path, &bad).unwrap();
        assert!(e.reopen().is_err());
    }
    std::fs::remove_file(&path).unwrap();
    assert_eq!(vault_fault(e.reopen()), VaultFault::Missing);
}

#[test]
fn rolled_back_vault_is_refused_and_the_erased_secret_stays_erased() {
    let e = env();
    let rt = stocked(&e);
    let old = std::fs::read(e.path(VAULT_FILE)).unwrap();
    // Rotate the root: version 1 is erased.
    rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", value(ROOT2))
        .unwrap();
    rt.shutdown_clean().unwrap();
    // The attacker puts the old, authentic file back.
    std::fs::write(e.path(VAULT_FILE), &old).unwrap();
    assert_eq!(vault_fault(e.reopen()), VaultFault::RolledBack);
}

#[test]
fn defeat_run_without_rollback_detection_the_erased_root_is_live_again() {
    // Real code: refused (see the test above). Defeated check: the old file
    // opens and the root the operator rotated away is released again.
    let e = env();
    let rt = stocked(&e);
    let old = std::fs::read(e.path(VAULT_FILE)).unwrap();
    rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", value(ROOT2))
        .unwrap();
    rt.shutdown_clean().unwrap();
    std::fs::write(e.path(VAULT_FILE), &old).unwrap();
    assert!(e.reopen().is_err());
    let mut cfg = e.cfg();
    cfg.defeat_vault_checks = true;
    let (rt, _) = Runtime::open(cfg).unwrap();
    rt.confirm_reconcile(RESPONDER).ok();
    let id = active(&e, &rt, 9);
    let got = release(&e, &rt, id, 9);
    // Detected: with the check removed, version 1 comes back.
    assert_eq!(
        got.unwrap().expose(),
        ROOT,
        "defeated check revives stale authority"
    );
}

#[test]
fn a_vault_the_journal_never_committed_is_refused() {
    let e = env();
    // A store without a vault, and a vault planted next to it.
    let other = env();
    let rt = other.fresh();
    rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", value(ROOT))
        .unwrap();
    rt.shutdown_clean().unwrap();
    let rt = Runtime::bootstrap(e.cfg()).unwrap();
    rt.shutdown_clean().unwrap();
    std::fs::copy(other.path(VAULT_FILE), e.path(VAULT_FILE)).unwrap();
    assert_eq!(vault_fault(e.reopen()), VaultFault::Tampered);
}

#[test]
fn another_stores_vault_and_a_forged_kek_do_not_open() {
    let a = env();
    let rt = stocked(&a);
    rt.shutdown_clean().unwrap();
    let b = env();
    let rt = stocked(&b);
    rt.shutdown_clean().unwrap();
    // Store B's vault in store A, with A's journal and A's KEK.
    std::fs::copy(b.path(VAULT_FILE), a.path(VAULT_FILE)).unwrap();
    assert!(a.reopen().is_err());
    // Store A's vault with a different KEK.
    let c = env();
    let rt = stocked(&c);
    rt.shutdown_clean().unwrap();
    std::fs::copy(c.path("kek/software.kek"), b.path("kek/software.kek")).unwrap();
    assert!(b.reopen().is_err());
}

#[test]
fn kek_must_be_private_present_and_well_formed() {
    let e = env();
    let rt = stocked(&e);
    rt.shutdown_clean().unwrap();
    let kek = e.path("kek/software.kek");
    let good = std::fs::read(&kek).unwrap();
    std::fs::set_permissions(&kek, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        vault_fault(e.reopen()),
        VaultFault::Seal(crate::seal::SealError::Unavailable)
    ));
    std::fs::set_permissions(&kek, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::set_permissions(e.path("kek"), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(e.reopen().is_err());
    std::fs::set_permissions(e.path("kek"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(&kek, &good[..good.len() - 1]).unwrap();
    assert!(e.reopen().is_err());
    std::fs::remove_file(&kek).unwrap();
    assert!(e.reopen().is_err());
    std::fs::write(&kek, &good).unwrap();
    std::fs::set_permissions(&kek, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(e.reopen().is_ok());
}

#[test]
fn runtime_authentication_failure_poisons_the_vault() {
    let e = env();
    let rt = stocked(&e);
    let id = active(&e, &rt, 1);
    rt.inner
        .lock()
        .unwrap()
        .vault
        .as_mut()
        .unwrap()
        .corrupt_first_ciphertext();
    assert_eq!(
        release(&e, &rt, id, 1).unwrap_err(),
        Refusal::Vault(VaultFault::Tampered)
    );
    // Every later vault call refuses until a restart verifies the files.
    assert_eq!(
        release(&e, &rt, id, 1).unwrap_err(),
        Refusal::Vault(VaultFault::Poisoned)
    );
    assert_eq!(
        rt.import_secret(ADMIN, APP, "/app/x", 1, "prov-a", value(ROOT)),
        Err(Refusal::Vault(VaultFault::Poisoned))
    );
}

#[test]
fn a_changed_file_under_a_running_store_is_found_at_backup() {
    let e = env();
    let rt = stocked(&e);
    let path = e.path(VAULT_FILE);
    let mut bytes = std::fs::read(&path).unwrap();
    let n = bytes.len() / 2;
    bytes[n] ^= 1;
    std::fs::write(&path, &bytes).unwrap();
    assert!(rt.backup_vault(ADMIN, &e.path("b")).is_err());
    assert!(!e.path("b").exists(), "no backup of a damaged vault");
}

// ---- crash atomicity -------------------------------------------------------

#[test]
fn failed_journal_write_changes_nothing_and_leaves_no_file() {
    let e = env();
    let rt = stocked(&e);
    let before = std::fs::read(e.path(VAULT_FILE)).unwrap();
    let fail = faults(&rt);
    fail.store(true, Ordering::SeqCst);
    assert_eq!(
        rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", value(ROOT2)),
        Err(Refusal::JournalFault)
    );
    assert_eq!(
        rt.retire_secret(ADMIN, "/app/key", 1),
        Err(Refusal::JournalFault)
    );
    fail.store(false, Ordering::SeqCst);
    assert_eq!(std::fs::read(e.path(VAULT_FILE)).unwrap(), before);
    assert!(!e.path("vault.db.new").exists());
    let id = active(&e, &rt, 1);
    assert_eq!(release(&e, &rt, id, 1).unwrap().expose(), ROOT);
}

#[test]
fn crash_after_journal_commit_before_install_rolls_forward_only_the_committed_file() {
    let e = env();
    let rt = stocked(&e);
    let a = std::fs::read(e.path(VAULT_FILE)).unwrap();
    rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", value(ROOT2))
        .unwrap();
    let b = std::fs::read(e.path(VAULT_FILE)).unwrap();
    drop(rt);
    // The crash: journal holds commit 2, the file is still commit 1, and the
    // new file sits next to it.
    std::fs::write(e.path(VAULT_FILE), &a).unwrap();
    std::fs::write(e.path("vault.db.new"), &b).unwrap();
    let (rt, _) = e.reopen().unwrap();
    rt.confirm_reconcile(RESPONDER).unwrap();
    let id = active(&e, &rt, 1);
    assert_eq!(release(&e, &rt, id, 1).unwrap().expose(), ROOT2);
    assert!(!e.path("vault.db.new").exists());
    drop(rt);
    // An attacker who also deletes the leftover only produces a rollback.
    std::fs::write(e.path(VAULT_FILE), &a).unwrap();
    assert_eq!(vault_fault(e.reopen()), VaultFault::RolledBack);
    // A leftover that is not the committed file is not installed.
    std::fs::write(e.path(VAULT_FILE), &a).unwrap();
    std::fs::write(e.path("vault.db.new"), &a).unwrap();
    assert_eq!(vault_fault(e.reopen()), VaultFault::RolledBack);
}

// ---- backup and the restore drill ------------------------------------------

struct Source {
    e: Env,
    backup: std::path::PathBuf,
    info: BackupInfo,
    session: [u8; 16],
}

/// The "primary host" of the drill: two secrets, a live session, a session
/// denial, a principal denial, one backup.
fn source() -> Source {
    let e = env();
    let rt = stocked(&e);
    rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", value(ROOT2))
        .unwrap();
    rt.import_secret(
        ADMIN,
        APP,
        "/app/db",
        1,
        "prov-a",
        value(b"synthetic-db-password-123"),
    )
    .unwrap();
    let session = active(&e, &rt, 1);
    let denied = active(&e, &rt, 2);
    rt.deny(RESPONDER, Scope::Session(denied)).unwrap();
    rt.deny(RESPONDER, Scope::Principal(OTHER)).unwrap();
    let backup = e.path("backup.vault");
    let info = rt.backup_vault(ADMIN, &backup).unwrap();
    // The primary keeps running and issuing after the backup.
    rt.shutdown_clean().unwrap();
    Source {
        e,
        backup,
        info,
        session,
    }
}

fn target_for(src: &Source) -> Env {
    let t = env();
    // The operator restores the KEK from its separate custody.
    std::fs::create_dir(t.path("kek")).unwrap();
    std::fs::set_permissions(t.path("kek"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(src.e.path("kek/software.kek"), t.path("kek/software.kek")).unwrap();
    t
}

fn drill_request(src: &Source) -> RestoreRequest {
    RestoreRequest {
        uid: ADMIN,
        evidence: FencingEvidence::DevelopmentUnfenced,
        freshness: Freshness::Checkpoint {
            incarnation: src.info.incarnation,
            counter: src.info.counter,
            manifest_hash: src.info.manifest_hash,
        },
        prior_latch: PriorLatch::Path(src.e.path("denial.latch")),
        prior_seal_instance: None,
    }
}

#[test]
fn restore_drill_new_incarnation_carried_denials_and_reconcile() {
    let src = source();
    let t = target_for(&src);
    let (rt, report) = Runtime::restore(t.cfg(), &src.backup, drill_request(&src)).unwrap();
    assert_eq!(report.prior_incarnation, 1);
    assert_eq!(report.new_incarnation, 2);
    assert_eq!(report.entries_rewrapped, 2);
    assert!(report.freshness_proven);
    assert_eq!(report.denials_carried, 2);
    assert!(!report.denials_unknown);
    assert_eq!(report.vault_counter, src.info.counter + 1);
    // ADR 0010: the new store grants nothing until a responder confirms.
    assert_eq!(report.recovery.state, State::ReconcileRequired);
    let ghost = {
        // Pre-restore authority: the old session ID does not exist here.
        let r = rt.release_to_broker(BROKER, src.session, breq("/app/key"), live(&src.e, 1));
        r.unwrap_err()
    };
    assert_eq!(ghost, Refusal::State(State::ReconcileRequired));
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(
        rt.release_to_broker(BROKER, src.session, breq("/app/key"), live(&src.e, 1))
            .unwrap_err(),
        Refusal::UnknownSession
    );
    // Policy is not part of the vault backup. Nothing is granted until an
    // administrator applies one again.
    assert_eq!(
        rt.prepare_session(APP, ids(4), req()).unwrap_err(),
        Refusal::NoPolicy
    );
    rt.apply_policy(ADMIN, &std_policy(1).encode()).unwrap();
    // The restored vault serves the newest version of each secret.
    let id = active(&t, &rt, 5);
    assert_eq!(release(&t, &rt, id, 5).unwrap().expose(), ROOT2);
    let got = rt
        .release_to_broker(BROKER, id, breq("/app/db"), live(&t, 5))
        .unwrap();
    assert_eq!(got.expose(), b"synthetic-db-password-123");
    drop(got);
    // The principal denial of the primary still stands.
    assert_eq!(
        rt.prepare_session(OTHER, ids(6), req()).unwrap_err(),
        Refusal::Denied
    );
    // The audit chain verifies and the journal names the restore.
    assert!(rt.verify_audit().unwrap() > 5);
    // A restart of the restored store keeps everything.
    rt.shutdown_clean().unwrap();
    let (rt, report) = t.reopen().unwrap();
    assert_eq!(report.state, State::Normal);
    let id = active(&t, &rt, 7);
    assert_eq!(release(&t, &rt, id, 7).unwrap().expose(), ROOT2);
    assert_eq!(
        rt.prepare_session(OTHER, ids(8), req()).unwrap_err(),
        Refusal::Denied
    );
    // No provider root in the restored files either.
    for f in files(t.dir.path()) {
        assert!(!contains(
            &std::fs::read(&f).unwrap(),
            b"SYNTHETIC-PROVIDER-ROOT"
        ));
    }
}

#[test]
fn restore_refusals() {
    let src = source();
    let t = || target_for(&src);
    // Authority.
    let mut r = drill_request(&src);
    r.uid = APP;
    assert_eq!(
        Runtime::restore(t().cfg(), &src.backup, r).unwrap_err(),
        Refusal::Unauthorized
    );
    // Fencing evidence: none, or kinds that need infrastructure or quorum.
    for (ev, want) in [
        (FencingEvidence::None, VaultFault::FencingRequired),
        (
            FencingEvidence::TrustedInfrastructure,
            VaultFault::Unsupported,
        ),
        (FencingEvidence::ManualAttestation, VaultFault::Unsupported),
    ] {
        let mut r = drill_request(&src);
        r.evidence = ev;
        assert_eq!(
            Runtime::restore(t().cfg(), &src.backup, r).unwrap_err(),
            Refusal::Vault(want)
        );
    }
    // Freshness: a backup older than the external checkpoint.
    let mut r = drill_request(&src);
    r.freshness = Freshness::Checkpoint {
        incarnation: src.info.incarnation,
        counter: src.info.counter + 1,
        manifest_hash: src.info.manifest_hash,
    };
    assert_eq!(
        Runtime::restore(t().cfg(), &src.backup, r).unwrap_err(),
        Refusal::Vault(VaultFault::StaleBackup)
    );
    // A backup of an older incarnation is stale even with a higher counter:
    // the newer incarnation superseded its lineage (finding C2).
    let mut r = drill_request(&src);
    r.freshness = Freshness::Checkpoint {
        incarnation: src.info.incarnation + 1,
        counter: src.info.counter.saturating_sub(1),
        manifest_hash: [0; 32],
    };
    assert_eq!(
        Runtime::restore(t().cfg(), &src.backup, r).unwrap_err(),
        Refusal::Vault(VaultFault::StaleBackup)
    );
    // Same counter, different content than the checkpoint recorded.
    let mut r = drill_request(&src);
    r.freshness = Freshness::Checkpoint {
        incarnation: src.info.incarnation,
        counter: src.info.counter,
        manifest_hash: [0; 32],
    };
    assert_eq!(
        Runtime::restore(t().cfg(), &src.backup, r).unwrap_err(),
        Refusal::Vault(VaultFault::Tampered)
    );
    // Store identity.
    let keep = t();
    let mut cfg = keep.cfg();
    cfg.store_id = [1; 16];
    assert_eq!(
        Runtime::restore(cfg, &src.backup, drill_request(&src)).unwrap_err(),
        Refusal::Vault(VaultFault::WrongStore)
    );
    // A tampered backup.
    let bad = src.e.path("bad.vault");
    let mut bytes = std::fs::read(&src.backup).unwrap();
    let n = bytes.len() / 2;
    bytes[n] ^= 1;
    std::fs::write(&bad, bytes).unwrap();
    assert!(Runtime::restore(t().cfg(), &bad, drill_request(&src)).is_err());
    // No KEK, or an unrelated KEK.
    let nokek = env();
    assert!(Runtime::restore(nokek.cfg(), &src.backup, drill_request(&src)).is_err());
    let other = env();
    let rt = stocked(&other);
    rt.shutdown_clean().unwrap();
    let wrong = env();
    std::fs::create_dir(wrong.path("kek")).unwrap();
    std::fs::set_permissions(wrong.path("kek"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(
        other.path("kek/software.kek"),
        wrong.path("kek/software.kek"),
    )
    .unwrap();
    assert!(Runtime::restore(wrong.cfg(), &src.backup, drill_request(&src)).is_err());
    // A target that already holds a store.
    let used = t();
    let rt = Runtime::bootstrap(used.cfg()).unwrap();
    rt.shutdown_clean().unwrap();
    assert_eq!(
        Runtime::restore(used.cfg(), &src.backup, drill_request(&src)).unwrap_err(),
        Refusal::Vault(VaultFault::TargetNotEmpty)
    );
    // The backup file is never overwritten.
    let rt = src.e.reopen().unwrap().0;
    assert!(rt.backup_vault(ADMIN, &src.backup).is_err());
}

/// The backup is checked by its sealed tag alone when no checkpoint hash
/// applies, so every bit of it must be authenticated.
#[test]
fn every_single_bit_flip_in_a_backup_is_refused_at_restore() {
    let src = source();
    let t = target_for(&src);
    let good = std::fs::read(&src.backup).unwrap();
    let bad_path = src.e.path("flipped.vault");
    let mut req = drill_request(&src);
    req.freshness = Freshness::DevelopmentReset;
    for i in 0..good.len() {
        let mut bad = good.clone();
        bad[i] ^= 0x01;
        std::fs::write(&bad_path, &bad).unwrap();
        let r = Runtime::restore(t.cfg(), &bad_path, req.clone());
        assert!(r.is_err(), "bit flip at byte {i} was restored");
    }
    // The target is still empty, and the untouched backup restores.
    assert!(!t.path("journal.log").exists());
    assert!(Runtime::restore(t.cfg(), &src.backup, req).is_ok());
}

#[test]
fn development_reset_without_checkpoint_or_latch_is_reported_as_unproven() {
    let src = source();
    let t = target_for(&src);
    let mut r = drill_request(&src);
    r.freshness = Freshness::DevelopmentReset;
    r.prior_latch = PriorLatch::Unavailable;
    let (rt, report) = Runtime::restore(t.cfg(), &src.backup, r).unwrap();
    assert!(!report.freshness_proven);
    assert!(report.denials_unknown);
    assert_eq!(report.denials_carried, 0);
    assert_eq!(report.recovery.state, State::ReconcileRequired);
    assert!(rt.verify_audit().is_ok());
}

#[test]
fn torn_old_latch_becomes_a_standing_store_denial() {
    let src = source();
    // Corrupt a latch slot in the primary: an unknown-scope denial.
    let latch = src.e.path("denial.latch");
    let mut bytes = std::fs::read(&latch).unwrap();
    bytes[crate::latch::SLOT_LEN * 2 + 5] = 0xAA;
    std::fs::write(&latch, bytes).unwrap();
    let t = target_for(&src);
    let (rt, report) = Runtime::restore(t.cfg(), &src.backup, drill_request(&src)).unwrap();
    assert!(report.carried_torn_as_store_denial);
    rt.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(
        rt.prepare_session(APP, ids(1), req()).unwrap_err(),
        Refusal::Denied
    );
}

#[test]
fn stale_primary_cannot_adopt_the_restored_vault_or_the_reverse() {
    let src = source();
    let t = target_for(&src);
    let (rt, _) = Runtime::restore(t.cfg(), &src.backup, drill_request(&src)).unwrap();
    rt.confirm_reconcile(RESPONDER).unwrap();
    rt.shutdown_clean().unwrap();
    // The restored (incarnation 2) vault dropped into the old primary.
    std::fs::copy(t.path(VAULT_FILE), src.e.path(VAULT_FILE)).unwrap();
    assert_eq!(vault_fault(src.e.reopen()), VaultFault::WrongIncarnation);
    // The old (incarnation 1) vault dropped into the restored store.
    std::fs::copy(&src.backup, t.path(VAULT_FILE)).unwrap();
    assert_eq!(vault_fault(t.reopen()), VaultFault::WrongIncarnation);
}

#[test]
fn defeat_run_restore_stale_authority_without_incarnation_reconciliation() {
    let src = source();
    let t = target_for(&src);
    let (rt, _) = Runtime::restore(t.cfg(), &src.backup, drill_request(&src)).unwrap();
    rt.confirm_reconcile(RESPONDER).unwrap();
    rt.shutdown_clean().unwrap();
    std::fs::copy(t.path(VAULT_FILE), src.e.path(VAULT_FILE)).unwrap();
    // Real code refuses.
    assert!(src.e.reopen().is_err());
    // Defeated: the stale primary adopts the restored vault, so two lives of
    // the store share one vault. The assertion above is what detects it.
    let mut cfg = src.e.cfg();
    cfg.defeat_vault_checks = true;
    assert!(
        Runtime::open(cfg).is_ok(),
        "defeated check lets the stale writer in"
    );
}

#[test]
fn defeat_run_wrapped_keys_of_an_old_incarnation_do_not_open_in_the_new_one() {
    let src = source();
    let t = target_for(&src);
    // The backup (incarnation 1) must not decode into a usable incarnation-2
    // vault by relabeling it. Vault-level splice tests live in vault.rs; here
    // the attacker edits the incarnation field of the file.
    let bytes = std::fs::read(&src.backup).unwrap();
    let seal = crate::seal::SoftwareSeal::open(&t.cfg().kek_dir).unwrap();
    let (v, _) = Vault::decode(&bytes, &seal).unwrap();
    assert_eq!(v.incarnation, 1);
    let fake = v.rewrapped_for(&seal, 2).unwrap();
    // Honest rewrap works, and the old wrapped keys fail under the new binding.
    assert_eq!(fake.incarnation, 2);
    assert!(v.splice_wrapped_keys_into(&fake, &seal).is_err());
}

#[test]
fn a_failed_vault_install_after_the_journal_commit_keeps_the_kek() {
    let e = env();
    let rt = Runtime::bootstrap(e.cfg()).unwrap();
    rt.apply_policy(ADMIN, &std_policy(1).encode()).unwrap();
    // A non-empty directory where the vault file belongs makes the rename fail
    // after the journal committed.
    let blocker = e.path(VAULT_FILE);
    std::fs::create_dir(&blocker).unwrap();
    std::fs::write(blocker.join("x"), b"x").unwrap();
    assert_eq!(rt.init_vault(ADMIN), Err(Refusal::Unavailable));
    // The journal names this KEK: it must survive for the roll-forward.
    assert!(SoftwareSeal::exists(&e.cfg().kek_dir));
}

#[path = "checkpoint_tests.rs"]
mod checkpoint;

#[test]
fn release_to_broker_owes_the_record_of_a_replaced_seal_service() {
    let e = env();
    let rt = stocked(&e);
    let id = active(&e, &rt, 1);
    crate::runtime::seal_refusal_fault::owes_its_refusal(&rt, BROKER, 1, || {
        release(&e, &rt, id, 1).err()
    });
}
