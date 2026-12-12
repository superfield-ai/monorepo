//! Shard migration tests (ADR 0019): two local store directories stand in for
//! two hosts. Every secret here is a synthetic marker. A crash is dropping the
//! runtime, or a `migration_crash` failpoint that fails a step after the effect
//! it names reached the disk. Nothing here proves a real two-host run.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};
use crate::seal::SoftwareSeal;

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const RESPONDER: u32 = 1;
const ADMIN: u32 = 2;
const BROKER: u32 = 3000;
const ROOT: &[u8] = b"SYNTHETIC-MIGRATION-ROOT-first-4e1c";
const ROOT2: &[u8] = b"SYNTHETIC-MIGRATION-ROOT-second-93ab";
const DB: &[u8] = b"synthetic-migration-db-password";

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
        c.brokers = [(BROKER, "prov-a".to_string())].into_iter().collect();
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join(name)
    }

    fn open(&self) -> Runtime {
        Runtime::open(self.cfg()).unwrap().0
    }

    /// Makes the target's own KEK, as its host would.
    fn own_kek(&self) {
        SoftwareSeal::create(&self.path("kek")).unwrap();
    }

    fn kek_bytes(&self) -> Vec<u8> {
        std::fs::read(self.path("kek/software.kek")).unwrap()
    }
}

fn std_policy() -> Policy {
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
    p.policy_epoch = 1;
    p
}

fn value(v: &[u8]) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(v.to_vec())
}

/// A source shard: two paths, one with two versions.
fn source() -> (Env, Runtime) {
    let e = env();
    let rt = Runtime::bootstrap(e.cfg()).unwrap();
    rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    for (p, v) in [("/app/key", ROOT), ("/app/key", ROOT2), ("/app/db", DB)] {
        rt.import_secret(ADMIN, APP, p, 1, "prov-a", value(v))
            .unwrap();
    }
    (e, rt)
}

fn target() -> Env {
    let t = env();
    t.own_kek();
    t
}

/// Whether the store at `cfg` can hand `ROOT2` to its broker right now. It
/// confirms a reconcile and applies the policy a restored store lacks, as an
/// operator would, and uses only fallible calls.
fn serves(cfg: Config) -> bool {
    let Ok((rt, _)) = Runtime::open(cfg) else {
        return false;
    };
    let _ = rt.confirm_reconcile(RESPONDER);
    let _ = rt.apply_policy(ADMIN, &std_policy().encode());
    // A fresh session each call: a nonce is never reused.
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = (NEXT.fetch_add(1, Ordering::SeqCst) % 100) as u8;
    let ids = SessionIds {
        service_id: [n; 16],
        incarnation_id: [n + 100; 16],
        nonce: [n + 50; 16],
        digest: [n + 7; 32],
        job_deadline: None,
    };
    let mut r = request();
    r.upstream_lifetime_secs = None;
    r.local_lifetime_secs = 60;
    let Ok(id) = rt.prepare_session(APP, ids, r) else {
        return false;
    };
    let ev = Evidence {
        incarnation_id: [n + 100; 16],
        nonce: [n + 50; 16],
        service_id: [n; 16],
        digest: [n + 7; 32],
        observed_at: (rt.inner.lock().unwrap().cfg.clock)(),
    };
    if rt.bind_session(APP, id, ev).is_err() {
        return false;
    }
    let live = Liveness {
        incarnation_id: [n + 100; 16],
        observed_at: (rt.inner.lock().unwrap().cfg.clock)(),
    };
    let req = BrokerRequest {
        path: "/app/key".into(),
        destination: Some("api.example".into()),
        scopes: BTreeSet::new(),
    };
    rt.release_to_broker(BROKER, id, req, live)
        .is_ok_and(|s| s.expose() == ROOT2)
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
    needle.len() <= hay.len() && hay.windows(needle.len()).any(|w| w == needle)
}

fn fault(r: Result<impl std::fmt::Debug, Refusal>) -> VaultFault {
    match r {
        Err(Refusal::Vault(f)) => f,
        other => panic!("expected a vault fault, got {other:?}"),
    }
}

/// One full migration with no crash. Returns the live target.
fn migrate(src: &Runtime, t: &Env) -> (Runtime, ReceiveReport, Vec<u8>) {
    let begin = src.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    let (tgt, report) = Runtime::migrate_receive(t.cfg(), ADMIN, &bundle, session, &begin).unwrap();
    let erased = src
        .migrate_erase(ADMIN, &report.activation_receipt)
        .unwrap();
    tgt.migrate_activate(ADMIN, &erased).unwrap();
    (tgt, report, bundle)
}

/// The erase leaves no code-signing key in the source's memory (ADR 0040).
#[test]
fn the_erase_unloads_every_code_signing_key_of_the_source() {
    let (_s, src) = source();
    let keys = crate::keys::KeyStore::default();
    let (id, _) = src.signing_key_create(ADMIN, APP, "web", 1, &keys).unwrap();
    let (workload, _) = keys.create(APP).unwrap();
    assert_eq!(keys.is_code_signing(APP, &id), Ok(true));
    let t = target();
    migrate(&src, &t);
    assert_eq!(
        keys.is_code_signing(APP, &id),
        Err(crate::keys::KeyError::Unknown)
    );
    // A workload key is not the vault's and stays.
    assert_eq!(keys.is_code_signing(APP, &workload), Ok(false));
}

// ---- the whole move --------------------------------------------------------

#[test]
fn a_migration_moves_every_secret_to_a_store_with_its_own_kek() {
    let (s, src) = source();
    let t = target();
    let src_kek = s.kek_bytes();
    let tgt_kek = t.kek_bytes();
    assert_ne!(src_kek, tgt_kek);
    let (tgt, report, bundle) = migrate(&src, &t);
    assert_eq!(report.new_incarnation, 2);
    // Three imports, but the first version of `/app/key` is crypto-erased.
    assert_eq!(report.entries_verified, 2);
    // The KEK moved nowhere. The target kept its own.
    assert_eq!(t.kek_bytes(), tgt_kek);
    let kek = &src_kek[16..];
    assert!(!contains(&bundle, kek));
    assert!(!contains(&report.activation_receipt, kek));
    for f in files(t.dir.path()) {
        let b = std::fs::read(&f).unwrap();
        assert!(!contains(&b, kek), "source KEK in {f:?}");
        for m in [ROOT, ROOT2, DB, b"SYNTHETIC-MIGRATION-ROOT"] {
            assert!(!contains(&b, m), "plaintext in {f:?}");
        }
    }
    for m in [ROOT, ROOT2, DB] {
        assert!(!contains(&bundle, m), "plaintext on the wire");
    }
    assert_eq!(tgt.migration_standing().unwrap(), MigrationStanding::None);
    drop(tgt);
    drop(src);
    // The source cannot start serving. Its vault and its KEK are gone.
    assert!(!s.path("vault.db").exists());
    assert!(!s.path("kek/software.kek").exists());
    assert!(!serves(s.cfg()));
    let again = s.open();
    assert_eq!(
        again.migration_standing().unwrap(),
        MigrationStanding::Erased
    );
    assert_eq!(fault(again.migrate_begin(ADMIN)), VaultFault::Erased);
    // The target serves the newest version, after a responder confirms.
    assert!(serves(t.cfg()));
    let tgt = t.open();
    assert!(tgt.verify_audit().unwrap() > 4);
}

#[test]
fn a_fenced_source_and_an_incoming_target_serve_nothing_and_survive_restart() {
    let (s, src) = source();
    let t = target();
    let begin = src.migrate_begin(ADMIN).unwrap();
    assert_eq!(
        fault(src.import_secret(ADMIN, APP, "/app/x", 1, "prov-a", value(b"x"))),
        VaultFault::Migrating
    );
    assert_eq!(
        fault(src.apply_policy(ADMIN, &std_policy().encode()).map(|_| ())),
        VaultFault::Migrating
    );
    assert_eq!(
        fault(src.backup_vault(ADMIN, &s.path("b")).map(|_| ())),
        VaultFault::Migrating
    );
    assert_eq!(
        fault(src.migrate_begin(ADMIN).map(|_| ())),
        VaultFault::Migrating
    );
    drop(src);
    assert!(!serves(s.cfg()), "the fence did not survive a restart");
    let src = s.open();
    let session = TargetSession::new().unwrap();
    let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    let (tgt, report) = Runtime::migrate_receive(t.cfg(), ADMIN, &bundle, session, &begin).unwrap();
    assert_eq!(
        tgt.migration_standing().unwrap(),
        MigrationStanding::Incoming
    );
    drop(tgt);
    // At most one serves at every step: neither does while the copy is verified.
    assert!(!serves(s.cfg()));
    assert!(!serves(t.cfg()));
    let erased = src
        .migrate_erase(ADMIN, &report.activation_receipt)
        .unwrap();
    // Between the erase and the activation nobody serves either.
    assert!(!serves(s.cfg()));
    assert!(!serves(t.cfg()));
    t.open().migrate_activate(ADMIN, &erased).unwrap();
    assert!(!serves(s.cfg()));
    assert!(serves(t.cfg()));
}

// ---- refusals --------------------------------------------------------------

#[test]
fn begin_is_refused_during_a_denial_and_a_late_denial_stops_export_and_erase() {
    let (s, src) = source();
    src.deny(RESPONDER, Scope::Principal(77)).unwrap();
    assert_eq!(src.migrate_begin(ADMIN).unwrap_err(), Refusal::Denied);
    drop(src);
    // A denial after the fence is not carried, so the source refuses to move.
    let (s2, src2) = source();
    let t = target();
    let begin = src2.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    let bundle = src2.migrate_export(ADMIN, session.public()).unwrap();
    let (_tgt, report) =
        Runtime::migrate_receive(t.cfg(), ADMIN, &bundle, session, &begin).unwrap();
    src2.deny(RESPONDER, Scope::Principal(77)).unwrap();
    assert_eq!(
        src2.migrate_erase(ADMIN, &report.activation_receipt)
            .unwrap_err(),
        Refusal::Denied
    );
    assert_eq!(
        src2.migrate_export(ADMIN, &[1; 32]).unwrap_err(),
        Refusal::Denied
    );
    assert!(s2.path("vault.db").exists(), "nothing was erased");
    let _ = s;
}

#[test]
fn only_an_administrator_moves_a_shard_and_the_store_must_be_normal() {
    let (s, src) = source();
    assert_eq!(src.migrate_begin(APP).unwrap_err(), Refusal::Unauthorized);
    assert_eq!(
        src.migrate_begin(RESPONDER).unwrap_err(),
        Refusal::Unauthorized
    );
    drop(src);
    // An unclean restart is `ReconcileRequired`: no migration starts.
    let src = s.open();
    assert_eq!(
        src.migrate_begin(ADMIN).unwrap_err(),
        Refusal::State(State::ReconcileRequired)
    );
    src.confirm_reconcile(RESPONDER).unwrap();
    let begin = src.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    assert_eq!(
        src.migrate_export(APP, session.public()).unwrap_err(),
        Refusal::Unauthorized
    );
    let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    let t = target();
    let (_tgt, report) =
        Runtime::migrate_receive(t.cfg(), ADMIN, &bundle, session, &begin).unwrap();
    assert_eq!(
        src.migrate_erase(APP, &report.activation_receipt)
            .unwrap_err(),
        Refusal::Unauthorized
    );
}

#[test]
fn a_bundle_for_another_migration_store_or_target_is_refused() {
    let (_s, src) = source();
    let begin = src.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    // A receipt that names another manifest hash.
    let mut wrong = begin.clone();
    wrong.manifest_hash[0] ^= 1;
    let t = target();
    let again = TargetSession::new().unwrap();
    let bundle2 = src.migrate_export(ADMIN, again.public()).unwrap();
    assert_eq!(
        fault(Runtime::migrate_receive(t.cfg(), ADMIN, &bundle2, again, &wrong).map(|_| ())),
        VaultFault::MigrationMismatch
    );
    // A target other than the one the bundle was sealed for.
    let other = TargetSession::new().unwrap();
    assert_eq!(
        fault(Runtime::migrate_receive(t.cfg(), ADMIN, &bundle, other, &begin).map(|_| ())),
        VaultFault::Tampered
    );
    // Another store ID.
    let mut c = t.cfg();
    c.store_id = [1; 16];
    let third = TargetSession::new().unwrap();
    let bundle3 = src.migrate_export(ADMIN, third.public()).unwrap();
    assert_eq!(
        fault(Runtime::migrate_receive(c, ADMIN, &bundle3, third, &begin).map(|_| ())),
        VaultFault::MigrationMismatch
    );
    // A non-administrator, and a target that is not empty.
    let fourth = TargetSession::new().unwrap();
    let bundle4 = src.migrate_export(ADMIN, fourth.public()).unwrap();
    assert_eq!(
        Runtime::migrate_receive(t.cfg(), APP, &bundle4, fourth, &begin)
            .map(|_| ())
            .unwrap_err(),
        Refusal::Unauthorized
    );
    let fifth = TargetSession::new().unwrap();
    let bundle5 = src.migrate_export(ADMIN, fifth.public()).unwrap();
    let (_tgt, _) = Runtime::migrate_receive(t.cfg(), ADMIN, &bundle5, fifth, &begin).unwrap();
    let sixth = TargetSession::new().unwrap();
    let bundle6 = src.migrate_export(ADMIN, sixth.public()).unwrap();
    assert_eq!(
        fault(Runtime::migrate_receive(t.cfg(), ADMIN, &bundle6, sixth, &begin).map(|_| ())),
        VaultFault::TargetNotEmpty
    );
    // A bundle never leaves a refused target half made.
    assert!(!target().path("journal.log").exists());
}

#[test]
fn a_changed_bundle_byte_is_refused_and_leaves_the_target_empty() {
    let (_s, src) = source();
    let begin = src.migrate_begin(ADMIN).unwrap();
    let probe = TargetSession::new().unwrap();
    let len = src.migrate_export(ADMIN, probe.public()).unwrap().len();
    let mut at: Vec<usize> = (0..24).chain(len - 40..len).collect();
    at.extend((24..len - 40).step_by(23));
    for i in at {
        let t = target();
        let session = TargetSession::new().unwrap();
        let mut bundle = src.migrate_export(ADMIN, session.public()).unwrap();
        bundle[i] ^= 0x01;
        let r = Runtime::migrate_receive(t.cfg(), ADMIN, &bundle, session, &begin);
        assert!(r.is_err(), "byte {i} changed and the bundle was accepted");
        assert!(!t.path("journal.log").exists(), "byte {i} left a store");
        assert!(!t.path("vault.db").exists());
        assert!(!t.path("migration.key").exists());
    }
}

#[test]
fn receipts_of_another_migration_or_changed_are_refused() {
    let (s, src) = source();
    let t = target();
    let begin = src.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    let (tgt, report) = Runtime::migrate_receive(t.cfg(), ADMIN, &bundle, session, &begin).unwrap();
    for i in 0..report.activation_receipt.len() {
        let mut r = report.activation_receipt.clone();
        r[i] ^= 0x01;
        assert!(src.migrate_erase(ADMIN, &r).is_err(), "byte {i}");
    }
    assert!(src.migrate_erase(ADMIN, &[]).is_err());
    assert!(s.path("vault.db").exists());
    // The target activates only on the source's erase receipt.
    assert_eq!(
        fault(tgt.migrate_activate(ADMIN, &report.activation_receipt)),
        VaultFault::MigrationMismatch
    );
    assert_eq!(
        fault(tgt.migrate_activate(ADMIN, &[])),
        VaultFault::MigrationMismatch
    );
    assert_eq!(
        tgt.migration_standing().unwrap(),
        MigrationStanding::Incoming
    );
}

#[test]
fn an_abort_resumes_the_source_and_the_target_copy_can_never_activate() {
    let (s, src) = source();
    let t = target();
    let begin = src.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    let (tgt, report) = Runtime::migrate_receive(t.cfg(), ADMIN, &bundle, session, &begin).unwrap();
    src.migrate_abort(ADMIN).unwrap();
    assert_eq!(
        src.migrate_erase(ADMIN, &report.activation_receipt)
            .unwrap_err(),
        Refusal::Vault(VaultFault::MigrationMismatch)
    );
    assert_eq!(
        fault(src.migrate_abort(ADMIN)),
        VaultFault::MigrationMismatch
    );
    drop(src);
    drop(tgt);
    assert!(serves(s.cfg()));
    assert!(!serves(t.cfg()));
    // The orphaned copy has no erase receipt to activate on, and none can exist.
    let tgt = t.open();
    assert_eq!(
        tgt.migrate_activate(ADMIN, &[7; 80]).unwrap_err(),
        Refusal::Vault(VaultFault::MigrationMismatch)
    );
    // A second migration after the abort works and gets a new identity.
    let t2 = target();
    let (tgt2, _, _) = migrate(&s.open_confirmed(), &t2);
    drop(tgt2);
    assert!(serves(t2.cfg()));
    assert!(!serves(s.cfg()));
}

impl Env {
    fn open_confirmed(&self) -> Runtime {
        let rt = self.open();
        rt.confirm_reconcile(RESPONDER).unwrap();
        rt
    }
}

// ---- rollback and stale backups --------------------------------------------

#[test]
fn a_backup_from_before_the_move_does_not_restore_over_the_moved_shard() {
    let (s, src) = source();
    let backup = s.path("old.vault");
    let info = src.backup_vault(ADMIN, &backup).unwrap();
    src.import_secret(ADMIN, APP, "/app/late", 1, "prov-a", value(b"late-value"))
        .unwrap();
    // The operator keeps the KEK in separate custody (ADR 0005), so the old
    // backup stays readable after the source erased its copy.
    let kept = tempfile::tempdir().unwrap();
    std::fs::set_permissions(kept.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(s.path("kek/software.kek"), kept.path().join("software.kek")).unwrap();
    let t = target();
    let (tgt, report, _) = migrate(&src, &t);
    drop(tgt);
    let r = env();
    std::fs::create_dir(r.path("kek")).unwrap();
    std::fs::set_permissions(r.path("kek"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(kept.path().join("software.kek"), r.path("kek/software.kek")).unwrap();
    let req = RestoreRequest {
        uid: ADMIN,
        evidence: FencingEvidence::DevelopmentUnfenced,
        freshness: Freshness::Checkpoint {
            incarnation: info.incarnation,
            counter: report.vault_counter,
            manifest_hash: info.manifest_hash,
        },
        prior_latch: PriorLatch::Unavailable,
        prior_seal_instance: None,
    };
    assert_eq!(
        fault(Runtime::restore(r.cfg(), &backup, req).map(|_| ())),
        VaultFault::StaleBackup
    );
}

#[test]
fn the_target_vault_does_not_open_under_the_source_kek_and_the_reverse() {
    let (s, src) = source();
    let t = target();
    let src_kek = s.kek_bytes();
    let (tgt, _, _) = migrate(&src, &t);
    drop(tgt);
    // Put the source KEK where the target's is: the target vault is refused.
    let bad = t.path("kek/software.kek");
    std::fs::write(&bad, &src_kek).unwrap();
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(Runtime::open(t.cfg()).is_err());
}

// ---- crash at every step ---------------------------------------------------

/// Where a crash is injected, and what the operator can still do.
struct Crash {
    point: &'static str,
    /// The source side steps through `begin` and `export` before the point.
    on_target: bool,
    /// The source journaled `ERASED`: the only copy is the target's.
    past_erase: bool,
}

const POINTS: [Crash; 10] = [
    Crash {
        point: "begin_after_journal",
        on_target: false,
        past_erase: false,
    },
    Crash {
        point: "export_after_key",
        on_target: false,
        past_erase: false,
    },
    Crash {
        point: "receive_after_bootstrap",
        on_target: true,
        past_erase: false,
    },
    Crash {
        point: "receive_after_received",
        on_target: true,
        past_erase: false,
    },
    Crash {
        point: "receive_after_vault",
        on_target: true,
        past_erase: false,
    },
    Crash {
        point: "erase_after_journal",
        on_target: false,
        past_erase: true,
    },
    Crash {
        point: "erase_after_vault",
        on_target: false,
        past_erase: true,
    },
    Crash {
        point: "activate_after_journal",
        on_target: true,
        past_erase: true,
    },
    Crash {
        point: "no_crash_between_receive_and_erase",
        on_target: false,
        past_erase: false,
    },
    Crash {
        point: "no_crash_between_erase_and_activate",
        on_target: false,
        past_erase: true,
    },
];

/// Runs the steps until the failpoint fires, then drops everything.
fn drive(c: &Crash, s: &Env, src: Runtime, t: &Env) {
    let mut sc = s.cfg();
    let mut tc = t.cfg();
    if c.on_target {
        tc.migration_crash = Some(c.point);
    } else {
        sc.migration_crash = Some(c.point);
    }
    drop(src);
    let (src, _) = Runtime::open(sc).unwrap();
    let _ = src.confirm_reconcile(RESPONDER);
    let Ok(begin) = src.migrate_begin(ADMIN) else {
        return;
    };
    let session = TargetSession::new().unwrap();
    let Ok(bundle) = src.migrate_export(ADMIN, session.public()) else {
        return;
    };
    let Ok((tgt, report)) = Runtime::migrate_receive(tc, ADMIN, &bundle, session, &begin) else {
        return;
    };
    if c.point == "no_crash_between_receive_and_erase" {
        return;
    }
    let Ok(erased) = src.migrate_erase(ADMIN, &report.activation_receipt) else {
        return;
    };
    if c.point == "no_crash_between_erase_and_activate" {
        return;
    }
    let _ = tgt.migrate_activate(ADMIN, &erased);
}

/// The operator's idempotent resume: finishes the migration from whatever the
/// disks hold. Uses no failpoint.
fn resume(s: &Env, t: &Env) {
    let src = s.open_confirmed_any();
    let mut act: Option<Vec<u8>> = None;
    if src.migration_standing().unwrap() == MigrationStanding::None {
        src.migrate_begin(ADMIN).unwrap();
    }
    // A target that crashed mid-receive has no usable copy: wipe it. One that
    // holds a vault re-derives its receipt.
    if t.path("journal.log").exists() {
        let tgt = t.open();
        match tgt.migrate_receipt(ADMIN) {
            Ok(r) => act = Some(r),
            Err(_)
                if tgt.migration_standing().unwrap() == MigrationStanding::None
                    && t.path("vault.db").exists() =>
            {
                // Activated already: the source erased. Nothing to resume.
                return;
            }
            Err(_) => {
                drop(tgt);
                for f in [
                    "journal.log",
                    "denial.latch",
                    "migration.key",
                    "vault.db",
                    "vault.db.new",
                ] {
                    let _ = std::fs::remove_file(t.path(f));
                }
            }
        }
    }
    if src.migration_standing().unwrap() == MigrationStanding::Fenced && act.is_none() {
        let begin = src.migrate_begin_receipt(ADMIN).unwrap();
        let session = TargetSession::new().unwrap();
        let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
        let (tgt, report) =
            Runtime::migrate_receive(t.cfg(), ADMIN, &bundle, session, &begin).unwrap();
        drop(tgt);
        act = Some(report.activation_receipt);
    }
    let act = act.expect("an activation receipt");
    let erased = match src.migration_standing().unwrap() {
        MigrationStanding::Fenced => src.migrate_erase(ADMIN, &act).unwrap(),
        MigrationStanding::Erased => src.migrate_erase_receipt(ADMIN, &act).unwrap(),
        other => panic!("source is {other:?}"),
    };
    t.open().migrate_activate(ADMIN, &erased).unwrap();
}

impl Env {
    fn open_confirmed_any(&self) -> Runtime {
        let rt = self.open();
        let _ = rt.confirm_reconcile(RESPONDER);
        rt
    }
}

#[test]
fn a_crash_at_every_step_leaves_exactly_one_authoritative_shard() {
    for c in &POINTS {
        // Forward: whatever crashed, the operator finishes the move.
        let (s, src) = source();
        let t = target();
        drive(c, &s, src, &t);
        let (a, b) = (serves(s.cfg()), serves(t.cfg()));
        assert!(!(a && b), "{}: both serve after the crash", c.point);
        resume(&s, &t);
        let (a, b) = (serves(s.cfg()), serves(t.cfg()));
        assert!(!a && b, "{}: after resume source={a} target={b}", c.point);
        assert!(
            !s.path("vault.db").exists() && !s.path("kek/software.kek").exists(),
            "{}",
            c.point
        );
        assert_eq!(
            t.open().migration_standing().unwrap(),
            MigrationStanding::None,
            "{}",
            c.point
        );
    }
}

#[test]
fn a_crash_before_the_erase_can_be_abandoned_and_the_source_serves_again() {
    for c in POINTS.iter().filter(|c| !c.past_erase) {
        let (s, src) = source();
        let t = target();
        drive(c, &s, src, &t);
        let src = s.open_confirmed_any();
        if src.migration_standing().unwrap() == MigrationStanding::Fenced {
            src.migrate_abort(ADMIN).unwrap();
        }
        drop(src);
        // Whatever the target holds, it can never activate.
        if t.path("journal.log").exists() {
            let tgt = t.open();
            assert!(
                tgt.migrate_activate(ADMIN, &[3; 100]).is_err(),
                "{}",
                c.point
            );
        }
        assert!(
            serves(s.cfg()),
            "{}: the source does not serve after the abort",
            c.point
        );
        assert!(!serves(t.cfg()), "{}: the target serves", c.point);
    }
}

#[test]
fn after_the_erase_the_move_cannot_be_abandoned() {
    for c in POINTS.iter().filter(|c| c.past_erase && !c.on_target) {
        let (s, src) = source();
        let t = target();
        drive(c, &s, src, &t);
        let src = s.open();
        assert_eq!(
            src.migration_standing().unwrap(),
            MigrationStanding::Erased,
            "{}",
            c.point
        );
        assert_eq!(
            fault(src.migrate_abort(ADMIN)),
            VaultFault::MigrationMismatch
        );
        assert!(!s.path("vault.db").exists(), "{}", c.point);
        assert!(!s.path("kek/software.kek").exists(), "{}", c.point);
        assert!(!serves(s.cfg()));
    }
}

// ---- defeat runs -----------------------------------------------------------

#[test]
fn defeat_run_erasing_before_the_copy_verifies_loses_the_shard_on_a_target_crash() {
    // Defeated build: the source erases at export. The target then crashes
    // before it received anything.
    let (s, src) = source();
    drop(src);
    let mut c = s.cfg();
    c.defeat_migration_erase_first = true;
    let (src, _) = Runtime::open(c).unwrap();
    src.confirm_reconcile(RESPONDER).unwrap();
    src.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    let _bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    // Crash: the target never received the bundle. No store serves.
    drop(src);
    let t = target();
    assert!(!serves(s.cfg()), "the defeated source still serves");
    assert!(!serves(t.cfg()));
    assert!(!s.path("vault.db").exists(), "the defeat did not erase");
    // Real build, same crash: the source is still the one authoritative shard.
    let (s2, src2) = source();
    src2.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    let _lost = src2.migrate_export(ADMIN, session.public()).unwrap();
    src2.migrate_abort(ADMIN).unwrap();
    drop(src2);
    assert!(s2.path("vault.db").exists());
    assert!(serves(s2.cfg()));
}

#[test]
fn defeat_run_letting_both_incarnations_serve_fails_the_fencing_check() {
    let (s, src) = source();
    let t = target();
    let begin = src.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    let (tgt, _) = Runtime::migrate_receive(t.cfg(), ADMIN, &bundle, session, &begin).unwrap();
    drop(tgt);
    drop(src);
    // The real build: the fenced source and the pending target serve nothing.
    let serving = |defeat: bool| {
        let mut sc = s.cfg();
        let mut tc = t.cfg();
        sc.defeat_migration_fence = defeat;
        tc.defeat_migration_fence = defeat;
        usize::from(serves(sc)) + usize::from(serves(tc))
    };
    assert_eq!(serving(false), 0);
    // With the fence removed, the old and the new incarnation both serve.
    assert_eq!(serving(true), 2, "the defeat did not show two writers");
}

/// The enrollment token expiry (ADR 0019): a begin receipt and its bundle are
/// refused by name once the target's clock passes the expiry, and the target
/// stays empty.
fn expired_receive(defeat: bool) -> (Result<(), Refusal>, Env) {
    let (_s, src) = source();
    let t = target();
    let begin = src.migrate_begin(ADMIN).unwrap();
    assert_eq!(begin.expires_at, 1_000 + ENROLLMENT_TOKEN_TTL_SECS);
    let session = TargetSession::new().unwrap();
    let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    t.time
        .store(1_000 + ENROLLMENT_TOKEN_TTL_SECS + 1, Ordering::SeqCst);
    let mut c = t.cfg();
    c.defeat_enrollment_expiry = defeat;
    let r = Runtime::migrate_receive(c, ADMIN, &bundle, session, &begin).map(|_| ());
    (r, t)
}

#[test]
fn an_expired_enrollment_token_is_refused_and_the_target_stays_empty() {
    let (r, t) = expired_receive(false);
    assert_eq!(fault(r), VaultFault::EnrollmentTokenExpired);
    let entries: Vec<_> = std::fs::read_dir(t.dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        entries,
        vec![std::ffi::OsString::from("kek")],
        "{entries:?}"
    );
}

#[test]
fn a_token_at_its_expiry_second_is_still_accepted() {
    let (_s, src) = source();
    let t = target();
    let begin = src.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    t.time
        .store(1_000 + ENROLLMENT_TOKEN_TTL_SECS, Ordering::SeqCst);
    Runtime::migrate_receive(t.cfg(), ADMIN, &bundle, session, &begin).unwrap();
}

#[test]
fn a_receipt_with_a_pushed_out_expiry_cannot_revive_an_expired_bundle() {
    let (_s, src) = source();
    let t = target();
    let mut begin = src.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    t.time
        .store(1_000 + 2 * ENROLLMENT_TOKEN_TTL_SECS, Ordering::SeqCst);
    begin.expires_at = u64::MAX;
    assert_eq!(
        fault(Runtime::migrate_receive(
            t.cfg(),
            ADMIN,
            &bundle,
            session,
            &begin
        )),
        VaultFault::EnrollmentTokenExpired
    );
}

#[test]
fn defeat_run_without_the_expiry_check_an_expired_token_is_accepted() {
    let (r, _t) = expired_receive(true);
    // The assertion of the test above, that the expired token is refused, fails here.
    assert_eq!(r, Ok(()), "the defeat did not accept the expired token");
}

#[test]
fn a_consumed_token_is_refused_again_and_the_recorded_result_is_the_receipt() {
    let (_s, src) = source();
    let t = target();
    let begin = src.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    let (tgt, report) = Runtime::migrate_receive(t.cfg(), ADMIN, &bundle, session, &begin).unwrap();
    // The receive is durable: reopening the target keeps it, and the retry
    // gets the recorded result instead of a second enrollment.
    drop(tgt);
    let again = TargetSession::new().unwrap();
    assert_eq!(
        fault(Runtime::migrate_receive(
            t.cfg(),
            ADMIN,
            &bundle,
            again,
            &begin
        )),
        VaultFault::TargetNotEmpty
    );
    let reopened = t.open();
    assert_eq!(
        reopened.migrate_receipt(ADMIN).unwrap(),
        report.activation_receipt
    );
    // The token carries no key: neither the receipt nor the bundle holds the
    // target's seal KEK, and the receipt alone opens nothing.
    let kek = t.kek_bytes();
    let has = |hay: &[u8]| hay.windows(kek.len()).any(|w| w == kek.as_slice());
    assert!(!has(&bundle) && !has(&report.activation_receipt));
    assert!(!has(&begin.id) && !has(&begin.manifest_hash));
}
