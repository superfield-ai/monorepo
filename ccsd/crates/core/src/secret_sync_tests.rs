//! Unit tests of the secret sync (ADR 0041): two runtimes in one process, the
//! offer, export and import driven by hand, and frames built by the test where
//! a rule needs a frame no honest source sends.
//!
//! Values are synthetic markers. No assertion message formats one.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use ccsd_protocol::sync_wire::{
    SyncCommittedWire, SyncEntryWire, SyncExportWire, SyncExportedWire, SyncImportWire,
    SyncOfferRequestWire, SyncOfferWire, SYNC_ENTRY_HASH_VALUE, SYNC_ENTRY_VALUE, SYNC_EXPORT_RUN,
    SYNC_OFFER_NEW,
};
use ring::{agreement, rand::SystemRandom};

use super::*;
use crate::audit::AuditRecord;
use crate::platform::Profile;
use crate::policy::tests::policy;
use crate::receipt::{PinnedKey, ReceiptIssuer, Trust};

const SRC: [u8; 16] = [1; 16];
const DST: [u8; 16] = [2; 16];
const ADMIN: u32 = 2;
const APP: u32 = 1000;
const OTHER: u32 = 1001;
const PREFIX: &str = "/x/staging";
const A: &str = "/x/staging/a";
const B: &str = "/x/staging/b";
const VA: &[u8] = b"SYNTHETIC-SYNC-VALUE-a-7f3c";
const VB: &[u8] = b"SYNTHETIC-SYNC-VALUE-b-91d0";
const SHIPPER: u32 = 3;
const KEY_ID: [u8; 16] = [4; 16];

struct Store {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    id: [u8; 16],
    receipts: bool,
}

fn store(id: [u8; 16]) -> Store {
    Store {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
        id,
        receipts: false,
    }
}

impl Store {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), self.id);
        c.admins = BTreeSet::from([ADMIN]);
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c.receipts = self.receipts.then(|| ReceiptSetup {
            pinned: vec![PinnedKey {
                key_id: KEY_ID,
                public_key: ReceiptIssuer::from_seed(&[5; 32], KEY_ID)
                    .unwrap()
                    .public_key(),
            }],
            trust: Trust::Receipts,
            profile: Profile::Development,
            shippers: BTreeSet::from([SHIPPER]),
            verifiers: BTreeSet::new(),
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_trust_unsigned_ack: false,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_skip_hash_match: false,
            #[cfg(feature = "test-defeat-receipt-trust")]
            defeat_keep_pins: Vec::new(),
        });
        c
    }

    fn start(&self, cfg: Config) -> Runtime {
        let rt = Runtime::bootstrap(cfg).unwrap();
        let mut p = policy(vec![]);
        p.store_id = self.id;
        rt.apply_policy(ADMIN, &p.encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        rt
    }

    fn rt(&self) -> Runtime {
        self.start(self.cfg())
    }

    fn records(&self) -> Vec<AuditRecord> {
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

fn val(v: &[u8]) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(v.to_vec())
}

fn stocked_source() -> (Store, Runtime) {
    let s = store(SRC);
    let rt = s.rt();
    rt.store_static_secret(ADMIN, APP, A, val(VA)).unwrap();
    rt.store_static_secret(ADMIN, APP, B, val(VB)).unwrap();
    (s, rt)
}

fn counter(rt: &Runtime) -> u64 {
    rt.inner.lock().unwrap().vault.as_ref().unwrap().counter
}

/// The active value of `path`, opened in this test only.
fn value(rt: &Runtime, path: &str) -> Option<Vec<u8>> {
    let g = rt.inner.lock().unwrap();
    let v = g.vault.as_ref().unwrap();
    let e = v.latest_active(path)?;
    Some(v.open_entry(g.seal.as_ref().unwrap(), e).unwrap().to_vec())
}

fn offer(dst: &Runtime) -> SyncOfferWire {
    dst.sync_offer(
        ADMIN,
        &SyncOfferRequestWire {
            prefix: PREFIX.into(),
            mode: SYNC_OFFER_NEW,
            key_hash: [0; 32],
        },
    )
    .unwrap()
}

fn export_as(
    src: &Runtime,
    uid: u32,
    offer: &SyncOfferWire,
) -> Result<(SyncExportedWire, Vec<SyncEntryWire>), Refusal> {
    let x = SyncExportWire {
        offer: offer.clone(),
        prefix: PREFIX.into(),
        revive: Vec::new(),
        mode: SYNC_EXPORT_RUN,
        bundle: Vec::new(),
    };
    match src.sync_export(uid, &x)? {
        SyncExportReply::Exported(h, e) => Ok((h, e)),
        _ => panic!("not an export"),
    }
}

fn import_as(
    dst: &Runtime,
    uid: u32,
    offer: &SyncOfferWire,
    exported: &SyncExportedWire,
    entries: Vec<SyncEntryWire>,
) -> Result<SyncCommittedWire, Refusal> {
    let key_hash = sync_key_hash(&offer.public_key);
    dst.sync_import_begin(
        uid,
        SyncImportWire {
            key_hash,
            source_store_id: exported.store_id,
            source_incarnation: exported.incarnation,
            sender_public: exported.sender_public.clone(),
            owner_uid: APP,
            adopt: false,
            accept_source_incarnation: 0,
            revive: Vec::new(),
            count: entries.len() as u64,
        },
    )?;
    for e in entries {
        dst.sync_import_entry(uid, &key_hash, e)?;
    }
    dst.sync_commit(uid, &key_hash)
}

fn sync(src: &Runtime, dst: &Runtime) -> Result<SyncCommittedWire, Refusal> {
    let o = offer(dst);
    let (h, e) = export_as(src, ADMIN, &o)?;
    import_as(dst, ADMIN, &o, &h, e)
}

/// Frames a source at (`store`, `incarnation`) could send to `offer`, built
/// by the test.
fn forge(
    offer: &SyncOfferWire,
    store: [u8; 16],
    incarnation: u64,
    rows: &[(&str, u64, &[u8])],
) -> (SyncExportedWire, Vec<SyncEntryWire>) {
    let rows: Vec<(&str, u64, u8, &[u8])> = rows
        .iter()
        .map(|(p, v, value)| (*p, *v, SYNC_ENTRY_VALUE, *value))
        .collect();
    forge_kinds(offer, store, incarnation, &rows)
}

/// As [`forge`], with each row's kind named.
fn forge_kinds(
    offer: &SyncOfferWire,
    store: [u8; 16],
    incarnation: u64,
    rows: &[(&str, u64, u8, &[u8])],
) -> (SyncExportedWire, Vec<SyncEntryWire>) {
    let rng = SystemRandom::new();
    let private = agreement::EphemeralPrivateKey::generate(&agreement::X25519, &rng).unwrap();
    let public = private.compute_public_key().unwrap().as_ref().to_vec();
    let b = Binding {
        source_store: store,
        source_incarnation: incarnation,
        target_store: offer.store_id,
        target_incarnation: offer.incarnation,
        target_public: offer.public_key.clone(),
        source_public: public.clone(),
    };
    let key = agreement::agree_ephemeral(
        private,
        &agreement::UnparsedPublicKey::new(&agreement::X25519, &offer.public_key),
        |s| transport_key(s, &b),
    )
    .unwrap();
    let entries = rows
        .iter()
        .map(|(p, v, kind, value)| seal_entry(&key, p, *v, *kind, value).unwrap())
        .collect();
    let h = SyncExportedWire {
        store_id: store,
        incarnation,
        sender_public: public,
        count: rows.len() as u64,
    };
    (h, entries)
}

#[test]
fn a_sync_copies_the_set_and_a_second_one_writes_nothing() {
    let (_s, src) = stocked_source();
    let d = store(DST);
    let dst = d.rt();
    let before = counter(&dst);
    let c = sync(&src, &dst).unwrap();
    assert_eq!((c.installed, c.retired), (2, 0));
    // One commit for the whole set.
    assert_eq!(counter(&dst), before + 1);
    assert_eq!(value(&dst, A).as_deref(), Some(VA));
    assert_eq!(value(&dst, B).as_deref(), Some(VB));
    let c = sync(&src, &dst).unwrap();
    assert_eq!((c.installed, c.retired), (0, 0));
    assert_eq!(counter(&dst), before + 1);
    // The target audit: one commit record and one per path.
    let recs = d.records();
    let count = |a: AuditAction| recs.iter().filter(|r| r.action == a as u8).count();
    assert_eq!(count(AuditAction::SyncImport), 1);
    assert_eq!(count(AuditAction::SyncEntry), 2);
}

#[test]
fn the_version_floor_refuses_a_lower_pair_and_skips_an_equal_one() {
    let (_s, src) = stocked_source();
    src.store_static_secret(ADMIN, APP, A, val(b"SYNTHETIC-SYNC-VALUE-a2"))
        .unwrap();
    let d = store(DST);
    let dst = d.rt();
    sync(&src, &dst).unwrap();
    let before = counter(&dst);
    // A lower pair for A, beside a new path: the whole import is refused.
    let o = offer(&dst);
    let c = "/x/staging/c";
    let (h, e) = forge(&o, SRC, 1, &[(A, 1, VA), (c, 1, VB)]);
    assert_eq!(
        import_as(&dst, ADMIN, &o, &h, e),
        Err(Refusal::Sync(SyncFault::VersionFloor))
    );
    assert_eq!(counter(&dst), before);
    assert_eq!(value(&dst, c), None);
    assert_eq!(
        value(&dst, A).as_deref(),
        Some(&b"SYNTHETIC-SYNC-VALUE-a2"[..])
    );
    // The equal pair is a no-op: no commit, the value unchanged.
    let o = offer(&dst);
    let (h, e) = forge(&o, SRC, 1, &[(A, 2, b"SYNTHETIC-OTHER")]);
    let done = import_as(&dst, ADMIN, &o, &h, e).unwrap();
    assert_eq!((done.installed, done.retired), (0, 0));
    assert_eq!(counter(&dst), before);
    assert_eq!(
        value(&dst, A).as_deref(),
        Some(&b"SYNTHETIC-SYNC-VALUE-a2"[..])
    );
}

#[test]
fn a_low_order_key_is_refused() {
    let (_s, src) = stocked_source();
    let d = store(DST);
    let dst = d.rt();
    // An offer that carries the all-zero point: the shared secret is zero.
    let mut o = offer(&dst);
    let good = o.clone();
    o.public_key = vec![0; 32];
    assert_eq!(
        export_as(&src, ADMIN, &o).err(),
        Some(Refusal::Sync(SyncFault::BadKey))
    );
    o.public_key = vec![0; 31];
    assert_eq!(
        export_as(&src, ADMIN, &o).err(),
        Some(Refusal::Sync(SyncFault::BadKey))
    );
    // An export header that carries it toward the target.
    let (mut h, e) = export_as(&src, ADMIN, &good).unwrap();
    h.sender_public = vec![0; 32];
    let before = counter(&dst);
    assert_eq!(
        import_as(&dst, ADMIN, &good, &h, e),
        Err(Refusal::Sync(SyncFault::BadKey))
    );
    assert_eq!(counter(&dst), before);
}

#[test]
fn a_replayed_or_relabelled_frame_does_not_open() {
    let (_s, src) = stocked_source();
    let d = store(DST);
    let dst = d.rt();
    let before = counter(&dst);
    let refused = Err(Refusal::Sync(SyncFault::TransportOpen));
    // Replayed under another offer: another one-time key.
    let o1 = offer(&dst);
    let (h1, e1) = export_as(&src, ADMIN, &o1).unwrap();
    let o2 = offer(&dst);
    assert_eq!(import_as(&dst, ADMIN, &o2, &h1, e1.clone()), refused);
    // Path swapped.
    let o3 = offer(&dst);
    let (h3, mut e3) = export_as(&src, ADMIN, &o3).unwrap();
    let p0 = e3[0].path.clone();
    e3[0].path = e3[1].path.clone();
    e3[1].path = p0;
    assert_eq!(import_as(&dst, ADMIN, &o3, &h3, e3), refused);
    // Version swapped.
    let o4 = offer(&dst);
    let (h4, mut e4) = export_as(&src, ADMIN, &o4).unwrap();
    e4[0].source_version += 1;
    assert_eq!(import_as(&dst, ADMIN, &o4, &h4, e4), refused);
    // Sealed toward another target store ID.
    let o5 = offer(&dst);
    let mut other = o5.clone();
    other.store_id = [7; 16];
    let (h5, e5) = export_as(&src, ADMIN, &other).unwrap();
    assert_eq!(import_as(&dst, ADMIN, &o5, &h5, e5), refused);
    assert_eq!(counter(&dst), before);
    assert_eq!(value(&dst, A), None);
    assert_eq!(value(&dst, B), None);
    // A used offer is gone: its frames do not import twice.
    let o6 = offer(&dst);
    let (h6, e6) = export_as(&src, ADMIN, &o6).unwrap();
    import_as(&dst, ADMIN, &o6, &h6, e6.clone()).unwrap();
    assert_eq!(
        import_as(&dst, ADMIN, &o6, &h6, e6),
        Err(Refusal::Sync(SyncFault::OfferExpired))
    );
}

#[test]
fn the_target_refuses_an_import_past_the_vault_cap() {
    let (_s, src) = stocked_source();
    let d = store(DST);
    let dst = d.rt();
    {
        let mut g = dst.inner.lock().unwrap();
        let v = g.vault.as_mut().unwrap();
        let n = MAX_ENTRIES - v.len() - 1;
        v.pad_retired(n);
    }
    let before = counter(&dst);
    assert_eq!(sync(&src, &dst), Err(Refusal::Sync(SyncFault::VaultFull)));
    assert_eq!(counter(&dst), before);
    assert_eq!(value(&dst, A), None);
}

#[test]
fn the_source_refuses_a_set_over_the_entry_cap_before_any_frame() {
    let s = store(SRC);
    let src = s.rt();
    {
        let mut g = src.inner.lock().unwrap();
        let v = g.vault.as_mut().unwrap();
        v.pad_static(PREFIX, MAX_SYNC_ENTRIES + 1, APP);
    }
    let d = store(DST);
    let dst = d.rt();
    let o = offer(&dst);
    let exports = |r: &[AuditRecord]| {
        r.iter()
            .filter(|r| r.action == AuditAction::SyncExport as u8 && r.outcome == OUTCOME_ALLOWED)
            .count()
    };
    assert_eq!(
        export_as(&src, ADMIN, &o).err(),
        Some(Refusal::Sync(SyncFault::SetOverCap))
    );
    assert_eq!(exports(&s.records()), 0);
}

#[test]
fn the_audit_gate_refuses_an_export() {
    let mut s = store(SRC);
    s.receipts = true;
    let src = s.rt();
    src.store_static_secret(ADMIN, APP, A, val(VA)).unwrap();
    let d = store(DST);
    let dst = d.rt();
    let o = offer(&dst);
    // Past the retention deadline with no receipt.
    s.time.fetch_add(70, Ordering::SeqCst);
    let before = s.records().len();
    assert_eq!(
        export_as(&src, ADMIN, &o).err(),
        Some(Refusal::AuditDeadline)
    );
    let recs = s.records();
    let refused: Vec<_> = recs[before..]
        .iter()
        .filter(|r| r.action == AuditAction::SyncExport as u8)
        .collect();
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].outcome, refusal_code(&Refusal::AuditDeadline));
}

#[test]
fn only_an_administrator_syncs_and_each_refusal_is_audited() {
    let (s, src) = stocked_source();
    let d = store(DST);
    let dst = d.rt();
    let o = offer(&dst);
    assert_eq!(
        export_as(&src, OTHER, &o).err(),
        Some(Refusal::Unauthorized)
    );
    assert!(s
        .records()
        .iter()
        .any(|r| r.action == AuditAction::SyncExport as u8
            && r.principal_uid == OTHER
            && r.outcome == refusal_code(&Refusal::Unauthorized)));
    assert_eq!(
        dst.sync_offer(
            OTHER,
            &SyncOfferRequestWire {
                prefix: PREFIX.into(),
                mode: SYNC_OFFER_NEW,
                key_hash: [0; 32]
            }
        )
        .err(),
        Some(Refusal::Unauthorized)
    );
    let (h, e) = export_as(&src, ADMIN, &o).unwrap();
    let before = counter(&dst);
    assert_eq!(
        import_as(&dst, OTHER, &o, &h, e.clone()),
        Err(Refusal::Unauthorized)
    );
    assert!(d
        .records()
        .iter()
        .any(|r| r.action == AuditAction::SyncImport as u8
            && r.principal_uid == OTHER
            && r.outcome == refusal_code(&Refusal::Unauthorized)));
    assert_eq!(counter(&dst), before);
    // The defeat run: with the administrator check off the import lands, so
    // the refusal above is what keeps a non-administrator out.
    dst.shutdown_clean().unwrap();
    let mut cfg = d.cfg();
    cfg.defeat_operator_admin = true;
    let (dst, _) = Runtime::open(cfg).unwrap();
    let o = offer(&dst);
    let (h, e) = export_as(&src, ADMIN, &o).unwrap();
    import_as(&dst, OTHER, &o, &h, e).unwrap();
    assert_eq!(value(&dst, A).as_deref(), Some(VA));
}

#[test]
fn reserved_and_invalid_prefixes_are_refused_at_the_source() {
    for p in ["/ccsd", "/ccsd/signing-keys", "/melt/db", "/melt/db/x"] {
        assert_eq!(check_prefix(p), Err(SyncFault::ReservedPrefix), "{p}");
    }
    for p in ["/", "/x/*", "x/staging", "/x//y", ""] {
        assert_eq!(check_prefix(p), Err(SyncFault::BadPrefix), "{p}");
    }
    assert_eq!(check_prefix("/x/staging"), Ok(()));
    assert_eq!(check_prefix("/ccsdx"), Ok(()));
    // A hand-built frame reaches the source core and is refused there.
    let (_s, src) = stocked_source();
    let d = store(DST);
    let dst = d.rt();
    let o = offer(&dst);
    let x = SyncExportWire {
        offer: o,
        prefix: "/ccsd".into(),
        revive: Vec::new(),
        mode: SYNC_EXPORT_RUN,
        bundle: Vec::new(),
    };
    assert_eq!(
        src.sync_export(ADMIN, &x).err(),
        Some(Refusal::Sync(SyncFault::ReservedPrefix))
    );
    // Whole segments only.
    assert!(under("/x/staging", "/x/staging/k"));
    assert!(!under("/x/staging", "/x/staging-old/k"));
    assert!(!under("/x/staging", "/x/stagingk"));
    assert!(!under("/x/staging", "/x/staging"));
}

#[test]
fn a_sync_commit_owes_its_per_path_records_across_a_restart() {
    let (_s, src) = stocked_source();
    let d = store(DST);
    let dst = d.rt();
    sync(&src, &dst).unwrap();
    let entries = |d: &Store| {
        d.records()
            .iter()
            .filter(|r| r.action == AuditAction::SyncEntry as u8)
            .count()
    };
    assert_eq!(entries(&d), 2);
    dst.shutdown_clean().unwrap();
    // A restart with every record present writes none again.
    let (dst, _) = Runtime::open(d.cfg()).unwrap();
    assert_eq!(entries(&d), 2);
    assert_eq!(value(&dst, A).as_deref(), Some(VA));
}

/// Every test the ADR's finding table names exists under that name.
#[test]
fn the_adr_finding_table_names_existing_tests() {
    let root = std::path::Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak());
    let adr = std::fs::read_to_string(
        root.join("../../docs/adr/0041-operator-run-secret-sync-between-stores.md"),
    )
    .unwrap();
    let mut named = 0;
    for line in adr.lines().filter(|l| l.starts_with("| ")) {
        let Some(cell) = line.split('`').nth(1) else {
            continue;
        };
        let Some((module, name)) = cell.split_once("::") else {
            continue;
        };
        let file = if module == "secret_sync_tests" {
            root.join("src/secret_sync_tests.rs")
        } else {
            root.join(format!("tests/{module}.rs"))
        };
        let text = std::fs::read_to_string(&file)
            .unwrap_or_else(|_| panic!("{} is missing", file.display()));
        assert!(
            text.contains(&format!("fn {name}(")),
            "{module}::{name} is not a test"
        );
        named += 1;
    }
    assert!(named >= 41, "the table lost rows: {named}");
}

/// A fenced source refuses an export by name and sends nothing (ADR 0027,
/// ADR 0041). In a unit test because a fenced daemon needs the fencing roster
/// and seal service of `tests/ctl_restore_fencing_process.rs`; the process
/// test `secret_sync_process::store_state_refuses_an_export_and_an_import_by_name`
/// covers the other states.
#[test]
fn a_fenced_source_refuses_an_export() {
    use crate::fencing::{FenceConfig, FenceSigner, FencingMode, LocalItem1, Roster};
    use std::os::unix::fs::PermissionsExt;
    let (s, src) = stocked_source();
    let backup = s.dir.path().join("backup.vault");
    let info = src.backup_vault(ADMIN, &backup).unwrap();
    src.shutdown_clean().unwrap();
    let signer = |n: u8| FenceSigner::from_seed(&[n; 32], [n; 16]).unwrap();
    let fencing = FencingSetup {
        config: FenceConfig::new(
            Profile::Hardened,
            FencingMode::Infrastructure,
            vec![signer(11).pinned()],
            Roster {
                keys: (20..23).map(|n| signer(n).pinned()).collect(),
                threshold: 2,
            },
            900,
        ),
        item1: LocalItem1 {
            seal_peer: crate::operator_seal::SealPeer::own(),
            seal_socket: "/nonexistent/seal.sock".into(),
            provider_dir: "/nonexistent".into(),
            gateway_dir: "/nonexistent".into(),
        },
        old_instance: [0xaa; 16],
        new_instance: [0xbb; 16],
    };
    let t = store(SRC);
    let kek = t.dir.path().join("kek");
    std::fs::create_dir(&kek).unwrap();
    std::fs::set_permissions(&kek, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(
        s.dir.path().join("kek/software.kek"),
        kek.join("software.kek"),
    )
    .unwrap();
    let mut cfg = t.cfg();
    cfg.responders = BTreeSet::from([ADMIN]);
    cfg.fencing = Some(fencing);
    let (rt, _) = Runtime::restore(
        cfg,
        &backup,
        RestoreRequest {
            uid: ADMIN,
            evidence: FencingEvidence::TrustedInfrastructure,
            freshness: Freshness::Checkpoint {
                incarnation: info.incarnation,
                counter: info.counter,
                manifest_hash: info.manifest_hash,
            },
            prior_latch: PriorLatch::Path(s.dir.path().join("denial.latch")),
            prior_seal_instance: None,
        },
    )
    .unwrap();
    rt.confirm_reconcile(ADMIN).unwrap();
    let d = store(DST);
    let dst = d.rt();
    let o = offer(&dst);
    let fenced = Refusal::Fence(FenceFault::Fenced);
    assert_eq!(export_as(&rt, ADMIN, &o).err(), Some(fenced.clone()));
    // The names-and-versions read of `--check` is refused too.
    let list = SyncExportWire {
        offer: o.clone(),
        prefix: PREFIX.into(),
        revive: Vec::new(),
        mode: ccsd_protocol::sync_wire::SYNC_EXPORT_LIST,
        bundle: Vec::new(),
    };
    assert_eq!(rt.sync_export(ADMIN, &list).err(), Some(fenced));
    assert_eq!(value(&dst, A), None);
}

/// An accepted higher source incarnation that installs nothing is still
/// recorded: the next sync from it needs no second acceptance, and an export
/// from the old incarnation (a fenced old writer) is refused from then on.
#[test]
fn an_accepted_source_incarnation_is_recorded_when_nothing_changes() {
    let (_s, src) = stocked_source();
    let d = store(DST);
    let dst = d.rt();
    sync(&src, &dst).unwrap();
    let import = |accept: u64, incarnation: u64| {
        let o = offer(&dst);
        // The restored source holds the same versions: nothing to install.
        let (h, e) = forge(&o, SRC, incarnation, &[]);
        let key_hash = sync_key_hash(&o.public_key);
        dst.sync_import_begin(
            ADMIN,
            SyncImportWire {
                key_hash,
                source_store_id: h.store_id,
                source_incarnation: h.incarnation,
                sender_public: h.sender_public.clone(),
                owner_uid: APP,
                adopt: false,
                accept_source_incarnation: accept,
                revive: Vec::new(),
                count: e.len() as u64,
            },
        )?;
        dst.sync_commit(ADMIN, &key_hash)
    };
    assert_eq!(
        import(0, 2),
        Err(Refusal::Sync(SyncFault::SourceIncarnationNotAccepted))
    );
    let before = counter(&dst);
    let done = import(2, 2).unwrap();
    assert_eq!((done.installed, done.retired), (0, 0));
    // The acceptance is one commit, with no value changed.
    assert_eq!(counter(&dst), before + 1);
    assert_eq!(value(&dst, A).as_deref(), Some(VA));
    // The next sync at incarnation 2 needs no acceptance and writes nothing.
    assert!(import(0, 2).is_ok());
    assert_eq!(counter(&dst), before + 1);
    // The old incarnation is refused, with and without naming it.
    for accept in [0, 1] {
        assert_eq!(
            import(accept, 1),
            Err(Refusal::Sync(SyncFault::SourceIncarnationLower))
        );
    }
    let g = dst.inner.lock().unwrap();
    let v = g.vault.as_ref().unwrap();
    assert!(v.provenance.values().all(|p| p.source_incarnation == 2));
}

/// The restore hold and its defeat run. A synced entry whose last sync was
/// at another incarnation of this store is not released, and the test-only
/// `defeat_sync_restore_hold` releases it. The stamp is moved in memory here; `secret_sync_process::a_restored_target_holds_synced_entries_until_one_sync`
/// shows the same hold after a real `ccsd-ctl restore`.
#[test]
fn a_synced_entry_is_held_at_a_new_incarnation_and_the_defeat_releases_it() {
    use crate::policy::{Constraints, DeliveryMode, Rule, RuleKind, Selectors};
    let (_s, src) = stocked_source();
    let d = store(DST);
    let dst = Runtime::bootstrap(d.cfg()).unwrap();
    let mut p = policy(vec![Rule {
        id: "app".into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([crate::policy::Action::Release]),
            uids: BTreeSet::from([APP]),
            paths: BTreeSet::from([A.to_string()]),
            tiers: BTreeSet::from([0]),
        },
        constraints: Constraints {
            delivery_modes: Some(BTreeSet::from([DeliveryMode::SocketRelease])),
            ..Default::default()
        },
    }]);
    p.store_id = DST;
    dst.apply_policy(ADMIN, &p.encode()).unwrap();
    dst.init_vault(ADMIN).unwrap();
    sync(&src, &dst).unwrap();
    let released = |rt: &Runtime| rt.release_static_secret(APP, A).map(|_| ());
    assert_eq!(released(&dst), Ok(()));
    // As after a restore: the path's last sync was at another incarnation
    // of this store. (The vault's own incarnation binds every sealed entry,
    // so the test moves the provenance stamp instead.)
    dst.inner
        .lock()
        .unwrap()
        .vault
        .as_mut()
        .unwrap()
        .provenance
        .get_mut(A)
        .unwrap()
        .synced_incarnation += 1;
    assert_eq!(
        dst.release_static_secret(APP, A).err(),
        Some(Refusal::Vault(VaultFault::NoSuchSecret))
    );
    // Defeat run: without the hold the value is served at the new
    // incarnation before any sync confirmed it.
    dst.inner.lock().unwrap().cfg.defeat_sync_restore_hold = true;
    assert_eq!(released(&dst), Ok(()));
}

/// Whole segments and their defeat run: a plain string prefix would take
/// `/x/stagingk` and `/x/staging-old/k` into the set.
#[test]
fn the_prefix_matches_whole_segments_and_a_string_prefix_would_not() {
    for (path, inside) in [
        ("/x/staging/k", true),
        ("/x/staging/a/b", true),
        ("/x/staging", false),
        ("/x/stagingk", false),
        ("/x/staging-old/k", false),
    ] {
        assert_eq!(under(PREFIX, path), inside, "{path}");
    }
    // Defeat: the string test this replaces.
    assert!("/x/stagingk".starts_with(PREFIX));
    assert!("/x/staging-old/k".starts_with(PREFIX));
}

// ---- Tier 1 password-hash entries (ADR 0041, amended 15 December 2026) ------

const H: &str = "/x/staging/first-admin";
const VH: &[u8] = b"SYNTHETIC-SYNC-PASSWORD-h-5e21";

/// (tier, provider) of every version the runtime holds of `path`.
fn classes(rt: &Runtime, path: &str) -> Vec<(u8, String)> {
    let g = rt.inner.lock().unwrap();
    let v = g.vault.as_ref().unwrap();
    v.info(path)
        .into_iter()
        .map(|i| (i.tier, i.provider))
        .collect()
}

/// The set is Tier 0 static and Tier 1 password-hash entries only. Each
/// value row names its class, and the target keeps the tier and provider.
#[test]
fn the_set_holds_tier_0_static_and_tier_1_hash_entries_only() {
    assert_eq!(
        value_kind(STATIC_RELEASE_PROVIDER, 0),
        Some(SYNC_ENTRY_VALUE)
    );
    assert_eq!(
        value_kind(PASSWORD_HASH_PROVIDER, 1),
        Some(SYNC_ENTRY_HASH_VALUE)
    );
    for (provider, tier) in [
        (STATIC_RELEASE_PROVIDER, 1),
        (PASSWORD_HASH_PROVIDER, 0),
        (PASSWORD_HASH_PROVIDER, 2),
        ("melt-pg", 1),
        ("melt-pg", 0),
    ] {
        assert_eq!(value_kind(provider, tier), None, "{provider} at {tier}");
    }
    let (_s, src) = stocked_source();
    src.import_new_secret(ADMIN, APP, H, 1, PASSWORD_HASH_PROVIDER, val(VH))
        .unwrap();
    let t0 = "/x/staging/hash-at-tier-0";
    src.import_new_secret(ADMIN, APP, t0, 0, PASSWORD_HASH_PROVIDER, val(VB))
        .unwrap();
    let pg = "/x/staging/pg";
    src.import_new_secret(ADMIN, APP, pg, 1, "melt-pg", val(VB))
        .unwrap();
    let d = store(DST);
    let dst = d.rt();
    let o = offer(&dst);
    let (h, e) = export_as(&src, ADMIN, &o).unwrap();
    let kinds: Vec<(&str, u8)> = e.iter().map(|e| (e.path.as_str(), e.kind)).collect();
    assert_eq!(
        kinds,
        vec![
            (A, SYNC_ENTRY_VALUE),
            (B, SYNC_ENTRY_VALUE),
            (H, SYNC_ENTRY_HASH_VALUE)
        ]
    );
    let c = import_as(&dst, ADMIN, &o, &h, e).unwrap();
    assert_eq!((c.installed, c.retired), (3, 0));
    assert_eq!(
        classes(&dst, H),
        vec![(1, PASSWORD_HASH_PROVIDER.to_string())]
    );
    assert_eq!(
        classes(&dst, A),
        vec![(0, STATIC_RELEASE_PROVIDER.to_string())]
    );
    assert_eq!(value(&dst, H).as_deref(), Some(VH));
    assert!(classes(&dst, t0).is_empty());
    assert!(classes(&dst, pg).is_empty());
    // The target's static release refuses the hash entry.
    assert_eq!(
        dst.release_static_secret(APP, H).err(),
        Some(Refusal::Vault(VaultFault::NoSuchSecret))
    );
    // `secret retire` takes a hash entry of the set, never one outside it.
    assert_eq!(src.retire_static_secret(ADMIN, H), Ok(1));
    assert_eq!(
        src.retire_static_secret(ADMIN, t0),
        Err(Refusal::Sync(SyncFault::NoActiveStatic))
    );
}

/// A hash row relabelled as a static value does not open, and a hash row for
/// a path that holds a static secret is refused by name. Nothing commits.
#[test]
fn a_hash_row_installs_at_tier_1_and_a_relabelled_one_does_not_open() {
    let s = store(SRC);
    let src = s.rt();
    src.import_new_secret(ADMIN, APP, H, 1, PASSWORD_HASH_PROVIDER, val(VH))
        .unwrap();
    let d = store(DST);
    let dst = d.rt();
    let before = counter(&dst);
    let o = offer(&dst);
    let (h, mut e) = export_as(&src, ADMIN, &o).unwrap();
    assert_eq!(e[0].kind, SYNC_ENTRY_HASH_VALUE);
    e[0].kind = SYNC_ENTRY_VALUE;
    assert_eq!(
        import_as(&dst, ADMIN, &o, &h, e),
        Err(Refusal::Sync(SyncFault::TransportOpen))
    );
    assert_eq!(counter(&dst), before);
    assert!(classes(&dst, H).is_empty());
    // A target path that holds a static secret never becomes a hash entry,
    // and a static row never lands on a hash entry.
    dst.store_static_secret(ADMIN, APP, A, val(VA)).unwrap();
    dst.import_new_secret(ADMIN, APP, B, 1, PASSWORD_HASH_PROVIDER, val(VB))
        .unwrap();
    let before = counter(&dst);
    for (path, kind) in [(A, SYNC_ENTRY_HASH_VALUE), (B, SYNC_ENTRY_VALUE)] {
        let o = offer(&dst);
        let (h, e) = forge_kinds(&o, SRC, 1, &[(path, 1, kind, VH)]);
        let key_hash = sync_key_hash(&o.public_key);
        dst.sync_import_begin(
            ADMIN,
            SyncImportWire {
                key_hash,
                source_store_id: h.store_id,
                source_incarnation: h.incarnation,
                sender_public: h.sender_public.clone(),
                owner_uid: APP,
                adopt: true,
                accept_source_incarnation: 0,
                revive: Vec::new(),
                count: 1,
            },
        )
        .unwrap();
        for e in e {
            dst.sync_import_entry(ADMIN, &key_hash, e).unwrap();
        }
        assert_eq!(
            dst.sync_commit(ADMIN, &key_hash),
            Err(Refusal::Vault(VaultFault::BadName)),
            "{path}"
        );
    }
    assert_eq!(counter(&dst), before);
    assert_eq!(value(&dst, A).as_deref(), Some(VA));
    assert_eq!(value(&dst, B).as_deref(), Some(VB));
    // The honest hash row installs at Tier 1 under the hash provider.
    let c = sync(&src, &dst).unwrap();
    assert_eq!(c.installed, 1);
    assert_eq!(
        classes(&dst, H),
        vec![(1, PASSWORD_HASH_PROVIDER.to_string())]
    );
}
