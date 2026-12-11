//! What a refused clean stop, a block on an optional source, a restore after a
//! clear and a newer store do (ADR 0010, ADR 0040, feature
//! `ccsd-incident-block-followups`). Each defeat run turns one rule off and
//! sees the behaviour it prevents. The team-mode clear is in `team_tests.rs`,
//! the process cases in `tests/clean_stop_process.rs` and
//! `tests/incident_clear_process.rs`.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::*;
use crate::policy::{Mode, SourceMode};
use crate::store_format;

const OPTIONAL: &str = "optional-log";
const SUMMARY: u8 = AuditAction::ReleaseManifestSign as u8;
const SUMMARY_OUTCOME: u16 = OUTCOME_DENIED_BASE + code_map::REFUSALS_SUPPRESSED;

// ---- a block on an optional source ------------------------------------------

/// A store whose policy registers [`OPTIONAL`] as optional.
fn with_optional_source(cfg: Config) -> Runtime {
    let rt = Runtime::bootstrap(cfg).unwrap();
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
    p.mode = Mode::Development;
    p.sources.insert(OPTIONAL.to_string(), SourceMode::Optional);
    rt.apply_policy(ADMIN, &p.encode()).unwrap();
    rt.report_source_health(MONITOR, SOURCE, true).unwrap();
    rt
}

fn from_optional(n: u8) -> Incident {
    let mut i = incident(n);
    i.source = OPTIONAL.to_string();
    i
}

#[test]
fn a_block_on_an_optional_source_refuses_its_use_until_it_is_cleared() {
    let e = env(false, false);
    let rt = with_optional_source(e.cfg());
    let id = e.active(&rt);
    rt.authorize_use(APP, id, e.live()).unwrap();
    refused_report(&rt, &[from_optional(1)]);
    let refused = |rt: &Runtime, n: u8| {
        assert!(denies(rt, source_scope(OPTIONAL)));
        assert!(rt.frozen_sources().unwrap().contains(OPTIONAL));
        let new = rt
            .prepare_session(APP, ids(n), req())
            .and_then(|id| rt.bind_session(APP, id, bound(&e, n)));
        assert_eq!(new, Err(Refusal::SourceFrozen));
    };
    // The use of a session bound before the block, and a new one.
    assert_eq!(
        rt.authorize_use(APP, id, e.live()).err(),
        Some(Refusal::SourceFrozen)
    );
    refused(&rt, 2);
    let rt = restarted(&e, rt);
    refused(&rt, 4);
    assert_eq!(rt.clear_incident_blocks(ADMIN).unwrap().sources, [OPTIONAL]);
    let id = rt.prepare_session(APP, ids(3), req()).unwrap();
    rt.bind_session(APP, id, bound(&e, 3)).unwrap();
}

#[test]
fn defeat_a_block_that_gates_mandatory_sources_alone_stops_no_use() {
    let e = env(false, false);
    let mut cfg = e.cfg();
    cfg.defeat_optional_source_block = true;
    let rt = with_optional_source(cfg);
    let id = e.active(&rt);
    refused_report(&rt, &[from_optional(1)]);
    assert!(denies(&rt, source_scope(OPTIONAL)));
    rt.authorize_use(APP, id, e.live()).unwrap();
}

// ---- a refused clean stop ---------------------------------------------------

fn pending_file(e: &Env) -> Option<String> {
    std::fs::read_to_string(e.dir.path().join("signing.pending")).ok()
}

/// The count of each summary record in the journal.
fn summaries(e: &Env) -> Vec<u64> {
    let mut out = Vec::new();
    replay_readonly(&e.dir.path().join("journal.log"), |_, a| {
        if let Some(a) = a {
            let r = AuditRecord::decode(&a.bytes).unwrap();
            if (r.action, r.outcome) == (SUMMARY, SUMMARY_OUTCOME) {
                out.push(u64::from_be_bytes(r.detail[..8].try_into().unwrap()));
            }
        }
        Ok(())
    })
    .unwrap();
    out
}

#[derive(Debug, Clone, Copy)]
enum Cause {
    Random,
    Journal,
    Reconcile,
}

/// A store whose clean stop was refused for `cause` with 3 refusals counted
/// and not written. The process ends there.
fn refused_stop(e: &Env, cause: Cause, defeat: bool) {
    let mut cfg = e.cfg();
    cfg.defeat_pending_refusals = defeat;
    let rt = match cause {
        // A store left unclean starts in reconcile, where a stop is refused.
        Cause::Reconcile => {
            drop(e.rt());
            Runtime::open(cfg).unwrap().0
        }
        _ => {
            drop(e.rt());
            let rt = Runtime::open(cfg).unwrap().0;
            rt.confirm_reconcile(RESPONDER).unwrap();
            rt
        }
    };
    for _ in 0..35 {
        signing_refusal(&rt).unwrap();
    }
    let want = match cause {
        Cause::Random => {
            rt.fail_random(true);
            Refusal::SigningSummaryUnwritten
        }
        Cause::Journal => {
            write_fault(&rt).store(true, Ordering::SeqCst);
            Refusal::JournalFault
        }
        Cause::Reconcile => Refusal::State(State::ReconcileRequired),
    };
    let Err(refused) = rt.shutdown_clean() else {
        panic!("{cause:?}: a clean stop")
    };
    assert_eq!(refused.why, want);
}

#[test]
fn the_start_after_a_refused_clean_stop_records_the_pending_count() {
    for cause in [Cause::Random, Cause::Journal, Cause::Reconcile] {
        let e = env(false, false);
        refused_stop(&e, cause, false);
        let kept = pending_file(&e).expect("kept");
        assert!(kept.contains(&format!("\n{APP} 3 1000\n")), "{kept}");
        assert_eq!(summaries(&e), [0u64; 0], "{cause:?}");
        let (rt, report) = Runtime::open(e.cfg()).unwrap();
        assert!(report.unclean_shutdown);
        assert_eq!(summaries(&e), [3], "{cause:?}");
        assert_eq!(pending_file(&e), None);
        // A file a crash left after the record was written adds nothing.
        drop(rt);
        std::fs::write(e.dir.path().join("signing.pending"), &kept).unwrap();
        drop(Runtime::open(e.cfg()).unwrap());
        assert_eq!(summaries(&e), [3], "{cause:?}");
        assert_eq!(pending_file(&e), None);
    }
}

/// A start that cannot write the summary keeps the count for a later one.
#[test]
fn a_kept_count_stays_until_its_summary_is_written() {
    let e = env(false, false);
    refused_stop(&e, Cause::Reconcile, false);
    let kept = pending_file(&e).unwrap();
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    // Written by the start. Put the count back as one not yet written.
    drop(rt);
    let later = kept.replace(" 3 1000\n", " 4 1001\n");
    std::fs::write(e.dir.path().join("signing.pending"), &later).unwrap();
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(summaries(&e), [3, 4]);
    drop(rt);
}

#[test]
fn a_kept_count_file_that_does_not_parse_refuses_the_start() {
    let e = env(false, false);
    refused_stop(&e, Cause::Random, false);
    std::fs::write(
        e.dir.path().join("signing.pending"),
        "ccsd-signing-pending 1\nx\n",
    )
    .unwrap();
    assert_eq!(Runtime::open(e.cfg()).err(), Some(Refusal::Unavailable));
}

#[test]
fn defeat_a_refused_stop_that_keeps_nothing_loses_the_pending_count() {
    let e = env(false, false);
    refused_stop(&e, Cause::Random, true);
    assert_eq!(pending_file(&e), None);
    drop(Runtime::open(e.cfg()).unwrap());
    assert_eq!(summaries(&e), [0u64; 0]);
}

// ---- a restore and a clear --------------------------------------------------

const LEASE: [u8; 16] = [0x1e; 16];

/// A store with a vault, an ordinary denial, and the saved block of a lease and
/// a source. Returns it with a backup taken now.
fn blocked_store(e: &Env) -> (Runtime, BackupInfo) {
    let rt = e.rt();
    rt.init_vault(ADMIN).unwrap();
    rt.deny(RESPONDER, Scope::Principal(4_000)).unwrap();
    let mut named = incident(1);
    named.lease = Some(LEASE);
    refused_report(&rt, &[named, incident(2)]);
    let info = rt
        .backup_vault(ADMIN, &e.dir.path().join("backup"))
        .unwrap();
    (rt, info)
}

/// Restores `source`'s backup with the latch `latch` into a new store.
fn restore_with(source: &Env, info: &BackupInfo, latch: &Path, defeat: bool) -> (Runtime, usize) {
    let target = env(false, false);
    let mut cfg = target.cfg();
    std::fs::create_dir(&cfg.kek_dir).unwrap();
    std::fs::set_permissions(&cfg.kek_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(
        source.cfg().kek_dir.join("software.kek"),
        cfg.kek_dir.join("software.kek"),
    )
    .unwrap();
    cfg.defeat_restore_cleared_carry = defeat;
    let (rt, report) = Runtime::restore(
        cfg,
        &source.dir.path().join("backup"),
        RestoreRequest {
            uid: ADMIN,
            evidence: FencingEvidence::DevelopmentUnfenced,
            freshness: Freshness::Checkpoint {
                incarnation: info.incarnation,
                counter: info.counter,
                manifest_hash: info.manifest_hash,
            },
            prior_latch: PriorLatch::Path(latch.to_path_buf()),
            prior_seal_instance: None,
        },
    )
    .unwrap();
    // The restored runtime keeps its directory for the checks below.
    std::mem::forget(target);
    (rt, report.denials_carried)
}

fn blocked(rt: &Runtime) -> [bool; 3] {
    [
        denies(rt, Scope::Lease(LEASE)),
        denies(rt, source_scope(SOURCE)),
        denies(rt, Scope::Principal(4_000)),
    ]
}

#[test]
fn a_restore_does_not_bring_back_a_cleared_block_unless_the_clear_is_rolled_back() {
    let e = env(false, false);
    let (rt, info) = blocked_store(&e);
    let latch = e.cfg().latch_path();
    let before_clear = e.dir.path().join("latch.before");
    std::fs::copy(&latch, &before_clear).unwrap();
    // The backup was taken before this clear.
    rt.clear_incident_blocks(ADMIN).unwrap();
    drop(rt);
    let (restored, carried) = restore_with(&e, &info, &latch, false);
    assert_eq!((blocked(&restored), carried), ([false, false, true], 1));
    // The clear rolled back with the latch: the blocks come back, and are
    // cleared again.
    let (restored, carried) = restore_with(&e, &info, &before_clear, false);
    assert_eq!((blocked(&restored), carried), ([true, true, true], 3));
    restored.confirm_reconcile(RESPONDER).unwrap();
    assert_eq!(
        restored.clear_incident_blocks(ADMIN).unwrap().leases,
        [LEASE]
    );
}

#[test]
fn defeat_a_restore_that_carries_cleared_blocks_brings_them_back() {
    let e = env(false, false);
    let (rt, info) = blocked_store(&e);
    rt.clear_incident_blocks(ADMIN).unwrap();
    drop(rt);
    let (restored, carried) = restore_with(&e, &info, &e.cfg().latch_path(), true);
    assert_eq!((blocked(&restored), carried), ([true, true, true], 3));
}

/// The journal holds the clear and the latch does not mark it: a crash between
/// the two, or a clear by an older build. The next start marks it.
#[test]
fn a_start_marks_a_clear_the_latch_lacks() {
    let e = env(false, false);
    let (rt, info) = blocked_store(&e);
    let latch = e.cfg().latch_path();
    let unmarked = std::fs::read(&latch).unwrap();
    rt.clear_incident_blocks(ADMIN).unwrap();
    drop(rt);
    std::fs::write(&latch, unmarked).unwrap();
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(blocked(&rt), [false, false, true]);
    drop(rt);
    let (restored, carried) = restore_with(&e, &info, &latch, false);
    assert_eq!((blocked(&restored), carried), ([false, false, true], 1));
}

/// A latch that cannot take the mark stops the runtime with nothing lifted.
#[test]
fn a_clear_the_latch_cannot_mark_stops_the_runtime_and_the_next_start_ends_it() {
    let e = env(false, false);
    let (rt, _) = blocked_store(&e);
    let fail = Arc::clone(&rt.inner.lock().unwrap().latch.as_ref().unwrap().fail_writes);
    fail.store(true, Ordering::SeqCst);
    assert_eq!(rt.clear_incident_blocks(ADMIN), Err(Refusal::Unavailable));
    assert_eq!(rt.state().unwrap(), State::Stopped);
    assert_eq!(blocked(&rt), [true, true, true]);
    let rt = restarted(&e, rt);
    assert_eq!(blocked(&rt), [false, false, true]);
}

// ---- a newer store ----------------------------------------------------------

/// The fixture: the format file of a store one version newer than this build.
const NEWER: &str = include_str!("../tests/data/store.format.newer");

#[test]
fn a_store_of_a_newer_format_is_refused_by_name_and_left_as_it_was() {
    let e = env(false, false);
    let (rt, info) = blocked_store(&e);
    rt.clear_incident_blocks(ADMIN).unwrap();
    rt.shutdown_clean().unwrap();
    let file = e.dir.path().join(store_format::FILE);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("ccsd-store-format {}\n", store_format::CURRENT)
    );
    assert_eq!(
        NEWER,
        format!("ccsd-store-format {}\n", store_format::CURRENT + 1)
    );
    // A record this build does not know would read as corrupt. The version
    // is checked first, so nothing of the store is read or changed.
    let journal = e.dir.path().join("journal.log");
    let mut bytes = std::fs::read(&journal).unwrap();
    bytes.extend_from_slice(b"a record of a newer format");
    std::fs::write(&journal, &bytes).unwrap();
    std::fs::write(&file, NEWER).unwrap();
    assert_eq!(
        Runtime::open(e.cfg()).err(),
        Some(Refusal::StoreFormatUnsupported)
    );
    assert_eq!(Refusal::StoreFormatUnsupported.code(), 28);
    assert_eq!(std::fs::read(&journal).unwrap(), bytes);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), NEWER);
    // Neither a new store nor a restore writes over one.
    let target = env(false, false);
    std::fs::write(target.dir.path().join(store_format::FILE), NEWER).unwrap();
    assert_eq!(
        Runtime::bootstrap(target.cfg()).err(),
        Some(Refusal::StoreFormatUnsupported)
    );
    let restore = Runtime::restore(
        target.cfg(),
        &e.dir.path().join("backup"),
        RestoreRequest {
            uid: ADMIN,
            evidence: FencingEvidence::DevelopmentUnfenced,
            freshness: Freshness::Checkpoint {
                incarnation: info.incarnation,
                counter: info.counter,
                manifest_hash: info.manifest_hash,
            },
            prior_latch: PriorLatch::Unavailable,
            prior_seal_instance: None,
        },
    );
    assert_eq!(restore.err(), Some(Refusal::StoreFormatUnsupported));
    assert_eq!(std::fs::read_dir(target.dir.path()).unwrap().count(), 1);
}

#[test]
fn a_store_with_no_format_file_opens_and_is_stamped_before_it_is_written() {
    let e = env(false, false);
    e.rt().shutdown_clean().unwrap();
    let file = e.dir.path().join(store_format::FILE);
    std::fs::remove_file(&file).unwrap();
    drop(Runtime::open(e.cfg()).unwrap());
    assert_eq!(
        store_format::read(e.dir.path()).unwrap(),
        Some(store_format::CURRENT)
    );
    assert!(file.exists());
}
