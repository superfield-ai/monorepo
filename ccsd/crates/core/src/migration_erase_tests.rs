//! The erase receipt is issued only after the erase is observed (ADR 0019).
//! Honest scope: the seal service is a thread in this test process with its own
//! 0700 directory, one UID, advisory. A stopped service is a stopped thread, not
//! a process kill. Every secret is a synthetic marker.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::audit::OUTCOME_ERASE_INCOMPLETE;
use crate::operator_seal::{self, spawn, OperatorSeal, SealService, ServiceHandle};
use crate::policy::tests::{policy, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};
use crate::runtime::SealTarget;
use crate::seal::{Binding, SealBackend};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const ADMIN: u32 = 2;
const RESPONDER: u32 = 1;

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
}

fn env(prefix: &str) -> Env {
    // Short and private: the operator socket path must fit in 107 bytes.
    let base = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    fs::create_dir_all(&base).unwrap();
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(&base)
        .unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    Env {
        dir,
        time: Arc::new(AtomicU64::new(1_000)),
    }
}

impl Env {
    fn store(&self) -> std::path::PathBuf {
        self.dir.path().join("store")
    }

    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(&self.store(), STORE);
        c.responders = BTreeSet::from([RESPONDER]);
        c.admins = BTreeSet::from([ADMIN]);
        c.brokers = [(3000, "prov-a".to_string())].into_iter().collect();
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c
    }

    fn operator_cfg(&self) -> Config {
        let mut c = self.cfg();
        c.seal_service = Some(self.socket());
        c
    }

    fn socket(&self) -> std::path::PathBuf {
        self.dir.path().join("s.sock")
    }

    fn start_service(&self) -> ServiceHandle {
        let _ = fs::remove_file(self.socket());
        let svc = SealService::open_or_create(&self.dir.path().join("svc")).unwrap();
        let uid = unsafe { libc::getuid() };
        spawn(Arc::new(svc), &self.socket(), uid).unwrap()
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

fn stocked(e: &Env) -> Runtime {
    fs::create_dir_all(e.store()).unwrap();
    fs::set_permissions(e.store(), fs::Permissions::from_mode(0o700)).unwrap();
    let rt = Runtime::bootstrap(e.cfg()).unwrap();
    rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    let v = Zeroizing::new(b"SYNTHETIC-ERASE-CONFIRM-root-5a1f".to_vec());
    rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", v)
        .unwrap();
    rt
}

/// A source under the operator seal service, and a target with its own KEK.
fn operator_source(e: &Env, cfg: impl FnOnce(&mut Config)) -> Runtime {
    let rt = stocked(e);
    rt.seal_migrate(ADMIN, &SealTarget::Operator { socket: e.socket() })
        .unwrap();
    drop(rt);
    let mut c = e.operator_cfg();
    cfg(&mut c);
    let rt = Runtime::open(c).unwrap().0;
    let _ = rt.confirm_reconcile(RESPONDER);
    rt
}

fn target() -> Env {
    let t = env("ert-");
    SoftwareSeal::create(&t.dir.path().join("kek")).unwrap();
    t
}

fn tcfg(t: &Env) -> Config {
    let mut c = t.cfg();
    c.dir = t.dir.path().to_path_buf();
    c.kek_dir = t.dir.path().join("kek");
    c
}

/// Begin, export and receive. Returns the target and the activation receipt.
fn received(src: &Runtime, t: &Env) -> (Runtime, Vec<u8>) {
    let begin = src.migrate_begin(ADMIN).unwrap();
    let session = TargetSession::new().unwrap();
    let bundle = src.migrate_export(ADMIN, session.public()).unwrap();
    let (tgt, report) = Runtime::migrate_receive(tcfg(t), ADMIN, &bundle, session, &begin).unwrap();
    (tgt, report.activation_receipt)
}

fn erase_faults(r: Result<Vec<u8>, Refusal>) -> VaultFault {
    match r {
        Err(Refusal::Vault(f)) => f,
        other => panic!("expected a vault fault, got {other:?}"),
    }
}

/// The outcomes of every `MigrationErase` audit record, in order.
fn erase_outcomes(cfg: &Config) -> Vec<u16> {
    let mut out = Vec::new();
    crate::journal::replay_readonly(&cfg.journal_path(), |_, a| {
        if let Some(sa) = a {
            if let Ok(rec) = crate::audit::AuditRecord::decode(&sa.bytes) {
                if rec.action == AuditAction::MigrationErase as u8 {
                    out.push(rec.outcome);
                }
            }
        }
        Ok(())
    })
    .unwrap();
    out
}

/// The old instance with its real binding: what a copy of the old vault needs.
fn old_instance_seals(e: &Env) -> bool {
    let inst = operator_seal::load_instance(&e.store(), false).unwrap();
    let seal = OperatorSeal::connect_unix(&e.socket(), inst, unsafe { libc::getuid() }).unwrap();
    let binding = Binding {
        store_id: STORE,
        store_incarnation: 1,
        key_id: [3; 16],
        epoch: seal.epoch(),
        config_digest: seal.config_digest(),
    };
    seal.seal(b"probe", &binding).is_ok()
}

#[test]
fn a_dead_seal_service_leaves_the_source_erased_with_no_receipt_until_the_revoke_is_observed() {
    let e = env("ers-");
    let svc = e.start_service();
    let src = operator_source(&e, |_| {});
    let t = target();
    let (tgt, act) = received(&src, &t);
    assert!(
        old_instance_seals(&e),
        "the instance is live before the erase"
    );
    svc.stop();

    // The service is down: no receipt, a named refusal, the store stays erased.
    assert_eq!(
        erase_faults(src.migrate_erase(ADMIN, &act)),
        VaultFault::EraseIncomplete
    );
    assert_eq!(src.migration_standing().unwrap(), MigrationStanding::Erased);
    assert_eq!(
        erase_faults(src.migrate_erase_receipt(ADMIN, &act)),
        VaultFault::EraseIncomplete
    );
    assert!(!e.store().join(VAULT_FILE).exists());
    assert_eq!(
        erase_outcomes(&e.operator_cfg()),
        vec![
            OUTCOME_ALLOWED_DEVELOPMENT_RESET,
            OUTCOME_ERASE_INCOMPLETE,
            OUTCOME_ERASE_INCOMPLETE
        ]
    );
    // The target cannot activate: it has no receipt.
    assert!(tgt.migrate_activate(ADMIN, b"").is_err());

    // The service returns: the retry revokes, observes it, and issues the receipt.
    let _svc = e.start_service();
    let receipt = src.migrate_erase_receipt(ADMIN, &act).unwrap();
    tgt.migrate_activate(ADMIN, &receipt).unwrap();
    assert!(!old_instance_seals(&e), "the old instance seals nothing");
    let inst = operator_seal::load_instance(&e.store(), false).unwrap();
    let probe = OperatorSeal::connect_unix(&e.socket(), inst, unsafe { libc::getuid() }).unwrap();
    assert_eq!(probe.confirm_revoked(), Ok(true));
}

#[test]
fn a_restart_with_the_service_down_keeps_the_store_erased_and_the_retry_works_later() {
    let e = env("err-");
    let svc = e.start_service();
    let src = operator_source(&e, |_| {});
    let t = target();
    let (_tgt, act) = received(&src, &t);
    svc.stop();
    assert!(src.migrate_erase(ADMIN, &act).is_err());
    drop(src);
    // Start finishes what it can and does not fail on a dead service.
    let (src, _) = Runtime::open(e.operator_cfg()).unwrap();
    assert_eq!(src.migration_standing().unwrap(), MigrationStanding::Erased);
    assert!(src.migrate_erase_receipt(ADMIN, &act).is_err());
    let _svc = e.start_service();
    src.migrate_erase_receipt(ADMIN, &act).unwrap();
    assert!(!old_instance_seals(&e));
}

#[test]
fn a_live_service_erases_and_the_receipt_follows_the_observed_revoke() {
    let e = env("erl-");
    let _svc = e.start_service();
    let src = operator_source(&e, |_| {});
    let t = target();
    let (tgt, act) = received(&src, &t);
    let receipt = src.migrate_erase(ADMIN, &act).unwrap();
    assert!(!old_instance_seals(&e));
    tgt.migrate_activate(ADMIN, &receipt).unwrap();
    assert_eq!(
        erase_outcomes(&e.operator_cfg()),
        vec![OUTCOME_ALLOWED_DEVELOPMENT_RESET]
    );
}

#[test]
fn defeat_ignoring_the_revoke_issues_a_receipt_with_the_instance_still_live() {
    let e = env("erd-");
    let svc = e.start_service();
    let src = operator_source(&e, |c| c.defeat_erase_ignores_revoke = true);
    let t = target();
    let (_tgt, act) = received(&src, &t);
    svc.stop();
    let _svc = e.start_service();
    // The defeated build issues the receipt and never revoked: a copy of the
    // old vault still unwraps. The real build refuses in the tests above.
    assert!(src.migrate_erase(ADMIN, &act).is_ok());
    assert!(old_instance_seals(&e), "the instance is still live");
}

#[test]
fn an_unlink_failure_on_the_software_kek_path_is_reported_and_retried() {
    let e = env("erk-");
    let src = stocked(&e);
    let t = target();
    let (tgt, act) = received(&src, &t);
    let kek_dir = e.store().join("kek");
    // A directory that cannot be written keeps the KEK file from unlinking.
    fs::set_permissions(&kek_dir, fs::Permissions::from_mode(0o500)).unwrap();
    assert_eq!(
        erase_faults(src.migrate_erase(ADMIN, &act)),
        VaultFault::EraseIncomplete
    );
    assert!(kek_dir.join(KEK_FILE).exists());
    assert_eq!(
        erase_outcomes(&e.cfg()),
        vec![OUTCOME_ALLOWED_DEVELOPMENT_RESET, OUTCOME_ERASE_INCOMPLETE]
    );
    fs::set_permissions(&kek_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let receipt = src.migrate_erase_receipt(ADMIN, &act).unwrap();
    assert!(!kek_dir.join(KEK_FILE).exists());
    tgt.migrate_activate(ADMIN, &receipt).unwrap();
}

/// ADR 0010: an erase that did not finish and cannot be recorded is
/// `JournalFault` at both calls, and each record is owed.
#[test]
fn an_unfinished_erase_the_journal_cannot_record_is_journal_fault_and_owed() {
    let e = env("erj-");
    let src = stocked(&e);
    let t = target();
    let (_tgt, act) = received(&src, &t);
    let kek_dir = e.store().join("kek");
    fs::set_permissions(&kek_dir, fs::Permissions::from_mode(0o500)).unwrap();
    // The erase itself is journaled, and its unfinished record is not.
    src.journal_appends_left(1);
    assert_eq!(src.migrate_erase(ADMIN, &act), Err(Refusal::JournalFault));
    // The journal writes again: the owed record is written first.
    src.journal_appends_left(u64::MAX);
    src.require_recorded().unwrap();
    assert_eq!(
        erase_outcomes(&e.cfg()),
        vec![OUTCOME_ALLOWED_DEVELOPMENT_RESET, OUTCOME_ERASE_INCOMPLETE]
    );
    src.journal_appends_left(0);
    assert_eq!(
        src.migrate_erase_receipt(ADMIN, &act),
        Err(Refusal::JournalFault)
    );
    src.journal_appends_left(u64::MAX);
    src.require_recorded().unwrap();
    assert_eq!(
        erase_outcomes(&e.cfg()),
        vec![
            OUTCOME_ALLOWED_DEVELOPMENT_RESET,
            OUTCOME_ERASE_INCOMPLETE,
            OUTCOME_ERASE_INCOMPLETE
        ]
    );
    fs::set_permissions(&kek_dir, fs::Permissions::from_mode(0o700)).unwrap();
}
