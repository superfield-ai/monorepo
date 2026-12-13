//! Journal compaction, the warning before the bound and the operator recovery
//! (ADR 0024, "Journal compaction and sizing"). The bounds are the test's own
//! small ones (`journal::TEST_BOUNDS`), so a journal fills in a moment.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use super::journal_compact::{plan, Cut};
use super::*;
use crate::journal::{Item, TEST_BOUNDS};
use crate::platform::Profile;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};
use crate::receipt::{PinnedKey, Receipt, ReceiptIssuer, Trust};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const ADMIN: u32 = 2;
const RESPONDER: u32 = 1;
const SHIPPER: u32 = 3;
const BROKER: u32 = 3000;
const KEY_ID: [u8; 16] = [4; 16];
const ROOT: &[u8] = b"SYNTHETIC-PROVIDER-ROOT-7f3a9c-do-not-leak";

/// Small bounds for the calling test thread: bytes and records.
fn bounds(bytes: u64, records: u64) {
    TEST_BOUNDS.with(|b| b.set(Some((bytes, records))));
}

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
    issuer: ReceiptIssuer,
}

fn env() -> Env {
    Env {
        dir: tempfile::tempdir().unwrap(),
        time: Arc::new(AtomicU64::new(1_000)),
        issuer: ReceiptIssuer::from_seed(&[5; 32], KEY_ID).unwrap(),
    }
}

impl Env {
    fn cfg_with(&self, trust: Trust) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(self.dir.path(), STORE);
        c.admins = BTreeSet::from([ADMIN]);
        c.responders = BTreeSet::from([RESPONDER]);
        c.brokers = [(BROKER, "prov-a".to_string())].into_iter().collect();
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c.receipts = Some(ReceiptSetup {
            pinned: vec![PinnedKey {
                key_id: KEY_ID,
                public_key: self.issuer.public_key(),
            }],
            trust,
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

    fn cfg(&self) -> Config {
        self.cfg_with(Trust::Receipts)
    }

    fn journal(&self) -> std::path::PathBuf {
        self.dir.path().join("journal.log")
    }

    fn journal_len(&self) -> u64 {
        std::fs::metadata(self.journal()).unwrap().len()
    }

    /// The actions of the audit records the journal holds.
    fn actions(&self) -> Vec<u8> {
        let mut out = Vec::new();
        crate::journal::replay_readonly(&self.journal(), |_, a| {
            if let Some(a) = a {
                out.push(AuditRecord::decode(&a.bytes).unwrap().action);
            }
            Ok(())
        })
        .unwrap();
        out
    }

    /// A store with a policy, a vault holding `ROOT`, and a live sink.
    fn store(&self) -> Runtime {
        let rt = Runtime::bootstrap(self.cfg()).unwrap();
        rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        let root = zeroize::Zeroizing::new(ROOT.to_vec());
        assert_eq!(
            rt.import_secret(ADMIN, APP, "/app/key", 1, "prov-a", root),
            Ok(1)
        );
        rt
    }

    /// The sink: pulls everything core holds and returns a verified receipt
    /// for the newest record, until it has all of them.
    fn ship(&self, rt: &Runtime) {
        loop {
            let st = rt.audit_status(SHIPPER).unwrap();
            let b = rt.audit_pull(SHIPPER, st.acknowledged, 256).unwrap();
            let Some(last) = b.records.last() else {
                return;
            };
            let seq = AuditRecord::decode(&last.bytes).unwrap().sequence;
            let signed = self.issuer.sign(Receipt {
                store_id: b.store_id,
                store_incarnation: b.incarnation,
                stream_epoch: b.epoch,
                sequence: seq,
                record_hash: last.hash(),
                retained_at: self.time.load(Ordering::SeqCst),
                receipt_key_id: KEY_ID,
            });
            rt.submit_receipt(SHIPPER, &signed.bytes, signed.signature)
                .unwrap();
        }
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

/// `n` proxied-request records, as an open brokered connection writes them
/// (`ProxyIntent` with its signed audit record).
fn traffic(rt: &Runtime, n: u32) -> Result<(), Refusal> {
    let mut g = rt.inner.lock().unwrap();
    for i in 0..n {
        let mut hash = [0u8; 32];
        hash[..4].copy_from_slice(&i.to_be_bytes());
        let now = (g.cfg.clock)().max(g.high_water);
        let meta = Meta::new(
            BROKER,
            AuditAction::ProxyReauth,
            [7; 16],
            1,
            OUTCOME_ALLOWED,
        )
        .with_detail(hash);
        g.audit(
            Event::ProxyIntent {
                time: now,
                session_id: [7; 16],
                broker_uid: BROKER,
                kind: journal::PROXY_REAUTH,
                request_hash: hash,
            },
            meta,
        )?;
    }
    Ok(())
}

fn close(rt: &Runtime, id: [u8; 16]) {
    rt.inner
        .lock()
        .unwrap()
        .close_session(&id, CloseReason::Invalidated, 0)
        .unwrap();
}

// ---- the journal stays under its bound while a sink keeps receipts ---------

#[test]
fn a_store_driven_past_the_bound_with_a_live_sink_keeps_granting_and_stays_under_it() {
    const BOUND: u64 = 160 * 1024;
    bounds(BOUND, 1 << 20);
    let e = env();
    let rt = e.store();
    let mut written = 0u64;
    let mut widest = 0u64;
    for round in 0..40u8 {
        let before = e.journal_len();
        traffic(&rt, 100).unwrap();
        // A grant, to show that granting never stops.
        let id = rt.prepare_session(APP, ids(round), req()).unwrap();
        close(&rt, id);
        written += e.journal_len().saturating_sub(before).max(1);
        e.ship(&rt);
        rt.receipt_tick().unwrap();
        widest = widest.max(e.journal_len());
        assert!(
            e.journal_len() < BOUND,
            "round {round}: {}",
            e.journal_len()
        );
    }
    // Far more than the bound went through, and the file never reached it.
    assert!(rt.audit_status(SHIPPER).unwrap().head > 4_000);
    assert!(written > 0 && widest < BOUND);
    assert!(e.actions().contains(&(AuditAction::JournalCompacted as u8)));
    // The trail still verifies, from the sink's copy for the removed part.
    assert!(rt.verify_audit().unwrap() > 0);
    // The shipper's pull of the epoch's history continues by sequence from
    // what the sink holds, though the journal no longer holds the first part.
    traffic(&rt, 5).unwrap();
    let acked = rt.audit_status(SHIPPER).unwrap().acknowledged;
    let epoch = rt.audit_epochs(SHIPPER).unwrap().last().unwrap().epoch;
    let tail = rt.audit_history(SHIPPER, epoch, acked, 256).unwrap();
    let seqs: Vec<u64> = tail
        .records
        .iter()
        .map(|r| AuditRecord::decode(&r.bytes).unwrap().sequence)
        .collect();
    assert_eq!(seqs.first(), Some(&(acked + 1)), "{seqs:?}");
    assert_eq!(seqs.len() as u64, tail.head - acked);
    // The state a replay rebuilds is the same after a restart.
    let epochs = rt.audit_epochs(SHIPPER).unwrap();
    drop(rt);
    let (rt2, _) = Runtime::open(e.cfg()).unwrap();
    assert!(rt2.verify_audit().unwrap() > 0);
    let after = rt2.audit_epochs(SHIPPER).unwrap();
    assert_eq!(after[..epochs.len()], epochs[..]);
    assert_eq!(after.len(), epochs.len() + 1);
    assert_eq!(rt2.inspect_secret(ADMIN, "/app/key").unwrap().len(), 1);
    traffic(&rt2, 10).unwrap();
}

#[test]
fn defeat_run_with_no_receipts_the_journal_still_fills_and_refuses_everything() {
    const BOUND: u64 = 160 * 1024;
    bounds(BOUND, 1 << 20);
    let e = env();
    let rt = e.store();
    let mut refused = None;
    for _ in 0..40 {
        if let Err(r) = traffic(&rt, 100) {
            refused = Some(r);
            break;
        }
        rt.receipt_tick().unwrap();
    }
    assert_eq!(refused, Some(Refusal::JournalFault));
    assert!(e.journal_len() <= BOUND);
    assert!(!e.actions().contains(&(AuditAction::JournalCompacted as u8)));
}

#[test]
fn a_shippers_own_word_under_the_development_trust_compacts_nothing() {
    const BOUND: u64 = 160 * 1024;
    bounds(BOUND, 1 << 20);
    let e = env();
    let rt = Runtime::bootstrap(e.cfg_with(Trust::DevelopmentShipperAck)).unwrap();
    rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
    traffic(&rt, 300).unwrap();
    let head = rt.audit_status(SHIPPER).unwrap().head;
    rt.shipper_ack(SHIPPER, head).unwrap();
    rt.receipt_tick().unwrap();
    assert!(e.journal_len() > BOUND / 4);
    assert!(!e.actions().contains(&(AuditAction::JournalCompacted as u8)));
}

// ---- the warning ------------------------------------------------------------

#[test]
fn core_warns_once_at_75_percent_in_its_audit_log_and_status_and_clears_after_compaction() {
    const BOUND: u64 = 160 * 1024;
    bounds(BOUND, 1 << 20);
    let e = env();
    let rt = e.store();
    let warnings = |e: &Env| {
        e.actions()
            .iter()
            .filter(|a| **a == AuditAction::JournalNearBound as u8)
            .count()
    };
    let mut seen_below = false;
    while rt.journal_fill(ADMIN).unwrap().percent < 75 {
        seen_below = true;
        assert_eq!(warnings(&e), 0);
        assert!(!rt.journal_fill(ADMIN).unwrap().warned);
        traffic(&rt, 10).unwrap();
    }
    assert!(seen_below);
    // The record that crossed the line wrote the warning, and only one.
    let fill = rt.journal_fill(ADMIN).unwrap();
    assert!(fill.warned && fill.percent >= 75 && fill.percent < 100);
    assert_eq!(warnings(&e), 1);
    traffic(&rt, 20).unwrap();
    assert_eq!(warnings(&e), 1, "one warning per episode");
    // The status carries the fill level.
    let st = rt.audit_status(SHIPPER).unwrap();
    assert!(st.journal.percent >= 75 && st.journal.bytes == e.journal_len());
    assert_eq!(st.journal.max_bytes, BOUND);
    // The warning is written before the bound, and the line names the fill.
    let line = journal_compact::warning_line(&st.journal);
    assert!(line.contains(&format!("{} percent full", st.journal.percent)));
    assert!(line.contains("ccsd-ctl journal compact"));
    // Shipping lets core compact, and the episode ends.
    e.ship(&rt);
    rt.receipt_tick().unwrap();
    let after = rt.journal_fill(ADMIN).unwrap();
    assert!(after.percent < 75 && !after.warned, "{after:?}");
}

// ---- the plan ---------------------------------------------------------------

fn items_of_journal(e: &Env) -> Vec<Item> {
    let mut out = Vec::new();
    crate::journal::replay_readonly(&e.journal(), |ev, a| {
        out.push((ev.clone(), a.cloned()));
        Ok(())
    })
    .unwrap();
    out
}

#[test]
fn the_plan_keeps_what_a_replay_needs_and_drops_what_the_sink_holds() {
    bounds(1 << 30, 1 << 20);
    let e = env();
    let rt = e.store();
    let id = rt.prepare_session(APP, ids(1), req()).unwrap();
    close(&rt, id);
    traffic(&rt, 50).unwrap();
    let before = items_of_journal(&e);
    let planned = plan(before.clone(), Cut::Whole).unwrap();
    let kinds =
        |items: &[Item], f: fn(&Event) -> bool| items.iter().filter(|(ev, _)| f(ev)).count();
    // The vault commits, the policy and the session stay.
    assert_eq!(
        kinds(&planned, |ev| matches!(ev, Event::VaultCommit { .. })),
        kinds(&before, |ev| matches!(ev, Event::VaultCommit { .. }))
    );
    assert_eq!(
        kinds(&planned, |ev| matches!(ev, Event::PolicyApplied { .. })),
        1
    );
    assert_eq!(
        kinds(&planned, |ev| matches!(ev, Event::SessionPrepared(_))),
        1
    );
    assert_eq!(
        kinds(&planned, |ev| matches!(ev, Event::SessionClosed { .. })),
        1
    );
    // The proxy intents, the audit records and the start go.
    assert_eq!(
        kinds(&planned, |ev| matches!(ev, Event::ProxyIntent { .. })),
        0
    );
    assert_eq!(kinds(&planned, |ev| matches!(ev, Event::Started { .. })), 0);
    assert!(planned.iter().all(|(_, a)| a.is_none()));
    assert!(planned.len() < before.len() / 2);
    // A cut at a sequence the journal lacks is refused, never guessed.
    assert!(plan(
        before,
        Cut::Through {
            epoch: 1,
            seq: 1 << 40
        }
    )
    .is_err());
}

#[test]
fn more_epochs_than_one_record_holds_are_carried_in_chunks_and_replay() {
    bounds(1 << 30, 1 << 20);
    let e = env();
    drop(e.store());
    let mut items = items_of_journal(&e);
    // 150 restarts (100 more than a Compacted record holds).
    // The newest audit hash of epoch 1, which every later epoch binds to.
    let head = items
        .iter()
        .filter_map(|(_, a)| a.as_ref().map(|a| a.hash()))
        .next_back()
        .unwrap();
    for epoch in 2..=150u64 {
        items.push((
            Event::Started {
                time: 2_000 + epoch,
                epoch,
                audit_key: [4; 65],
                prev_head: head,
            },
            None,
        ));
    }
    let planned = plan(items, Cut::Whole).unwrap();
    let chunks = planned
        .iter()
        .filter(|(ev, _)| matches!(ev, Event::Compacted { .. }))
        .count();
    assert!(chunks >= 3, "{chunks}");
    let mut replay = Replay::new();
    for (ev, a) in &planned {
        replay.apply(ev, a.as_ref()).unwrap();
    }
    assert_eq!(replay.audit_epoch, 150);
    assert_eq!(replay.epochs.len(), 150);
    // The verifier reads the chunks as one chain, with no false fault.
    let path = e.dir.path().join("planned.log");
    let mut j = Journal::create(&path).unwrap();
    for (ev, a) in &planned {
        j.append(ev, a.as_ref()).unwrap();
    }
    assert!(verify_audit_trail(&path).is_ok());
}

// ---- the operator path, against a full store -------------------------------

/// Appends records to the journal of the stopped store until it is full.
fn fill_to_the_bound(e: &Env) {
    let mut j = Journal::open(&e.journal(), |_, _| Ok(())).unwrap();
    let mut n = 0u64;
    loop {
        let r = j.write(
            &Event::ProxyIntent {
                time: 1_000,
                session_id: [7; 16],
                broker_uid: BROKER,
                kind: journal::PROXY_REAUTH,
                request_hash: [n as u8; 32],
            },
            None,
        );
        if r.is_err() {
            break;
        }
        n += 1;
    }
    while j.write(&Event::AuditOnly { time: 1_000 }, None).is_ok() {}
    j.durability().wait(j.written()).unwrap();
}

#[test]
fn a_full_journal_is_recovered_by_the_command_with_the_vault_and_the_policy_intact() {
    const BOUND: u64 = 160 * 1024;
    bounds(BOUND, 1 << 20);
    let e = env();
    drop(e.store());
    let vault_before = std::fs::read(e.dir.path().join(crate::vault::VAULT_FILE)).unwrap();
    fill_to_the_bound(&e);
    // The store does not start: a start is a record the journal cannot take.
    assert!(Runtime::open(e.cfg()).is_err());
    // A running store is never compacted under its own feet.
    let held = Journal::open(&e.journal(), |_, _| Ok(())).unwrap();
    assert!(compact_store(e.dir.path()).unwrap_err().contains("running"));
    drop(held);
    let report = compact_store(e.dir.path()).unwrap();
    assert!(report.new_bytes < report.old_bytes / 4);
    assert!(report.old_journal.exists());
    // The old journal is never overwritten by a second compaction.
    assert!(compact_store(e.dir.path()).is_err());
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    // The vault file is untouched, and its secret and the policy are there.
    assert_eq!(
        std::fs::read(e.dir.path().join(crate::vault::VAULT_FILE)).unwrap(),
        vault_before
    );
    let info = rt.inspect_secret(ADMIN, "/app/key").unwrap();
    assert_eq!(info.len(), 1);
    // The stop was no clean one, so a responder reconciles, as after any
    // crash. Then it serves: a grant is journaled, and the trail verifies.
    rt.confirm_reconcile(RESPONDER).unwrap();
    rt.prepare_session(APP, ids(9), req()).unwrap();
    assert!(rt.verify_audit().unwrap() > 0);
}

#[test]
fn defeat_run_a_new_store_is_not_the_recovery_it_loses_the_vault() {
    const BOUND: u64 = 160 * 1024;
    bounds(BOUND, 1 << 20);
    let e = env();
    drop(e.store());
    fill_to_the_bound(&e);
    // What the operator had to do before this feature: remove the journal.
    std::fs::remove_file(e.journal()).unwrap();
    let _ = std::fs::remove_file(e.dir.path().join("latch"));
    let _ = std::fs::remove_file(e.dir.path().join(crate::vault::VAULT_FILE));
    let rt = Runtime::bootstrap(e.cfg());
    if let Ok(rt) = rt {
        assert!(rt.inspect_secret(ADMIN, "/app/key").is_err());
    }
}

// ---- the renewals of an open session ----------------------------------------

/// The session table a replay of `items` rebuilds: each session's record, its
/// status and the time of its last extension. A compaction drops the renewals
/// of a closed session (as it did before the fold), and nothing reads a closed
/// session's expiry again, so for a closed session only its status counts.
fn session_table(items: &[Item]) -> BTreeMap<[u8; 16], (SessionRecord, Status, u64)> {
    let mut r = Replay::new();
    for (ev, a) in items {
        r.apply(ev, a.as_ref()).unwrap();
    }
    table_of(&r.sessions)
}

fn table_of(
    sessions: &HashMap<[u8; 16], Session>,
) -> BTreeMap<[u8; 16], (SessionRecord, Status, u64)> {
    sessions
        .iter()
        .map(|(id, s)| {
            let mut rec = s.rec.clone();
            let mut renewed_at = s.renewed_at;
            if matches!(s.status, Status::Closed(_)) {
                (rec.expiry, renewed_at) = (0, 0);
            }
            (*id, (rec, s.status, renewed_at))
        })
        .collect()
}

/// One renewal of `id` at core's clock, with its signed audit record, as
/// `Runtime::renew_session` writes it.
fn renew(rt: &Runtime, id: [u8; 16]) {
    let mut g = rt.inner.lock().unwrap();
    let now = (g.cfg.clock)().max(g.high_water);
    let meta = Meta::new(APP, AuditAction::SessionRenew, id, 1, OUTCOME_ALLOWED);
    let expiry = now + 60;
    g.commit(
        Event::SessionRenewed {
            id,
            expiry,
            time: now,
        },
        Some(meta),
    )
    .unwrap();
    let s = g.sessions.get_mut(&id).unwrap();
    s.rec.expiry = expiry;
    s.renewed_at = now;
}

/// Three bound sessions renewed every 20 s, `n` times each. The third is then
/// closed. Returns the three.
fn kept_sessions(e: &Env, rt: &Runtime, n: u32) -> [[u8; 16]; 3] {
    let ids = [1, 2, 3].map(|i| rt.prepare_session(APP, ids(i), req()).unwrap());
    {
        let mut g = rt.inner.lock().unwrap();
        for id in ids {
            let now = (g.cfg.clock)().max(g.high_water);
            g.commit(Event::SessionBound { id, time: now }, None)
                .unwrap();
            g.sessions.get_mut(&id).unwrap().status = Status::Bound;
        }
    }
    for _ in 0..n {
        e.time.fetch_add(20, Ordering::SeqCst);
        for id in ids {
            renew(rt, id);
        }
    }
    close(rt, ids[2]);
    ids
}

fn renewal_records(items: &[Item], id: [u8; 16]) -> (usize, usize) {
    let renewed = items
        .iter()
        .filter(|(ev, _)| matches!(ev, Event::SessionRenewed { id: i, .. } if *i == id))
        .count();
    let folded = items
        .iter()
        .filter(|(ev, _)| matches!(ev, Event::SessionRenewalsFolded { id: i, .. } if *i == id))
        .count();
    (renewed, folded)
}

/// Criterion 4: a compaction folds the renewals of a session still open into
/// one record, and a replay of the compacted journal gives the same session
/// table as a replay of the original. A second compaction folds the fold and
/// the renewals after it the same way, and the runtime opens the compacted
/// store and renews on it.
#[test]
fn the_renewals_of_an_open_session_fold_into_one_record_that_replays_to_the_same_sessions() {
    bounds(1 << 30, 1 << 20);
    let e = env();
    let rt = e.store();
    let [a, b, closed] = kept_sessions(&e, &rt, 20);
    traffic(&rt, 10).unwrap();
    let before = items_of_journal(&e);
    assert_eq!(renewal_records(&before, a), (20, 0));
    let planned = plan(before.clone(), Cut::Whole).unwrap();
    assert_eq!(renewal_records(&planned, a), (0, 1));
    assert_eq!(renewal_records(&planned, b), (0, 1));
    assert_eq!(renewal_records(&planned, closed), (0, 0));
    assert_eq!(session_table(&planned), session_table(&before));
    let table = session_table(&before);
    assert_eq!(table[&a].1, Status::Bound);
    assert_eq!(table[&a].2, 1_000 + 20 * 20);

    // Three more renewals after the first fold, and a second compaction.
    let mut later = Vec::new();
    for k in 1..=3u64 {
        let time = 1_000 + (20 + k) * 20;
        later.push((
            Event::SessionRenewed {
                id: a,
                expiry: time + 60,
                time,
            },
            None,
        ));
    }
    let whole: Vec<Item> = before.iter().cloned().chain(later.clone()).collect();
    let again: Vec<Item> = planned.iter().cloned().chain(later).collect();
    assert_eq!(session_table(&again), session_table(&whole));
    let twice = plan(again, Cut::Whole).unwrap();
    assert_eq!(renewal_records(&twice, a), (0, 1));
    assert_eq!(session_table(&twice), session_table(&whole));

    // The runtime opens the compacted store, and a renewal after the fold
    // replays.
    rt.shutdown_clean().map_err(|e| e.why).unwrap();
    let report = journal_compact::compact_store(e.dir.path()).unwrap();
    assert!(report.new_bytes < report.old_bytes / 2, "{report:?}");
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    {
        let g = rt.inner.lock().unwrap();
        assert_eq!(table_of(&g.sessions), table);
    }
    e.time.fetch_add(20, Ordering::SeqCst);
    renew(&rt, a);
    rt.shutdown_clean().map_err(|e| e.why).unwrap();
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(
        rt.inner.lock().unwrap().sessions[&a].renewed_at,
        1_000 + 21 * 20
    );
}

/// Defeat run of the fold: with it turned off every renewal of an open session
/// stays, so the compacted journal still grows with each one.
#[test]
fn defeat_run_with_the_fold_turned_off_every_renewal_of_an_open_session_stays() {
    bounds(1 << 30, 1 << 20);
    journal_compact::TEST_NO_FOLD.with(|f| f.set(true));
    let e = env();
    let rt = e.store();
    let [a, b, _] = kept_sessions(&e, &rt, 20);
    let planned = plan(items_of_journal(&e), Cut::Whole).unwrap();
    journal_compact::TEST_NO_FOLD.with(|f| f.set(false));
    assert_eq!(renewal_records(&planned, a), (20, 0));
    assert_eq!(renewal_records(&planned, b), (20, 0));
}

/// Replay takes a folded record only where the renewals it stands for were
/// allowed: on a bound session it knows, extending, no earlier than the last
/// extension, inside the window and the job deadline.
#[test]
fn replay_refuses_a_folded_record_the_renewals_could_not_have_made() {
    let rec = |deadline: u64| SessionRecord {
        id: [1; 16],
        uid: APP,
        service_id: [2; 16],
        incarnation_id: [3; 16],
        nonce: [4; 16],
        policy_epoch: 1,
        created: 100,
        expiry: 160,
        provider_credential: false,
        digest: [5; 32],
        job_deadline: deadline,
        window_secs: 60,
    };
    let start = |deadline: u64, bind: bool| {
        let mut r = Replay::new();
        r.apply(
            &Event::Bootstrap {
                store_id: STORE,
                incarnation: 1,
                time: 100,
            },
            None,
        )
        .unwrap();
        r.apply(&Event::SessionPrepared(rec(deadline)), None)
            .unwrap();
        if bind {
            r.apply(
                &Event::SessionBound {
                    id: [1; 16],
                    time: 101,
                },
                None,
            )
            .unwrap();
        }
        r
    };
    let folded = |expiry: u64, time: u64| Event::SessionRenewalsFolded {
        id: [1; 16],
        expiry,
        time,
    };
    // Days of renewals: the newest at 90 000, which a lone renewal could
    // never be (it came long after the first expiry).
    assert!(start(0, true).apply(&folded(90_060, 90_000), None).is_ok());
    let renewed = Event::SessionRenewed {
        id: [1; 16],
        expiry: 90_060,
        time: 90_000,
    };
    assert!(start(0, true).apply(&renewed, None).is_err());
    // Not bound, unknown, not extending, before the last extension, at or
    // past its own expiry, past the window, past the job deadline.
    assert!(start(0, false)
        .apply(&folded(90_060, 90_000), None)
        .is_err());
    assert!(Replay::new().apply(&folded(90_060, 90_000), None).is_err());
    assert!(start(0, true).apply(&folded(160, 120), None).is_err());
    assert!(start(0, true).apply(&folded(170, 99), None).is_err());
    assert!(start(0, true).apply(&folded(170, 170), None).is_err());
    assert!(start(0, true).apply(&folded(90_061, 90_000), None).is_err());
    assert!(start(90_030, true)
        .apply(&folded(90_060, 90_000), None)
        .is_err());
    // A renewal after a fold follows the fold's expiry.
    let mut r = start(0, true);
    r.apply(&folded(90_060, 90_000), None).unwrap();
    let next = Event::SessionRenewed {
        id: [1; 16],
        expiry: 90_080,
        time: 90_020,
    };
    assert!(r.apply(&next, None).is_ok());
}
