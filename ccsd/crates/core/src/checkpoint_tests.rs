//! External checkpoint tests (ADR 0031): every commit publishes, restore reads
//! freshness from the store, an older backup is refused, and no reachable
//! checkpoint never proves freshness. The store here is an in-memory model of
//! the real service (`ccsd-audit`), with the same chain and live-head rules.

use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Mutex;

use super::*;
use crate::checkpoint::{
    Checkpoint, CheckpointBody, CheckpointError, CheckpointSetup, CheckpointSigner,
    CheckpointStore, SignedCheckpoint,
};

const SEED: [u8; 32] = [5; 32];

struct MemStore {
    signer: CheckpointSigner,
    chain: Mutex<Vec<SignedCheckpoint>>,
    head: Mutex<(u64, [u8; 32])>,
    down: AtomicBool,
}

impl MemStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            signer: CheckpointSigner::from_seed(&SEED).unwrap(),
            chain: Mutex::new(vec![]),
            head: Mutex::new((0, [0; 32])),
            down: AtomicBool::new(false),
        })
    }

    fn up(&self) -> Result<(), CheckpointError> {
        if self.down.load(AtomicOrdering::SeqCst) {
            Err(CheckpointError::Unavailable)
        } else {
            Ok(())
        }
    }

    fn all(&self) -> Vec<Checkpoint> {
        let c = self.chain.lock().unwrap();
        c.iter().map(|s| s.checkpoint().unwrap()).collect()
    }
}

impl CheckpointStore for MemStore {
    fn publish(&self, body: &CheckpointBody) -> Result<u64, CheckpointError> {
        self.up()?;
        let mut c = self.chain.lock().unwrap();
        let mut h = self.head.lock().unwrap();
        if c.len() as u64 != h.0 {
            return Err(CheckpointError::Stale);
        }
        let seq = c.len() as u64 + 1;
        let prev = c.last().map_or([0; 32], |s| s.hash());
        let s = self.signer.sign(&Checkpoint {
            seq,
            prev,
            body: *body,
        });
        *h = (seq, s.hash());
        c.push(s);
        Ok(seq)
    }

    fn newest(&self, _: [u8; 16]) -> Result<Option<SignedCheckpoint>, CheckpointError> {
        self.up()?;
        let c = self.chain.lock().unwrap();
        let h = self.head.lock().unwrap();
        match c.last() {
            None if h.0 == 0 => Ok(None),
            Some(s) if h.0 == c.len() as u64 && h.1 == s.hash() => Ok(Some(s.clone())),
            _ => Err(CheckpointError::Stale),
        }
    }
}

fn setup(s: &Arc<MemStore>, hardened: bool) -> CheckpointSetup {
    CheckpointSetup {
        store: s.clone(),
        verifier_key: s.signer.public_key(),
        hardened,
    }
}

fn cfg_of(e: &Env, s: &Arc<MemStore>, hardened: bool) -> Config {
    let mut c = e.cfg();
    c.checkpoint = Some(setup(s, hardened));
    c
}

/// A primary with a checkpoint store: init, one import and a backup. Returns
/// the env, the runtime and the backup.
fn primary(s: &Arc<MemStore>) -> (Env, Runtime, std::path::PathBuf, BackupInfo) {
    let e = env();
    let rt = Runtime::bootstrap(cfg_of(&e, s, false)).unwrap();
    rt.apply_policy(ADMIN, &std_policy(1).encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", value(ROOT))
        .unwrap();
    let backup = e.path("backup.vault");
    let info = rt.backup_vault(ADMIN, &backup).unwrap();
    (e, rt, backup, info)
}

fn target(e: &Env, s: &Arc<MemStore>, hardened: bool) -> (Env, Config) {
    let t = env();
    std::fs::create_dir(t.path("kek")).unwrap();
    std::fs::set_permissions(t.path("kek"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(e.path("kek/software.kek"), t.path("kek/software.kek")).unwrap();
    let c = cfg_of(&t, s, hardened);
    (t, c)
}

fn request_with(f: Freshness) -> RestoreRequest {
    RestoreRequest {
        uid: ADMIN,
        evidence: FencingEvidence::DevelopmentUnfenced,
        freshness: f,
        prior_latch: PriorLatch::Unavailable,
        prior_seal_instance: None,
    }
}

fn fault(r: Result<(Runtime, RestoreReport), Refusal>) -> VaultFault {
    match r {
        Err(Refusal::Vault(f)) => f,
        Err(o) => panic!("expected a vault fault, got {o:?}"),
        Ok(_) => panic!("restore succeeded"),
    }
}

#[test]
fn every_vault_commit_publishes_a_signed_checkpoint() {
    let s = MemStore::new();
    let (_e, rt, _b, info) = primary(&s);
    // init (1) and the import (2): one checkpoint each, chained.
    let all = s.all();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].seq, 1);
    assert_eq!(all[0].prev, [0; 32]);
    assert_eq!(all[1].seq, 2);
    assert_eq!(all[1].prev, s.chain.lock().unwrap()[0].hash());
    let last = all[1].body;
    assert_eq!(last.store_id, STORE);
    assert_eq!(last.incarnation, 1);
    assert_eq!(last.vault_counter, info.counter);
    assert_eq!(last.manifest_hash, info.manifest_hash);
    assert_ne!(last.policy_hash, [0; 32]);
    assert_ne!(last.audit_head, [0; 32]);
    assert!(s
        .chain
        .lock()
        .unwrap()
        .iter()
        .all(|c| c.verify(&s.signer.public_key())));
    // One more commit, one more checkpoint, with a higher counter.
    rt.import_secret(ADMIN, APP, "/app/db", 1, "prov-a", value(ROOT2))
        .unwrap();
    let all = s.all();
    assert_eq!(all.len(), 3);
    assert!(all[2].body.vault_counter > last.vault_counter);
    assert!(all[2].body.audit_seq > last.audit_seq);
}

#[test]
fn a_fresh_backup_restores_with_freshness_read_from_the_store() {
    let s = MemStore::new();
    let (e, _rt, backup, _info) = primary(&s);
    let (_t, c) = target(&e, &s, true);
    let (_rt, report) = Runtime::restore(c, &backup, request_with(Freshness::External)).unwrap();
    assert!(report.freshness_proven);
    // The restore's own commit published a checkpoint of the new incarnation.
    let last = s.all().pop().unwrap();
    assert_eq!(last.body.incarnation, report.new_incarnation);
    assert_eq!(last.body.vault_counter, report.vault_counter);
}

#[test]
fn a_backup_older_than_the_newest_checkpoint_is_refused_as_rolled_back() {
    let s = MemStore::new();
    let (e, rt, backup, _info) = primary(&s);
    // The store commits again after the backup. The checkpoint moves on.
    rt.import_secret(ADMIN, APP, "/app/db", 1, "prov-a", value(ROOT2))
        .unwrap();
    let (t, c) = target(&e, &s, true);
    assert_eq!(
        fault(Runtime::restore(
            c,
            &backup,
            request_with(Freshness::External)
        )),
        VaultFault::StaleBackup
    );
    assert!(!t.path("journal.log").exists());
}

#[test]
fn no_reachable_checkpoint_refuses_and_never_claims_continuity() {
    let s = MemStore::new();
    let (e, _rt, backup, _info) = primary(&s);
    // The store is down.
    s.down.store(true, AtomicOrdering::SeqCst);
    let (t, c) = target(&e, &s, true);
    assert_eq!(
        fault(Runtime::restore(
            c,
            &backup,
            request_with(Freshness::External)
        )),
        VaultFault::CheckpointUnavailable
    );
    assert!(!t.path("journal.log").exists());
    // The store never published.
    let empty = MemStore::new();
    let (_t, c) = target(&e, &empty, true);
    assert_eq!(
        fault(Runtime::restore(
            c,
            &backup,
            request_with(Freshness::External)
        )),
        VaultFault::CheckpointUnavailable
    );
    // No store is configured at all.
    let t2 = env();
    std::fs::create_dir(t2.path("kek")).unwrap();
    std::fs::set_permissions(t2.path("kek"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(e.path("kek/software.kek"), t2.path("kek/software.kek")).unwrap();
    assert_eq!(
        fault(Runtime::restore(
            t2.cfg(),
            &backup,
            request_with(Freshness::External)
        )),
        VaultFault::CheckpointUnavailable
    );
    // A forged checkpoint (another key) is refused too.
    let s2 = MemStore::new();
    let other = CheckpointSigner::from_seed(&[6; 32]).unwrap();
    let (_t, mut c) = target(&e, &s, true);
    s.down.store(false, AtomicOrdering::SeqCst);
    c.checkpoint.as_mut().unwrap().verifier_key = other.public_key();
    assert_eq!(
        fault(Runtime::restore(
            c,
            &backup,
            request_with(Freshness::External)
        )),
        VaultFault::CheckpointUnavailable
    );
    drop(s2);
}

#[test]
fn a_hardened_restore_takes_no_caller_value_and_development_reset_reports_unproven() {
    let s = MemStore::new();
    let (e, _rt, backup, info) = primary(&s);
    for f in [
        Freshness::DevelopmentReset,
        Freshness::Checkpoint {
            incarnation: info.incarnation,
            counter: 0,
            manifest_hash: info.manifest_hash,
        },
    ] {
        let (_t, c) = target(&e, &s, true);
        assert_eq!(
            fault(Runtime::restore(c, &backup, request_with(f))),
            VaultFault::FreshnessRequired
        );
    }
    // Development: the explicit reset restores and says freshness is unproven.
    let (_t, c) = target(&e, &s, false);
    let (_rt, report) =
        Runtime::restore(c, &backup, request_with(Freshness::DevelopmentReset)).unwrap();
    assert!(!report.freshness_proven);
}

#[test]
fn a_sink_put_back_to_an_older_state_is_stale_and_refuses_the_restore() {
    let s = MemStore::new();
    let (e, rt, backup, _info) = primary(&s);
    rt.import_secret(ADMIN, APP, "/app/db", 1, "prov-a", value(ROOT2))
        .unwrap();
    // The attacker puts the sink back to its state before the last commit and
    // takes the older backup, which now looks as fresh as the sink.
    s.chain.lock().unwrap().pop();
    let (_t, c) = target(&e, &s, true);
    assert_eq!(
        fault(Runtime::restore(
            c,
            &backup,
            request_with(Freshness::External)
        )),
        VaultFault::CheckpointUnavailable
    );
}

#[test]
fn an_unpublished_commit_refuses_a_backup_until_it_is_published() {
    let s = MemStore::new();
    let (e, rt, _backup, _info) = primary(&s);
    s.down.store(true, AtomicOrdering::SeqCst);
    // The commit stands.
    rt.import_secret(ADMIN, APP, "/app/db", 1, "prov-a", value(ROOT2))
        .unwrap();
    let b2 = e.path("b2.vault");
    assert_eq!(
        rt.backup_vault(ADMIN, &b2),
        Err(Refusal::Vault(VaultFault::CheckpointUnpublished))
    );
    s.down.store(false, AtomicOrdering::SeqCst);
    let info = rt.backup_vault(ADMIN, &b2).unwrap();
    assert_eq!(s.all().pop().unwrap().body.vault_counter, info.counter);
}
