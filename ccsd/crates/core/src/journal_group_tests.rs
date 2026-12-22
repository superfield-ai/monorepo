//! Group commit of the audit journal (feature
//! `ccsd-core-journal-group-commit`): concurrent calls share an fsync, no call
//! answers and nothing leaves core before what it saw is durable, a failed
//! fsync fails its whole group, and a single caller pays at most
//! [`GROUP_WAIT`]. The kill test against the real `ccsd` is
//! `tests/journal_group_process.rs`.
//!
//! A power loss is simulated by cutting the journal at the end of the last
//! successful fsync (`Runtime::crash_losing_unsynced`).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Barrier;
use std::time::{Duration, Instant};

use super::*;
use crate::journal::{replay_readonly, Journal, GROUP_MAX_BYTES, GROUP_WAIT};
use crate::platform::Profile;
use crate::policy::tests::{policy, request, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};
use crate::receipt::{PinnedKey, ReceiptIssuer, Trust};

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const ADMIN: u32 = 2;
const SHIPPER: u32 = 3;
const KEY_ID: [u8; 16] = [4; 16];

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
        c.admins = BTreeSet::from([ADMIN]);
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        let issuer = ReceiptIssuer::from_seed(&[5; 32], KEY_ID).unwrap();
        c.receipts = Some(ReceiptSetup {
            pinned: vec![PinnedKey {
                key_id: KEY_ID,
                public_key: issuer.public_key(),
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

    fn rt_with(&self, tweak: impl FnOnce(&mut Config)) -> Runtime {
        let mut cfg = self.cfg();
        tweak(&mut cfg);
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
        rt.apply_policy(ADMIN, &p.encode()).unwrap();
        rt
    }

    fn rt(&self) -> Runtime {
        self.rt_with(|_| {})
    }

    fn evidence(&self, n: u8) -> Evidence {
        Evidence {
            incarnation_id: [n; 16],
            nonce: [n; 16],
            service_id: [n; 16],
            digest: [n; 32],
            observed_at: self.time.load(Ordering::SeqCst),
        }
    }

    fn live(&self, n: u8) -> Liveness {
        Liveness {
            incarnation_id: [n; 16],
            observed_at: self.time.load(Ordering::SeqCst),
        }
    }

    /// The sessions the journal on disk prepared and bound, and the sessions
    /// it holds an allowed use of.
    fn journaled(&self) -> [BTreeSet<[u8; 16]>; 3] {
        let mut out: [BTreeSet<[u8; 16]>; 3] = Default::default();
        replay_readonly(&self.dir.path().join("journal.log"), |e, a| {
            match e {
                Event::SessionPrepared(r) => {
                    out[0].insert(r.id);
                }
                Event::SessionBound { id, .. } => {
                    out[1].insert(*id);
                }
                _ => {}
            }
            if let Some(a) = a {
                let r = AuditRecord::decode(&a.bytes).unwrap();
                if r.action == AuditAction::SessionUse as u8 && r.outcome == OUTCOME_ALLOWED {
                    out[2].insert(r.session_id);
                }
            }
            Ok(())
        })
        .unwrap();
        out
    }
}

fn ids(n: u8) -> SessionIds {
    SessionIds {
        service_id: [n; 16],
        incarnation_id: [n; 16],
        nonce: [n; 16],
        digest: [n; 32],
        job_deadline: None,
    }
}

fn req() -> policy::Request {
    let mut r = request();
    r.upstream_lifetime_secs = None;
    r.local_lifetime_secs = 60;
    r
}

/// Prepare, bind and one use of session `n`, every answer a grant.
fn lifecycle(e: &Env, rt: &Runtime, n: u8) -> [u8; 16] {
    let id = rt.prepare_session(APP, ids(n), req()).unwrap();
    rt.bind_session(APP, id, e.evidence(n)).unwrap();
    rt.authorize_use(APP, id, e.live(n)).unwrap();
    id
}

fn syncs(rt: &Runtime) -> u64 {
    rt.durable.syncs.load(Ordering::SeqCst)
}

fn set_group_wait(rt: &Runtime, wait: Duration) {
    rt.durable
        .group_wait_us
        .store(wait.as_micros() as u64, Ordering::SeqCst);
}

#[test]
fn concurrent_prepares_share_fsyncs_and_every_answer_is_durable() {
    const CALLERS: u8 = 8;
    let e = env();
    let rt = e.rt();
    // Wide enough that a loaded host still brings every caller into a group.
    set_group_wait(&rt, Duration::from_millis(200));
    let before = syncs(&rt);
    let start = Barrier::new(CALLERS as usize);
    let acked: BTreeSet<[u8; 16]> = std::thread::scope(|s| {
        let calls: Vec<_> = (1..=CALLERS)
            .map(|n| {
                let (rt, start) = (&rt, &start);
                s.spawn(move || {
                    start.wait();
                    rt.prepare_session(APP, ids(n), req()).unwrap()
                })
            })
            .collect();
        calls.into_iter().map(|c| c.join().unwrap()).collect()
    });
    let used = syncs(&rt) - before;
    assert!(
        used <= 2,
        "{CALLERS} concurrent prepares took {used} fsyncs"
    );
    rt.crash_losing_unsynced();
    assert!(e.journaled()[0].is_superset(&acked));
}

/// Whether a prepare, bind and use answered by core are all in the journal
/// after a crash that loses every byte not fsynced.
fn lifecycle_survives_power_loss(defeat_durable_ack: bool) -> bool {
    let e = env();
    let rt = e.rt_with(|c| c.defeat_durable_ack = defeat_durable_ack);
    let id = lifecycle(&e, &rt, 1);
    rt.crash_losing_unsynced();
    let held = e.journaled().iter().all(|s| s.contains(&id));
    let (rt, report) = Runtime::open(e.cfg()).expect("restart");
    assert!(report.unclean_shutdown);
    rt.verify_audit().expect("the journal is contiguous");
    held
}

#[test]
fn an_acknowledged_prepare_bind_and_use_survive_a_power_loss() {
    assert!(lifecycle_survives_power_loss(false));
}

#[test]
fn defeat_run_answering_before_the_fsync_loses_a_session_in_a_power_loss() {
    assert!(!lifecycle_survives_power_loss(true));
}

#[test]
fn a_failed_group_fsync_fails_every_caller_and_releases_nothing() {
    const CALLERS: u8 = 6;
    let e = env();
    let rt = e.rt();
    let bound = lifecycle(&e, &rt, 100);
    let durable = rt.durable.durable();
    set_group_wait(&rt, Duration::from_millis(200));
    rt.journal_fail_syncs().store(true, Ordering::SeqCst);
    let answers: Vec<Result<[u8; 16], Refusal>> = std::thread::scope(|s| {
        let calls: Vec<_> = (1..=CALLERS)
            .map(|n| {
                let rt = &rt;
                s.spawn(move || rt.prepare_session(APP, ids(n), req()))
            })
            .collect();
        calls.into_iter().map(|c| c.join().unwrap()).collect()
    });
    // A caller that arrived after the stop is refused by the stopped state or
    // the poisoned journal. None is granted.
    assert!(answers.iter().all(|a| a.is_err()), "{answers:?}");
    assert!(answers.contains(&Err(Refusal::JournalFault)), "{answers:?}");
    assert_eq!(rt.state().unwrap(), State::Stopped);
    // A later fsync cannot prove the lost pages durable.
    rt.journal_fail_syncs().store(false, Ordering::SeqCst);
    assert!(rt.authorize_use(APP, bound, e.live(100)).is_err());
    assert!(rt.prepare_session(APP, ids(50), req()).is_err());
    // Nothing that may rest on a lost record leaves core.
    assert_eq!(
        rt.audit_pull(SHIPPER, 0, 256).err(),
        Some(Refusal::JournalFault)
    );
    assert_eq!(rt.audit_epochs(SHIPPER).err(), Some(Refusal::JournalFault));
    assert_eq!(rt.audit_status(SHIPPER).err(), Some(Refusal::JournalFault));
    assert_eq!(
        rt.shipper_ack(SHIPPER, 1).err(),
        Some(Refusal::JournalFault)
    );
    assert_eq!(
        rt.session_view(APP, bound).err(),
        Some(Refusal::JournalFault)
    );
    assert_eq!(rt.durable.durable(), durable);
    let rt = match rt.shutdown_clean() {
        Ok(()) => panic!("a clean shutdown over lost records"),
        Err(refused) => refused.runtime,
    };
    rt.crash_losing_unsynced();
    let (rt, report) = Runtime::open(e.cfg()).expect("restart");
    assert!(report.unclean_shutdown);
    rt.verify_audit().expect("the journal is contiguous");
}

/// The audit sequences of the current epoch in the journal's first `end` bytes.
fn sequences_before(e: &Env, end: u64) -> BTreeSet<u64> {
    let all = std::fs::read(e.dir.path().join("journal.log")).unwrap();
    let cut = e.dir.path().join("cut.log");
    std::fs::write(&cut, &all[..end as usize]).unwrap();
    let mut out = BTreeSet::new();
    replay_readonly(&cut, |_, a| {
        if let Some(a) = a {
            out.insert(AuditRecord::decode(&a.bytes).unwrap().sequence);
        }
        Ok(())
    })
    .unwrap();
    out
}

/// The shipper asks while a prepare's record is written and its fsync is slow.
/// Whatever the answer names is durable by the time it arrives, and history of
/// the current epoch never carries a record written after that.
#[test]
fn what_the_shipper_is_told_is_durable() {
    let e = env();
    let rt = e.rt();
    rt.journal_sync_delay().store(400, Ordering::SeqCst);
    for ask in 0..4u8 {
        let before = rt.durable.written();
        std::thread::scope(|s| {
            let rt = &rt;
            s.spawn(move || rt.prepare_session(APP, ids(ask * 2 + 1), req()).unwrap());
            while rt.durable.written() == before {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(rt.durable.durable() <= before, "the fsync was not slow");
            let (head, returned) = match ask {
                0 => {
                    let b = rt.audit_pull(SHIPPER, 0, 256).unwrap();
                    (b.head, b.records.len() as u64)
                }
                1 => {
                    let h = rt.audit_epochs(SHIPPER).unwrap()[0].records;
                    (h, h)
                }
                2 => {
                    let h = rt.audit_status(SHIPPER).unwrap().head;
                    (h, h)
                }
                _ => {
                    // Written while the history call waits for its epochs.
                    s.spawn(move || {
                        std::thread::sleep(Duration::from_millis(100));
                        rt.prepare_session(APP, ids(200), req()).unwrap()
                    });
                    let b = rt.audit_history(SHIPPER, 1, 0, 256).unwrap();
                    (b.head, b.records.len() as u64)
                }
            };
            let durable = sequences_before(&e, rt.durable.durable());
            assert_eq!(head, returned, "ask {ask}");
            assert!(
                (1..=head).all(|n| durable.contains(&n)),
                "ask {ask}: head {head} is past the durable records {durable:?}"
            );
        });
    }
}

#[test]
fn a_caller_under_the_state_lock_ends_an_open_group() {
    let e = env();
    let rt = e.rt();
    set_group_wait(&rt, Duration::from_secs(30));
    let before = rt.durable.written();
    let started = Instant::now();
    std::thread::scope(|s| {
        let rt = &rt;
        s.spawn(move || rt.prepare_session(APP, ids(1), req()).unwrap());
        while rt.durable.written() == before {
            std::thread::sleep(Duration::from_millis(1));
        }
        // `state` settles under the state lock.
        rt.state().unwrap();
    });
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the group stayed open: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_group_closes_at_its_size_bound() {
    let dir = tempfile::tempdir().unwrap();
    let mut j = Journal::create(&dir.path().join("j")).unwrap();
    let durable = j.durability();
    durable.group_wait_us.store(30_000_000, Ordering::SeqCst);
    let first = j.write(&Event::AuditOnly { time: 1 }, None).unwrap();
    let started = Instant::now();
    std::thread::scope(|s| {
        let waiter = s.spawn(|| durable.wait_group(first));
        let mut t = 2;
        while j.written() < GROUP_MAX_BYTES + first {
            j.write(&Event::AuditOnly { time: t }, None).unwrap();
            t += 1;
        }
        waiter.join().unwrap().unwrap();
    });
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the full group stayed open: {:?}",
        started.elapsed()
    );
}

// ---- one sequential caller ---------------------------------------------------

/// Samples of each side of a latency comparison.
const SAMPLES: usize = 101;
/// Room for the timer's wake-up and the disk's jitter between the two minima.
const NOISE: Duration = Duration::from_millis(1);
/// Each fsync's extra delay, so the disk's own jitter is a small part of it.
const SYNC_MS: u64 = 5;

/// How much the least latency of one sequential caller's `authorize_use`
/// rises over core without group commit (one fsync per record under the state
/// lock) when a group is held open for `wait`. The two are sampled in turn, so
/// a drift of the host's disk reaches both. The least sample of each side is
/// compared: host load only adds time, so it moves a median but not the floor,
/// and a held group is in every grouped sample's floor.
fn sequential_rise(wait: Duration) -> (Duration, Duration, Duration) {
    let e = env();
    let rt = e.rt();
    let id = lifecycle(&e, &rt, 1);
    set_group_wait(&rt, wait);
    rt.journal_sync_delay().store(SYNC_MS, Ordering::SeqCst);
    let call = |grouped: bool| {
        rt.inner.lock().unwrap().cfg.defeat_group_commit = !grouped;
        let before = syncs(&rt);
        let t = Instant::now();
        rt.authorize_use(APP, id, e.live(1)).unwrap();
        let took = t.elapsed();
        assert_eq!(syncs(&rt) - before, 1, "one fsync a sequential call");
        took
    };
    let (mut alone, mut grouped) = (Vec::new(), Vec::new());
    for _ in 0..SAMPLES {
        alone.push(call(false));
        grouped.push(call(true));
    }
    let least = |v: &[Duration]| *v.iter().min().unwrap();
    let (a, g) = (least(&alone), least(&grouped));
    (g.saturating_sub(a), a, g)
}

#[test]
fn a_single_sequential_caller_s_latency_rises_by_no_more_than_the_group_bound() {
    assert_eq!(GROUP_WAIT, Duration::from_millis(2));
    let (rise, alone, grouped) = sequential_rise(GROUP_WAIT);
    println!("one fsync per record {alone:?}, group commit {grouped:?}, rise {rise:?}");
    assert!(
        rise <= GROUP_WAIT + NOISE,
        "rise {rise:?} over the {GROUP_WAIT:?} bound ({alone:?} to {grouped:?})"
    );
}

/// Defeat run: a group held open ten times longer fails the same measure.
#[test]
fn defeat_run_a_longer_group_wait_exceeds_the_latency_bound() {
    let (rise, ..) = sequential_rise(GROUP_WAIT * 10);
    assert!(rise > GROUP_WAIT + NOISE, "the measure saw only {rise:?}");
}
