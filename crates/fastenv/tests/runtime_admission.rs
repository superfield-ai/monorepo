//! Runtime admission, volume fencing and cgroup limit semantics
//! (feature `fastenv-runtime-admission-storage`).
//!
//! What runs where:
//!   - The `ledger_*` and `volume_*` tests are unit and integration tests of
//!     `fastenv::quota::{admission, volume}` against real files on the developer
//!     host. No fastenv server and no container runs. Cgroup controller files are
//!     fake directories.
//!   - The `real_cgroup_*` tests make a real cgroup v2 cgroup under the invoking
//!     user's delegated `user@UID.service` subtree and run real processes in it.
//!     They record a skip by name when the host has no such delegation.
//!   - Nothing here proves a hard disk bound. `volume_budget_is_observed_not_enforced`
//!     shows the opposite on purpose.
//!
//! Evidence is advisory (developer host), never a protected profile.

use std::collections::BTreeSet;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use fastenv::backend::{Lifecycle, Limits as SpecLimits};
use fastenv::conformance::record_skip;
use fastenv::quota::admission::*;
use fastenv::quota::volume::*;
use fastenv::run_cgroup::{
    check_controllers, delegation_root, events_between, read_counters, LimitEvent, Limits,
    RunCgroup,
};

fn tmp() -> tempfile::TempDir {
    let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, PathBuf::from);
    tempfile::Builder::new()
        .prefix("fastenv-admission-")
        .tempdir_in(base)
        .unwrap()
}

const MIB: u64 = 1 << 20;

fn cfg() -> DomainConfig {
    DomainConfig {
        capacity: Resources {
            memory_bytes: 1000 * MIB,
            cpu_millis: 16_000,
            pids: 1000,
            containers: 20,
            pulls: 4,
            expanded_bytes: 10_000 * MIB,
            writable_bytes: 10_000 * MIB,
            log_bytes: 100 * MIB,
            records: 1000,
            streams: 60,
            connections: 100,
            network_buffer_bytes: 64 * MIB,
        },
        control_plane: Resources {
            memory_bytes: 100 * MIB,
            cpu_millis: 1000,
            pids: 100,
            ..Resources::default()
        },
        headroom: Resources {
            records: 100,
            log_bytes: 10 * MIB,
            writable_bytes: 100 * MIB,
            ..Resources::default()
        },
    }
}

fn small(dim: Dim, v: u64) -> Resources {
    Resources::default().with(dim, v)
}

fn req(holder: &str, node: &str, amount: Resources) -> ReserveRequest {
    ReserveRequest {
        holder: holder.to_owned(),
        node: node.to_owned(),
        kind: Kind::Pull,
        class: Class::Work,
        amount,
    }
}

fn cleanup(holder: &str, amount: Resources) -> ReserveRequest {
    ReserveRequest {
        holder: holder.to_owned(),
        node: DOMAIN.to_owned(),
        kind: Kind::Log,
        class: Class::Cleanup,
        amount,
    }
}

fn ledger(d: &Path) -> Ledger {
    Ledger::open(d, cfg()).unwrap()
}

fn good_limits() -> SpecLimits {
    SpecLimits {
        memory_bytes: Some(64 * MIB),
        cpus: Some(1.5),
        pids: Some(32),
        disk_bytes: Some(128 * MIB),
        wall_clock_secs: None,
    }
}

fn fake_cgroup(controllers: &str) -> tempfile::TempDir {
    let d = tmp();
    std::fs::write(d.path().join("cgroup.controllers"), controllers).unwrap();
    d
}

// ---- ledger: flood, ancestors, headroom ----------------------------------------------

#[test]
fn ledger_a_flood_of_concurrent_reservations_never_oversubscribes() {
    let d = tmp();
    let l = Arc::new(ledger(d.path()));
    l.add_grant(DOMAIN, "tenant", small(Dim::Streams, 40))
        .unwrap();
    let barrier = Arc::new(Barrier::new(16));
    let granted = Arc::new(AtomicUsize::new(0));
    let refused = Arc::new(AtomicUsize::new(0));
    let handles: Vec<_> = (0..16)
        .map(|t| {
            let (l, b, g, r) = (l.clone(), barrier.clone(), granted.clone(), refused.clone());
            std::thread::spawn(move || {
                b.wait();
                for i in 0..10 {
                    let mut q = req(&format!("stream:{t}-{i}"), "tenant", small(Dim::Streams, 1));
                    q.kind = Kind::Stream;
                    match l.reserve(q) {
                        Ok(_) => g.fetch_add(1, Ordering::SeqCst),
                        Err(AdmissionError::Exhausted { node, dim, .. }) => {
                            assert_eq!(node, "tenant");
                            assert_eq!(dim, Dim::Streams);
                            r.fetch_add(1, Ordering::SeqCst)
                        }
                        Err(e) => panic!("unexpected refusal: {e}"),
                    };
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(
        granted.load(Ordering::SeqCst),
        40,
        "exactly the grant's limit"
    );
    assert_eq!(refused.load(Ordering::SeqCst), 120);
    assert_eq!(l.usage("tenant").unwrap().streams, 40);
    assert!(l.audit().is_empty(), "{:?}", l.audit());
    // The same ledger, reopened from disk, holds the same 40.
    drop(l);
    let again = ledger(d.path());
    assert_eq!(again.usage("tenant").unwrap().streams, 40);
    assert_eq!(again.holders().len(), 40);
}

#[test]
fn ledger_a_child_grant_cannot_create_capacity_by_delegation() {
    let d = tmp();
    let l = ledger(d.path());
    let work = cfg().work_budget().unwrap();
    // A child may not be wider than its parent.
    let too_wide = small(Dim::MemoryBytes, work.memory_bytes + 1);
    let e = l.add_grant(DOMAIN, "wide", too_wide).unwrap_err();
    assert!(e.to_string().contains("wider-than-parent"), "{e}");
    // Two children each within the parent's limit, together over it.
    let half_plus = work.memory_bytes / 2 + MIB;
    l.add_grant(DOMAIN, "a", small(Dim::MemoryBytes, half_plus))
        .unwrap();
    l.add_grant(DOMAIN, "b", small(Dim::MemoryBytes, half_plus))
        .unwrap();
    l.reserve(req("a1", "a", small(Dim::MemoryBytes, half_plus)))
        .unwrap();
    let e = l
        .reserve(req("b1", "b", small(Dim::MemoryBytes, half_plus)))
        .unwrap_err();
    match &e {
        AdmissionError::Exhausted { node, dim, .. } => {
            assert_eq!(node, DOMAIN, "the exhausted budget is named");
            assert_eq!(*dim, Dim::MemoryBytes);
        }
        other => panic!("{other:?}"),
    }
    assert!(e.refusal().reason.contains("budget-exhausted"));
    assert_eq!(e.refusal().field, "limits.memory_bytes");
    // Nothing was charged by the refusal.
    assert!(l.reservation("b1").is_none());
    assert_eq!(l.usage("b").unwrap(), Resources::default());
    // A grandchild is charged to all three levels.
    // (a's limits are memory only, so a pids grant under it would be wider.)
    let e = l
        .add_grant("a", "a-child", small(Dim::Pids, 5))
        .unwrap_err();
    assert!(e.to_string().contains("wider-than-parent"), "{e}");
    l.add_grant(DOMAIN, "p", small(Dim::Pids, 9)).unwrap();
    l.add_grant("p", "a-child", small(Dim::Pids, 5)).unwrap();
    l.reserve(req("gc1", "a-child", small(Dim::Pids, 5)))
        .unwrap();
    assert_eq!(l.usage("p").unwrap().pids, 5);
    assert_eq!(l.usage(DOMAIN).unwrap().pids, 5);
    assert!(l.audit().is_empty());
}

#[test]
fn ledger_defeat_without_ancestor_accounting_the_audit_detects_oversubscription() {
    let d = tmp();
    let l = ledger(d.path());
    let work = cfg().work_budget().unwrap();
    let half_plus = work.memory_bytes / 2 + MIB;
    l.add_grant(DOMAIN, "a", small(Dim::MemoryBytes, half_plus))
        .unwrap();
    l.add_grant(DOMAIN, "b", small(Dim::MemoryBytes, half_plus))
        .unwrap();
    l.set_defeat(Defeat::SkipAncestors);
    l.reserve(req("a1", "a", small(Dim::MemoryBytes, half_plus)))
        .unwrap();
    // With ancestor accounting dropped, the second reservation is wrongly accepted.
    l.reserve(req("b1", "b", small(Dim::MemoryBytes, half_plus)))
        .expect("the defeated ledger over-admits");
    let v = l.audit();
    assert!(
        v.iter().any(|x| matches!(
            x,
            Violation::Oversubscribed { node, dim: Dim::MemoryBytes, .. } if node == DOMAIN
        )),
        "the delegated oversubscription is detected: {v:?}"
    );
    // The same sequence on an undefeated ledger is refused, and its audit stays empty.
    let d2 = tmp();
    let ok = ledger(d2.path());
    ok.add_grant(DOMAIN, "a", small(Dim::MemoryBytes, half_plus))
        .unwrap();
    ok.add_grant(DOMAIN, "b", small(Dim::MemoryBytes, half_plus))
        .unwrap();
    ok.reserve(req("a1", "a", small(Dim::MemoryBytes, half_plus)))
        .unwrap();
    assert!(ok
        .reserve(req("b1", "b", small(Dim::MemoryBytes, half_plus)))
        .is_err());
    assert!(ok.audit().is_empty());
}

#[test]
fn ledger_work_never_reaches_the_headroom_or_the_control_plane_reserve() {
    let d = tmp();
    let l = ledger(d.path());
    let c = cfg();
    let work = c.work_budget().unwrap();
    // Work may use exactly the work budget in memory.
    l.reserve(req(
        "fill",
        DOMAIN,
        small(Dim::MemoryBytes, work.memory_bytes),
    ))
    .unwrap();
    // One byte more is refused, though capacity still holds the reserves.
    let e = l
        .reserve(req("one-more", DOMAIN, small(Dim::MemoryBytes, 1)))
        .unwrap_err();
    assert!(matches!(
        e,
        AdmissionError::Exhausted {
            dim: Dim::MemoryBytes,
            ..
        }
    ));
    // Records: fill the work budget, then a cleanup record is still admitted.
    l.reserve(req("rec", DOMAIN, small(Dim::Records, work.records)))
        .unwrap();
    assert!(l
        .reserve(req("rec2", DOMAIN, small(Dim::Records, 1)))
        .is_err());
    l.reserve(cleanup("denial-1", small(Dim::Records, 60)))
        .unwrap();
    // The pool is bounded too: cleanup cannot grow without limit.
    let e = l
        .reserve(cleanup("denial-2", small(Dim::Records, 41)))
        .unwrap_err();
    assert!(matches!(
        e,
        AdmissionError::HeadroomExhausted {
            dim: Dim::Records,
            ..
        }
    ));
    l.reserve(cleanup("denial-3", small(Dim::Records, 40)))
        .unwrap();
    assert_eq!(l.cleanup_usage().records, 100);
    // Cleanup charged no grant, so the work budget is unchanged.
    assert_eq!(l.usage(DOMAIN).unwrap().records, work.records);
    assert!(l.audit().is_empty(), "{:?}", l.audit());
    // Releasing a denial record frees headroom, not work budget.
    assert!(l.release_uncgrouped("denial-1").unwrap());
    assert_eq!(l.cleanup_usage().records, 40);
}

#[test]
fn ledger_a_domain_without_headroom_or_with_oversized_reserves_is_refused_at_open() {
    let d = tmp();
    let mut c = cfg();
    c.headroom.records = 0;
    assert!(Ledger::open(d.path(), c).is_err(), "no record headroom");
    let mut c = cfg();
    c.headroom.log_bytes = 0;
    assert!(Ledger::open(d.path(), c).is_err(), "no log headroom");
    let mut c = cfg();
    c.control_plane.memory_bytes = c.capacity.memory_bytes + 1;
    let e = Ledger::open(d.path(), c).unwrap_err();
    assert!(e.to_string().contains("exceed the capacity"), "{e}");
}

#[test]
fn ledger_prepared_running_and_stopping_all_hold_their_charge() {
    let d = tmp();
    let l = ledger(d.path());
    let cg = fake_cgroup("cpu memory pids\n");
    let r = l
        .admit_workload(
            "inc:one",
            DOMAIN,
            &good_limits(),
            cg.path(),
            DiskGuarantee::Observed,
            StorageCapability::PROVEN_TODAY,
        )
        .unwrap();
    assert_eq!(r.phase, Some(Phase::Prepared));
    assert_eq!(r.amount.containers, 1);
    assert_eq!(r.amount.cpu_millis, 1500);
    let held = l.usage(DOMAIN).unwrap();
    for p in [Phase::Running, Phase::Stopping] {
        l.set_phase("inc:one", p).unwrap();
        assert_eq!(
            l.usage(DOMAIN).unwrap(),
            held,
            "{p:?} still holds the whole charge"
        );
    }
    let e = l.set_phase("inc:one", Phase::Running).unwrap_err();
    assert!(e.to_string().contains("phase-backwards"), "{e}");
    assert!(l.set_phase("nope", Phase::Running).is_err());
    assert!(l.release_uncgrouped("inc:one").unwrap());
    assert!(
        !l.release_uncgrouped("inc:one").unwrap(),
        "release is idempotent"
    );
    assert_eq!(l.usage(DOMAIN).unwrap(), Resources::default());
}

#[test]
fn ledger_a_repeated_identical_reserve_is_idempotent_and_a_changed_one_conflicts() {
    let d = tmp();
    let l = ledger(d.path());
    let a = l.reserve(req("h", DOMAIN, small(Dim::Pulls, 1))).unwrap();
    let b = l.reserve(req("h", DOMAIN, small(Dim::Pulls, 1))).unwrap();
    assert_eq!(a, b);
    assert_eq!(l.usage(DOMAIN).unwrap().pulls, 1, "charged once");
    let e = l
        .reserve(req("h", DOMAIN, small(Dim::Pulls, 2)))
        .unwrap_err();
    assert!(matches!(e, AdmissionError::HolderConflict { .. }));
    assert!(
        l.reserve(req("", DOMAIN, small(Dim::Pulls, 1))).is_err(),
        "empty holder"
    );
    assert!(
        l.reserve(req("z", DOMAIN, Resources::default())).is_err(),
        "empty ask"
    );
    assert!(l
        .reserve(req("z", "no-such-grant", small(Dim::Pulls, 1)))
        .is_err());
    let huge = small(Dim::LogBytes, u64::MAX);
    assert!(l.reserve(req("big", DOMAIN, huge)).is_err());
    l.add_grant(
        DOMAIN,
        "g",
        Resources {
            pulls: 2,
            ..Resources::default()
        },
    )
    .unwrap();
    assert!(
        l.add_grant(DOMAIN, "g", Resources::default()).is_err(),
        "duplicate grant"
    );
}

// ---- ledger: persistence, crash, corruption -------------------------------------------

#[test]
fn ledger_a_reservation_that_cannot_be_stored_is_refused_and_charges_nothing() {
    let d = tmp();
    let l = ledger(d.path());
    l.reserve(req("kept", DOMAIN, small(Dim::Pulls, 1)))
        .unwrap();
    l.set_write_failure(true);
    let e = l
        .reserve(req("new", DOMAIN, small(Dim::Pulls, 1)))
        .unwrap_err();
    assert!(matches!(e, AdmissionError::PersistenceFailed(_)), "{e}");
    assert!(l.reservation("new").is_none());
    // A release that cannot be stored keeps the charge: capacity is never freed on
    // an outcome that is not durable.
    let e = l.release_uncgrouped("kept").unwrap_err();
    assert!(matches!(e, AdmissionError::PersistenceFailed(_)));
    assert_eq!(l.usage(DOMAIN).unwrap().pulls, 1);
    l.set_write_failure(false);
    assert!(l.release_uncgrouped("kept").unwrap());
    // And the disk agrees with memory.
    drop(l);
    assert_eq!(
        ledger(d.path()).usage(DOMAIN).unwrap(),
        Resources::default()
    );
}

#[test]
fn ledger_crash_cleanup_releases_only_against_a_complete_live_inventory() {
    let d = tmp();
    {
        let l = ledger(d.path());
        for h in ["inc:live", "inc:dead", "pull:dead"] {
            l.reserve(req(h, DOMAIN, small(Dim::Pulls, 1))).unwrap();
        }
        // The process "crashes": the ledger is dropped with three reservations.
    }
    let l = ledger(d.path());
    assert_eq!(
        l.holders().len(),
        3,
        "nothing is forgotten across a restart"
    );
    let live: BTreeSet<String> = ["inc:live".to_owned()].into();
    // An inventory that is not complete releases nothing.
    let e = l.reconcile(&live, false).unwrap_err();
    assert!(matches!(e, AdmissionError::InventoryIncomplete));
    assert_eq!(l.holders().len(), 3);
    let mut gone = l.reconcile(&live, true).unwrap();
    gone.sort();
    assert_eq!(gone, vec!["inc:dead".to_owned(), "pull:dead".to_owned()]);
    assert_eq!(l.holders(), live);
    assert_eq!(l.usage(DOMAIN).unwrap().pulls, 1);
}

#[test]
fn ledger_a_corrupt_state_file_and_a_second_opener_are_refused_not_reset() {
    let d = tmp();
    let l = ledger(d.path());
    l.reserve(req("h", DOMAIN, small(Dim::Pulls, 1))).unwrap();
    // A second process on the same directory is refused while the first holds it.
    let e = Ledger::open(d.path(), cfg()).unwrap_err();
    assert!(matches!(e, AdmissionError::Locked(_)), "{e}");
    drop(l);
    // A changed configuration is refused, not adopted.
    let mut other = cfg();
    other.capacity.memory_bytes += 1;
    let e = Ledger::open(d.path(), other).unwrap_err();
    assert!(e.to_string().contains("config-changed"), "{e}");
    // A torn state file is corrupt. It is not read as empty.
    let file = d.path().join("admission.json");
    let bytes = std::fs::read(&file).unwrap();
    std::fs::write(&file, &bytes[..bytes.len() / 2]).unwrap();
    let e = Ledger::open(d.path(), cfg()).unwrap_err();
    assert!(matches!(e, AdmissionError::Corrupt(_)), "{e}");
    assert_eq!(
        std::fs::read(&file).unwrap().len(),
        bytes.len() / 2,
        "not rewritten"
    );
}

// ---- ledger: workload admission refusals ----------------------------------------------

#[test]
fn ledger_a_workload_with_a_missing_or_zero_limit_is_refused_before_any_charge() {
    let d = tmp();
    let l = ledger(d.path());
    let cg = fake_cgroup("cpu memory pids\n");
    let admit = |lim: &SpecLimits| {
        l.admit_workload(
            "inc:x",
            DOMAIN,
            lim,
            cg.path(),
            DiskGuarantee::Observed,
            StorageCapability::PROVEN_TODAY,
        )
    };
    type Edit = Box<dyn Fn(&mut SpecLimits)>;
    let cases: Vec<(&str, Edit)> = vec![
        ("limits.memory_bytes", Box::new(|l| l.memory_bytes = None)),
        (
            "limits.memory_bytes",
            Box::new(|l| l.memory_bytes = Some(0)),
        ),
        ("limits.pids", Box::new(|l| l.pids = None)),
        ("limits.cpus", Box::new(|l| l.cpus = None)),
        ("limits.cpus", Box::new(|l| l.cpus = Some(0.0))),
        ("limits.cpus", Box::new(|l| l.cpus = Some(f64::NAN))),
        ("limits.disk_bytes", Box::new(|l| l.disk_bytes = None)),
    ];
    for (field, edit) in cases {
        let mut lim = good_limits();
        edit(&mut lim);
        let e = admit(&lim).unwrap_err();
        assert!(matches!(e, AdmissionError::UnboundedLimit { .. }), "{e}");
        assert_eq!(e.refusal().field, field);
    }
    assert!(l.holders().is_empty(), "no refusal charged anything");
    assert!(admit(&good_limits()).is_ok());
}

#[test]
fn ledger_an_absent_cgroup_controller_refuses_admission_with_no_charge() {
    let d = tmp();
    let l = ledger(d.path());
    let admit = |cg: &Path| {
        l.admit_workload(
            "inc:x",
            DOMAIN,
            &good_limits(),
            cg,
            DiskGuarantee::Observed,
            StorageCapability::PROVEN_TODAY,
        )
    };
    let no_memory = fake_cgroup("cpu pids\n");
    let e = admit(no_memory.path()).unwrap_err();
    assert!(matches!(e, AdmissionError::CgroupUnavailable { .. }), "{e}");
    assert!(
        e.to_string().contains("memory controller is not delegated"),
        "{e}"
    );
    assert_eq!(
        e.refusal().missing_capability.as_deref(),
        Some("cgroup-controllers")
    );
    let no_pids = fake_cgroup("cpu memory\n");
    assert!(admit(no_pids.path()).is_err());
    let unreadable = tmp();
    assert!(
        admit(unreadable.path()).is_err(),
        "no controller list proves nothing"
    );
    assert!(l.holders().is_empty());
    let all = fake_cgroup("cpu memory pids io\n");
    assert!(admit(all.path()).is_ok());
}

#[test]
fn ledger_a_hard_disk_guarantee_is_refused_because_no_hard_bound_is_proven() {
    let d = tmp();
    let l = ledger(d.path());
    let cg = fake_cgroup("cpu memory pids\n");
    assert_eq!(StorageCapability::PROVEN_TODAY, StorageCapability::Observed);
    let e = l
        .admit_workload(
            "inc:hard",
            DOMAIN,
            &good_limits(),
            cg.path(),
            DiskGuarantee::Hard,
            StorageCapability::PROVEN_TODAY,
        )
        .unwrap_err();
    assert!(matches!(e, AdmissionError::UnsupportedDiskGuarantee));
    assert_eq!(e.refusal().missing_capability.as_deref(), Some("disk:hard"));
    assert!(l.holders().is_empty());
    // The prjquota mount option is not a proof: the probe's answer does not change this.
    let _ = fastenv::quota::has_prjquota(d.path());
    assert_eq!(StorageCapability::PROVEN_TODAY, StorageCapability::Observed);
}

// ---- volumes -------------------------------------------------------------------------

struct Fixed(Vec<(&'static str, Life)>);
impl Liveness for Fixed {
    fn life(&self, inc: &str) -> Life {
        self.0
            .iter()
            .find(|(i, _)| *i == inc)
            .map_or(Life::Unknown, |(_, l)| *l)
    }
}

fn nv(id: &str, retain: Retain) -> NewVolume {
    NewVolume {
        id: id.to_owned(),
        owner: "p1".to_owned(),
        scope: "shop/db".to_owned(),
        byte_budget: 4 * MIB,
        inode_budget: 100,
        retain,
        shared_readonly: false,
        guarantee: DiskGuarantee::Observed,
    }
}

fn setup() -> (tempfile::TempDir, Ledger, Volumes) {
    let d = tmp();
    let l = ledger(&d.path().join("ledger"));
    let v = Volumes::open(&d.path().join("vol")).unwrap();
    (d, l, v)
}

fn create(v: &Volumes, l: &Ledger, id: &str, retain: Retain) -> VolumeRecord {
    v.create(nv(id, retain), l, DOMAIN, StorageCapability::PROVEN_TODAY)
        .unwrap()
}

fn attach_w(
    v: &Volumes,
    inc: &str,
    gen: u64,
    life: &dyn Liveness,
) -> Result<WriteToken, VolumeError> {
    v.attach(
        "p1",
        "shop/db",
        "data",
        inc,
        Access::ExclusiveWrite,
        gen,
        life,
    )
}

#[test]
fn volume_ownership_budgets_and_generation_survive_a_restart() {
    let (d, l, v) = setup();
    create(&v, &l, "data", Retain::Retain);
    assert_eq!(
        l.usage(DOMAIN).unwrap().writable_bytes,
        4 * MIB,
        "budget is reserved"
    );
    let t = attach_w(&v, "inc-a", 0, &Fixed(vec![])).unwrap();
    assert_eq!(t.generation, 1);
    drop(v);
    let v = Volumes::open(&d.path().join("vol")).unwrap();
    let r = v.get("data").unwrap();
    assert_eq!(
        (
            r.owner.as_str(),
            r.byte_budget,
            r.inode_budget,
            r.generation
        ),
        ("p1", 4 * MIB, 100, 1)
    );
    assert_eq!(r.attachments.len(), 1);
    v.check_write(&t)
        .expect("the stored writer is still the writer");
}

#[test]
fn volume_a_second_writer_needs_proof_the_first_is_terminated() {
    let (_d, l, v) = setup();
    create(&v, &l, "data", Retain::Retain);
    let a = attach_w(&v, "inc-a", 0, &Fixed(vec![])).unwrap();
    for life in [Life::Live, Life::Unknown] {
        let e = attach_w(&v, "inc-b", 1, &Fixed(vec![("inc-a", life)])).unwrap_err();
        assert!(matches!(e, VolumeError::WriterAttached { .. }), "{e}");
        assert!(e.to_string().contains("writer-attached"));
    }
    v.check_write(&a).unwrap();
    assert!(v.audit().is_empty());
    // Proof arrives: the handover happens and the old token dies at once.
    let b = attach_w(&v, "inc-b", 1, &Fixed(vec![("inc-a", Life::Terminated)])).unwrap();
    assert_eq!(b.generation, 2);
    assert!(matches!(
        v.check_write(&a),
        Err(VolumeError::StaleWriter { .. })
    ));
    v.check_write(&b).unwrap();
    assert_eq!(v.get("data").unwrap().attachments.len(), 1);
    assert!(v.audit().is_empty());
}

#[test]
fn volume_a_stale_generation_is_refused_by_compare_and_swap() {
    let (_d, l, v) = setup();
    create(&v, &l, "data", Retain::Retain);
    attach_w(&v, "inc-a", 0, &Fixed(vec![])).unwrap();
    let dead = Fixed(vec![("inc-a", Life::Terminated)]);
    let e = attach_w(&v, "inc-b", 0, &dead).unwrap_err();
    assert!(
        matches!(
            e,
            VolumeError::StaleGeneration {
                expected: 0,
                current: 1
            }
        ),
        "{e}"
    );
    assert_eq!(e.refusal().field, "volume.generation");
    attach_w(&v, "inc-b", 1, &dead).unwrap();
}

#[test]
fn volume_racing_writers_leave_exactly_one() {
    let (_d, l, v) = setup();
    create(&v, &l, "data", Retain::Retain);
    let v = Arc::new(v);
    let barrier = Arc::new(Barrier::new(12));
    let won = Arc::new(AtomicUsize::new(0));
    let handles: Vec<_> = (0..12)
        .map(|i| {
            let (v, b, w) = (v.clone(), barrier.clone(), won.clone());
            std::thread::spawn(move || {
                b.wait();
                let life = Fixed(vec![]);
                let r = v.attach(
                    "p1",
                    "shop/db",
                    "data",
                    &format!("inc-{i}"),
                    Access::ExclusiveWrite,
                    0,
                    &life,
                );
                if r.is_ok() {
                    w.fetch_add(1, Ordering::SeqCst);
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(won.load(Ordering::SeqCst), 1);
    assert!(v.audit().is_empty());
    assert_eq!(v.get("data").unwrap().attachments.len(), 1);
}

#[test]
fn volume_defeat_without_fencing_the_two_writer_fixture_is_detected() {
    let (_d, l, v) = setup();
    create(&v, &l, "data", Retain::Retain);
    attach_w(&v, "inc-a", 0, &Fixed(vec![])).unwrap();
    v.set_defeat(VolumeDefeat::NoFencing);
    // Stale generation and a live writer, and the defeated registry accepts anyway.
    attach_w(&v, "inc-b", 0, &Fixed(vec![("inc-a", Life::Live)]))
        .expect("the defeated registry over-admits");
    let violations = v.audit();
    assert!(
        violations.iter().any(
            |x| matches!(x, VolumeViolation::TwoWriters { writers, .. } if writers.len() == 2)
        ),
        "{violations:?}"
    );
    // The same sequence with fencing on is refused and stays clean.
    let (_d2, l2, v2) = setup();
    create(&v2, &l2, "data", Retain::Retain);
    attach_w(&v2, "inc-a", 0, &Fixed(vec![])).unwrap();
    assert!(attach_w(&v2, "inc-b", 0, &Fixed(vec![("inc-a", Life::Live)])).is_err());
    assert!(v2.audit().is_empty());
}

#[test]
fn volume_unsupported_access_foreign_principals_and_scopes_are_refused() {
    let (_d, l, v) = setup();
    create(&v, &l, "data", Retain::Retain);
    for bad in ["multi-write", "shared-write", "rw", ""] {
        let e = Access::parse(bad).unwrap_err();
        assert!(e.to_string().contains("unsupported"), "{bad}: {e}");
    }
    assert_eq!(
        Access::parse("exclusive-write").unwrap(),
        Access::ExclusiveWrite
    );
    let none = Fixed(vec![]);
    // Another principal.
    let e = v
        .attach("p2", "shop/db", "data", "i", Access::ReadOnly, 0, &none)
        .unwrap_err();
    assert!(matches!(e, VolumeError::Foreign(_)));
    // Another service scope: no write, and no read unless explicitly shared.
    let e = v
        .attach(
            "p1",
            "shop/web",
            "data",
            "i",
            Access::ExclusiveWrite,
            0,
            &none,
        )
        .unwrap_err();
    assert!(matches!(e, VolumeError::Foreign(_)));
    let e = v
        .attach("p1", "shop/web", "data", "i", Access::ReadOnly, 0, &none)
        .unwrap_err();
    assert!(matches!(e, VolumeError::Foreign(_)));
    // An explicitly shared read-only volume crosses scopes for reading only.
    let mut shared = nv("shared", Retain::Retain);
    shared.shared_readonly = true;
    v.create(shared, &l, DOMAIN, StorageCapability::PROVEN_TODAY)
        .unwrap();
    v.attach("p1", "shop/web", "shared", "i", Access::ReadOnly, 0, &none)
        .unwrap();
    assert!(v
        .attach(
            "p1",
            "shop/web",
            "shared",
            "j",
            Access::ExclusiveWrite,
            0,
            &none
        )
        .is_err());
    assert!(v.audit().is_empty());
}

#[test]
fn volume_removing_a_service_detaches_but_never_deletes_retained_data() {
    let (_d, l, v) = setup();
    create(&v, &l, "data", Retain::Retain);
    let dir = v.data_dir("data");
    std::fs::write(dir.join("rows"), b"precious").unwrap();
    attach_w(&v, "inc-a", 0, &Fixed(vec![])).unwrap();
    // A live writer blocks the release, and nothing is detached.
    let e = v
        .release_scope("p1", "shop/db", &Fixed(vec![("inc-a", Life::Live)]))
        .unwrap_err();
    assert!(matches!(e, VolumeError::WriterAttached { .. }));
    assert_eq!(v.get("data").unwrap().attachments.len(), 1);
    let n = v
        .release_scope("p1", "shop/db", &Fixed(vec![("inc-a", Life::Terminated)]))
        .unwrap();
    assert_eq!(n, 1);
    assert!(v.get("data").unwrap().attachments.is_empty());
    assert_eq!(std::fs::read(dir.join("rows")).unwrap(), b"precious");
    // Retain policy: an explicit delete is still refused.
    let e = v.delete("p1", "data", &l).unwrap_err();
    assert!(matches!(e, VolumeError::RetainedByPolicy(_)), "{e}");
    assert!(dir.join("rows").exists());
    assert_eq!(
        l.usage(DOMAIN).unwrap().writable_bytes,
        4 * MIB,
        "budget stays held"
    );
    // The new generation's writer needs the next generation number, and finds the data.
    let b = attach_w(&v, "inc-b", 1, &Fixed(vec![])).unwrap();
    assert_eq!(b.generation, 2);
    assert_eq!(std::fs::read(dir.join("rows")).unwrap(), b"precious");
}

#[test]
fn volume_delete_on_request_needs_the_owner_a_detached_volume_and_releases_the_budget() {
    let (_d, l, v) = setup();
    create(&v, &l, "scratch", Retain::DeleteOnRequest);
    let none = Fixed(vec![]);
    v.attach(
        "p1",
        "shop/db",
        "scratch",
        "inc-a",
        Access::ExclusiveWrite,
        0,
        &none,
    )
    .unwrap();
    assert!(matches!(
        v.delete("p1", "scratch", &l),
        Err(VolumeError::Attached(_))
    ));
    assert!(v
        .detach(
            "p1",
            "scratch",
            "inc-a",
            &Fixed(vec![("inc-a", Life::Live)])
        )
        .is_err());
    assert!(v
        .detach(
            "p1",
            "scratch",
            "inc-a",
            &Fixed(vec![("inc-a", Life::Terminated)])
        )
        .unwrap());
    assert!(matches!(
        v.delete("p2", "scratch", &l),
        Err(VolumeError::Foreign(_))
    ));
    v.delete("p1", "scratch", &l).unwrap();
    assert!(v.get("scratch").is_none());
    assert!(!v.data_dir("scratch").exists());
    assert_eq!(l.usage(DOMAIN).unwrap().writable_bytes, 0);
}

#[test]
fn volume_unbounded_budgets_and_an_unproven_hard_guarantee_are_refused_with_no_charge() {
    let (_d, l, v) = setup();
    let mut z = nv("z", Retain::Retain);
    z.byte_budget = 0;
    assert!(v
        .create(z, &l, DOMAIN, StorageCapability::PROVEN_TODAY)
        .is_err());
    let mut z = nv("z", Retain::Retain);
    z.inode_budget = 0;
    assert!(v
        .create(z, &l, DOMAIN, StorageCapability::PROVEN_TODAY)
        .is_err());
    let mut h = nv("h", Retain::Retain);
    h.guarantee = DiskGuarantee::Hard;
    let e = v
        .create(h, &l, DOMAIN, StorageCapability::PROVEN_TODAY)
        .unwrap_err();
    assert_eq!(e.refusal().missing_capability.as_deref(), Some("disk:hard"));
    assert!(matches!(
        v.create(
            nv("../x", Retain::Retain),
            &l,
            DOMAIN,
            StorageCapability::PROVEN_TODAY
        ),
        Err(VolumeError::Invalid(_))
    ));
    // A budget larger than the grant is an admission refusal and leaves no volume.
    let mut big = nv("big", Retain::Retain);
    big.byte_budget = cfg().capacity.writable_bytes * 2;
    let e = v
        .create(big, &l, DOMAIN, StorageCapability::PROVEN_TODAY)
        .unwrap_err();
    assert!(
        matches!(e, VolumeError::Admission(AdmissionError::Exhausted { .. })),
        "{e}"
    );
    assert!(v.ids().is_empty());
    assert!(l.holders().is_empty());
}

#[test]
fn volume_a_create_that_cannot_be_stored_leaves_no_reservation_and_no_directory() {
    let (_d, l, v) = setup();
    v.set_write_failure(true);
    let e = v
        .create(
            nv("data", Retain::Retain),
            &l,
            DOMAIN,
            StorageCapability::PROVEN_TODAY,
        )
        .unwrap_err();
    assert!(matches!(e, VolumeError::PersistenceFailed(_)), "{e}");
    assert!(v.get("data").is_none());
    assert!(!v.data_dir("data").exists());
    assert!(l.holders().is_empty());
    v.set_write_failure(false);
    create(&v, &l, "data", Retain::Retain);
    // An attach that cannot be stored changes nothing.
    v.set_write_failure(true);
    assert!(attach_w(&v, "inc-a", 0, &Fixed(vec![])).is_err());
    assert!(v.get("data").unwrap().attachments.is_empty());
    assert_eq!(v.get("data").unwrap().generation, 0);
}

#[test]
fn volume_budget_is_observed_not_enforced() {
    let (_d, l, v) = setup();
    create(&v, &l, "data", Retain::Retain);
    let dir = v.data_dir("data");
    // The writer is NOT stopped at the 4 MiB budget. This test pins that down so no
    // document or capability can claim a hard bound the code does not have.
    std::fs::write(dir.join("big"), vec![7u8; (6 * MIB) as usize]).unwrap();
    for i in 0..150 {
        std::fs::write(dir.join(format!("f{i}")), b"x").unwrap();
    }
    let u = v.observe_usage("data").unwrap();
    assert!(u.bytes >= 6 * MIB, "{u:?}");
    assert!(u.over_bytes, "overshoot is reported after the fact");
    assert!(u.over_inodes, "{u:?}");
}

#[test]
fn volume_liveness_from_the_journal_is_conservative() {
    assert_eq!(life_of(Lifecycle::Exited), Life::Terminated);
    assert_eq!(life_of(Lifecycle::Removed), Life::Terminated);
    for l in [Lifecycle::Failed, Lifecycle::Uncertain] {
        assert_eq!(life_of(l), Life::Unknown);
    }
    for l in [
        Lifecycle::Created,
        Lifecycle::Preparing,
        Lifecycle::Prepared,
        Lifecycle::Activating,
        Lifecycle::Running,
        Lifecycle::Stopping,
    ] {
        assert_eq!(life_of(l), Life::Live, "{l:?}");
    }
    let d = tmp();
    let (j, _) = fastenv::journal::Journal::open(
        d.path(),
        fastenv::journal::Options::new("boot-1", "/fastenv"),
    )
    .unwrap();
    let jl = JournalLiveness(&j);
    assert_eq!(jl.life("not-a-uuid"), Life::Unknown);
    assert_eq!(
        jl.life("00000000-0000-4000-8000-000000000001"),
        Life::Unknown
    );
}

// ---- real cgroup v2 -------------------------------------------------------------------

/// The delegated subtree of the invoking user, or a recorded skip.
fn delegated(test: &str) -> Option<PathBuf> {
    let cg = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let root = delegation_root(&cg, Path::new("/sys/fs/cgroup"));
    let usable = root.as_ref().is_some_and(|r| {
        std::fs::read_to_string(r.join("cgroup.controllers"))
            .map(|c| {
                ["cpu", "memory", "pids"]
                    .iter()
                    .all(|n| c.split_whitespace().any(|x| x == *n))
            })
            .unwrap_or(false)
    });
    if usable {
        root
    } else {
        record_skip(
            "runtime_admission",
            &format!(
                "{test}: no delegated cgroup v2 subtree with cpu, memory and pids for this uid"
            ),
        );
        None
    }
}

fn run_in(cg: &RunCgroup, script: &str) -> std::process::Child {
    // The child waits on its stdin, the parent moves it into the cgroup, then the
    // parent releases it. Nothing runs outside the cgroup, and the test needs no
    // code between fork and exec.
    let mut c = Command::new("sh");
    c.arg("-c")
        .arg(format!("read _go; {script}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = c.spawn().expect("spawn the workload");
    std::fs::write(cg.path.join("cgroup.procs"), child.id().to_string())
        .expect("move the workload into its cgroup");
    use std::io::Write as _;
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"go\n").unwrap();
    child
}

fn wait_for(child: &mut std::process::Child, secs: u64) -> std::process::ExitStatus {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(s) = child.try_wait().unwrap() {
            return s;
        }
        if Instant::now() > end {
            let _ = child.kill();
            panic!("the workload did not finish in {secs}s");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn unique(tag: &str) -> String {
    format!("admtest-{tag}-{}", std::process::id())
}

#[test]
fn real_cgroup_admission_sees_the_delegated_controllers() {
    let Some(root) = delegated("real_cgroup_admission_sees_the_delegated_controllers") else {
        return;
    };
    let lim = Limits {
        memory: Some(64 * MIB),
        pids: Some(16),
        cpus: Some(1.0),
        cpu_weight: None,
    };
    check_controllers(&root, &lim).expect("cpu, memory and pids are delegated here");
    let d = tmp();
    let l = ledger(d.path());
    let r = l
        .admit_workload(
            "inc:real",
            DOMAIN,
            &good_limits(),
            &root,
            DiskGuarantee::Observed,
            StorageCapability::PROVEN_TODAY,
        )
        .unwrap();
    assert_eq!(r.amount.memory_bytes, 64 * MIB);
    // Group OOM and swap zero are written for real.
    let cg = RunCgroup::create_under(&root, &unique("files"), &lim).unwrap();
    let read = |f: &str| {
        std::fs::read_to_string(cg.path.join(f))
            .unwrap()
            .trim()
            .to_owned()
    };
    assert_eq!(read("memory.max"), (64 * MIB).to_string());
    assert_eq!(read("memory.swap.max"), "0");
    assert_eq!(read("memory.oom.group"), "1");
    assert_eq!(read("pids.max"), "16");
    assert_eq!(read("cpu.max"), "100000 100000");
}

#[test]
fn real_cgroup_memory_group_oom_kills_the_group_and_is_the_only_exit_event() {
    let name = "real_cgroup_memory_group_oom_kills_the_group_and_is_the_only_exit_event";
    let Some(root) = delegated(name) else { return };
    let lim = Limits {
        memory: Some(48 * MIB),
        pids: Some(64),
        ..Limits::default()
    };
    let cg = RunCgroup::create_under(&root, &unique("oom"), &lim).unwrap();
    let before = read_counters(&cg.path);
    // `sort` must hold the single 300 MB line in memory, so it passes memory.max.
    let mut c = run_in(
        &cg,
        "head -c 300000000 /dev/zero | tr '\\0' a | sort > /dev/null",
    );
    let status = wait_for(&mut c, 60);
    let after = read_counters(&cg.path);
    let ev = events_between(&before, &after);
    assert!(
        ev.iter().any(|e| matches!(e, LimitEvent::OomKilled { .. })),
        "an OOM kill is recorded: {ev:?} ({before:?} -> {after:?})"
    );
    assert!(
        after.oom_group_kill > 0,
        "the whole group was killed: {after:?}"
    );
    assert!(
        status.signal().is_some() || !status.success(),
        "the workload did not finish: {status:?}"
    );
    assert_eq!(ev.iter().filter(|e| e.is_exit()).count(), 1);
    cg.kill_all();
    let procs = std::fs::read_to_string(cg.path.join("cgroup.procs")).unwrap();
    assert!(procs.trim().is_empty(), "no process of the group survives");
}

#[test]
fn real_cgroup_pid_creation_is_refused_without_an_exit() {
    let name = "real_cgroup_pid_creation_is_refused_without_an_exit";
    let Some(root) = delegated(name) else { return };
    let lim = Limits {
        pids: Some(4),
        ..Limits::default()
    };
    let cg = RunCgroup::create_under(&root, &unique("pids"), &lim).unwrap();
    let before = read_counters(&cg.path);
    let mut c = run_in(
        &cg,
        "for i in 1 2 3 4 5 6 7 8; do sleep 1 & done 2>/dev/null; wait",
    );
    let status = wait_for(&mut c, 30);
    let after = read_counters(&cg.path);
    let ev = events_between(&before, &after);
    assert!(
        ev.iter()
            .any(|e| matches!(e, LimitEvent::PidCreationRefused { .. })),
        "the kernel refused forks and said so: {ev:?}"
    );
    assert!(
        ev.iter().all(|e| !e.is_exit()),
        "refused forks are not an exit: {ev:?}"
    );
    assert_eq!(after.oom_kill, 0);
    assert!(
        status.signal().is_none(),
        "the shell was not killed: {status:?}"
    );
}

#[test]
fn real_cgroup_cpu_quota_throttles_and_does_not_kill() {
    let name = "real_cgroup_cpu_quota_throttles_and_does_not_kill";
    let Some(root) = delegated(name) else { return };
    let lim = Limits {
        cpus: Some(0.1),
        ..Limits::default()
    };
    let cg = RunCgroup::create_under(&root, &unique("cpu"), &lim).unwrap();
    let before = read_counters(&cg.path);
    let mut c = run_in(&cg, "i=0; while [ $i -lt 400000 ]; do i=$((i+1)); done");
    let status = wait_for(&mut c, 120);
    let after = read_counters(&cg.path);
    let ev = events_between(&before, &after);
    assert!(
        ev.iter()
            .any(|e| matches!(e, LimitEvent::CpuThrottled { periods, .. } if *periods > 0)),
        "cpu.max held the group back: {ev:?}"
    );
    assert!(status.success(), "throttling does not kill: {status:?}");
    assert!(ev.iter().all(|e| !e.is_exit()));
    assert_eq!(after.oom_kill, 0);
}

// ---- the setup-job hand-over (native-setup-job-writes-its-service-volume) ------------------

fn hand_over(
    v: &Volumes,
    inc: &str,
    target: &str,
    gen: u64,
    life: &dyn Liveness,
    service_live: Option<&str>,
) -> Result<WriteToken, VolumeError> {
    let live = || service_live.map(str::to_owned);
    v.attach_hand_over(
        "p1",
        "shop/initdb",
        "data",
        inc,
        gen,
        life,
        &HandOver {
            service_scope: target,
            service_live: &live,
        },
    )
}

#[test]
fn volume_hand_over_admits_the_job_then_the_service_on_what_it_wrote() {
    let (_d, l, v) = setup();
    create(&v, &l, "data", Retain::Retain);
    let job = hand_over(&v, "job-a", "shop/db", 0, &Fixed(vec![]), None).unwrap();
    v.check_write(&job).unwrap();
    std::fs::write(v.data_dir("data").join("PG_VERSION"), b"16").unwrap();
    // The job is proven ended: the service takes the one writer and the job's token dies.
    let ended = Fixed(vec![("job-a", Life::Terminated)]);
    let svc = attach_w(&v, "svc", 1, &ended).unwrap();
    assert!(v.check_write(&job).is_err());
    v.check_write(&svc).unwrap();
    assert!(v.data_dir("data").join("PG_VERSION").is_file());
    assert!(v.audit().is_empty());
}

#[test]
fn volume_hand_over_is_refused_while_the_service_runs() {
    let (_d, l, v) = setup();
    create(&v, &l, "data", Retain::Retain);
    // A live incarnation of the service that holds nothing of the volume.
    let e = hand_over(&v, "job-a", "shop/db", 0, &Fixed(vec![]), Some("svc")).unwrap_err();
    assert!(matches!(e, VolumeError::ServiceLive { .. }), "{e}");
    assert!(e.to_string().contains("service-live"), "{e}");
    assert!(v.get("data").unwrap().attachments.is_empty());
    // The service's own writer, running or not proven ended.
    attach_w(&v, "svc", 0, &Fixed(vec![])).unwrap();
    for life in [Life::Live, Life::Unknown] {
        let running = Fixed(vec![("svc", life)]);
        let e = hand_over(&v, "job-a", "shop/db", 1, &running, None).unwrap_err();
        assert!(e.to_string().contains("service-live"), "{e}");
    }
}

#[test]
fn volume_a_job_with_no_ordering_before_the_service_is_refused() {
    let (_d, l, v) = setup();
    create(&v, &l, "data", Retain::Retain);
    // No hand-over declared: the refusal a deploy met at 13405b316.
    let e = v
        .attach(
            "p1",
            "shop/initdb",
            "data",
            "job-a",
            Access::ExclusiveWrite,
            0,
            &Fixed(vec![]),
        )
        .unwrap_err();
    assert!(
        matches!(e, VolumeError::Foreign(_)) && e.to_string().contains("ordered before"),
        "{e}"
    );
    // Ordered before another service than the one the volume belongs to.
    let e = hand_over(&v, "job-a", "shop/api", 0, &Fixed(vec![]), None).unwrap_err();
    assert!(
        matches!(e, VolumeError::Foreign(_)) && e.to_string().contains("not-ordered"),
        "{e}"
    );
    assert!(v.get("data").unwrap().attachments.is_empty());
}

#[test]
fn volume_two_concurrent_writers_are_refused_during_a_hand_over() {
    let (_d, l, v) = setup();
    create(&v, &l, "data", Retain::Retain);
    hand_over(&v, "job-a", "shop/db", 0, &Fixed(vec![]), None).unwrap();
    let running = Fixed(vec![("job-a", Life::Live)]);
    // A second job, then the service as a writer, then the service as a reader.
    let second = hand_over(&v, "job-b", "shop/db", 1, &running, None).unwrap_err();
    let writer = attach_w(&v, "svc", 1, &running).unwrap_err();
    let reader = v
        .attach(
            "p1",
            "shop/db",
            "data",
            "svc-ro",
            Access::ReadOnly,
            1,
            &running,
        )
        .unwrap_err();
    for e in [second, writer, reader] {
        assert!(e.to_string().contains("writer-attached"), "{e}");
    }
    assert_eq!(v.get("data").unwrap().attachments.len(), 1);
}

// ---- read-only attach from another scope (melt-native-read-only-volume-mounts) ---------------

#[test]
fn volume_read_only_attach_from_another_scope_needs_shared_readonly_and_never_writes() {
    let (_d, l, v) = setup();
    let mut shared = nv("data", Retain::Retain);
    shared.shared_readonly = true;
    v.create(shared, &l, DOMAIN, StorageCapability::PROVEN_TODAY)
        .unwrap();
    let ro = |inc: &str| {
        v.attach(
            "p1",
            "shop/worker",
            "data",
            inc,
            Access::ReadOnly,
            0,
            &Fixed(vec![]),
        )
    };
    // A shared-readonly volume admits a reader from another scope.
    ro("worker-a").unwrap();
    // A write through the same scope is refused `foreign`, by name.
    let e = v
        .attach(
            "p1",
            "shop/worker",
            "data",
            "worker-w",
            Access::ExclusiveWrite,
            0,
            &Fixed(vec![]),
        )
        .unwrap_err();
    assert!(
        matches!(e, VolumeError::Foreign(_)) && e.to_string().contains("own service scope"),
        "{e}"
    );
    // A volume not registered shared-readonly refuses the read-only attach, by name.
    create(&v, &l, "private", Retain::Retain);
    let e = v
        .attach(
            "p1",
            "shop/worker",
            "private",
            "worker-b",
            Access::ReadOnly,
            0,
            &Fixed(vec![]),
        )
        .unwrap_err();
    assert!(
        matches!(e, VolumeError::Foreign(_))
            && e.to_string().contains("private is not shared read-only"),
        "{e}"
    );
}
