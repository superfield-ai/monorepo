//! Seal migration and KEK rotation tests (ADR 0026, ADR 0005).
//!
//! Honest scope: tier "local two-process" at most. Here the operator seal
//! service is a thread in this test process with its own 0700 directory and
//! key, one UID. The two-process run is `tests/seal_migration_process.rs`. A
//! crash is a failpoint that fails a step after the effect it names reached
//! the disk, then the runtime is dropped and a new one opens the same files.
//! It is not a process kill or a power cut. Every secret is a synthetic
//! marker. No real hardware seal and no second host.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::*;
use crate::approval::{
    ApprovalAction, ApprovalFault, ApprovalRequest, Approver, ApproverTier, Bundle, Roster,
    RosterEntry, SoftwareApprover,
};
use crate::operator_seal::{spawn, SealService, ServiceAdmin, ServiceHandle, OP_MARK, OP_REGISTER};
use crate::policy::tests::{policy, rule};
use crate::policy::{Constraints, DeliveryMode, RuleKind};
use crate::runtime::TeamRequestSpec;

const STORE: [u8; 16] = [9; 16];
const APP: u32 = 1000;
const ADMIN: u32 = 2;
const RESPONDER: u32 = 1;
const MARK1: &[u8] = b"SYNTHETIC-KEK-ROTATION-ROOT-one-71c2";
const MARK2: &[u8] = b"SYNTHETIC-KEK-ROTATION-ROOT-two-0d9e";
const MARK3: &[u8] = b"SYNTHETIC-KEK-ROTATION-DB-pass-5b47";
const PATHS: [&str; 3] = ["/app/one", "/app/two", "/app/db"];

struct Env {
    dir: tempfile::TempDir,
    time: Arc<AtomicU64>,
}

fn env() -> Env {
    // Short and private: the operator socket path must fit in 107 bytes.
    let base = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("skm-")
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    Env {
        dir,
        time: Arc::new(AtomicU64::new(1_000)),
    }
}

impl Env {
    fn cfg(&self) -> Config {
        let time = Arc::clone(&self.time);
        let mut c = Config::new(&self.dir.path().join("store"), STORE);
        c.admins = BTreeSet::from([ADMIN]);
        c.responders = BTreeSet::from([RESPONDER]);
        c.brokers = [(3000, "prov-a".to_string())].into_iter().collect();
        c.clock = Arc::new(move || time.load(Ordering::SeqCst));
        c
    }

    fn operator_cfg(&self, socket: &std::path::Path) -> Config {
        let mut c = self.cfg();
        c.seal_service = Some(socket.to_path_buf());
        c
    }

    /// A store with a vault of three secrets, one of them with two versions.
    fn stocked(&self) -> Runtime {
        std::fs::create_dir_all(self.dir.path().join("store")).unwrap();
        std::fs::set_permissions(
            self.dir.path().join("store"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let rt = Runtime::bootstrap(self.cfg()).unwrap();
        rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
        rt.init_vault(ADMIN).unwrap();
        let v = |b: &[u8]| Zeroizing::new(b.to_vec());
        rt.import_secret(ADMIN, APP, PATHS[0], 1, "prov-a", v(MARK1))
            .unwrap();
        rt.import_secret(ADMIN, APP, PATHS[1], 1, "prov-a", v(MARK2))
            .unwrap();
        rt.import_secret(ADMIN, APP, PATHS[2], 1, "prov-a", v(MARK3))
            .unwrap();
        rt
    }

    fn store(&self, name: &str) -> std::path::PathBuf {
        self.dir.path().join("store").join(name)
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

/// The local operator seal service: its own 0700 directory and its own key.
struct Service {
    _handle: ServiceHandle,
    socket: std::path::PathBuf,
}

fn service(e: &Env) -> Service {
    let svc_dir = e.dir.path().join("svc");
    let socket = e.dir.path().join("s.sock");
    let svc = SealService::open_or_create(&svc_dir).unwrap();
    let uid = unsafe { libc::getuid() };
    Service {
        _handle: spawn(Arc::new(svc), &socket, uid).unwrap(),
        socket,
    }
}

/// Every active secret, opened by the live runtime's seal.
fn readable(rt: &Runtime) -> Vec<Vec<u8>> {
    let g = rt.guard().unwrap();
    let (v, s) = (g.vault.as_ref().unwrap(), g.seal.as_ref().unwrap());
    PATHS
        .iter()
        .map(|p| {
            v.open_entry(s, v.latest_active(p).unwrap())
                .unwrap()
                .to_vec()
        })
        .collect()
}

fn expected() -> Vec<Vec<u8>> {
    vec![MARK1.to_vec(), MARK2.to_vec(), MARK3.to_vec()]
}

/// Whether a runtime started with `cfg` serves every entry.
fn serves(cfg: Config) -> bool {
    match Runtime::open(cfg) {
        Ok((rt, _)) => readable(&rt) == expected(),
        Err(_) => false,
    }
}

fn counter(rt: &Runtime) -> u64 {
    rt.guard().unwrap().vault.as_ref().unwrap().counter
}

fn kek_epoch(rt: &Runtime) -> u64 {
    rt.guard().unwrap().vault.as_ref().unwrap().kek_epoch
}

fn disk_vault(e: &Env, seal: &dyn SealBackend) -> Result<Vault, VaultFault> {
    let b = vault::read_file(&e.store(VAULT_FILE)).unwrap();
    Vault::decode(&b, seal).map(|x| x.0)
}

/// No file under `dir` holds a marker.
fn no_plaintext(dir: &std::path::Path) {
    for ent in std::fs::read_dir(dir).unwrap() {
        let p = ent.unwrap().path();
        if p.is_dir() {
            no_plaintext(&p);
        } else if let Ok(b) = std::fs::read(&p) {
            for m in [MARK1, MARK2, MARK3] {
                assert!(!b.windows(m.len()).any(|w| w == m), "{p:?}");
            }
        }
    }
}

// ---- a KEK rotation -----------------------------------------------------------

#[test]
fn a_kek_rotation_keeps_every_entry_readable_and_the_old_kek_opens_nothing() {
    let e = env();
    let rt = e.stocked();
    let old_file = std::fs::read(e.store(VAULT_FILE)).unwrap();
    let before = counter(&rt);
    let rep = rt.seal_migrate(ADMIN, &SealTarget::RotateKek).unwrap();
    assert_eq!(
        (rep.entries_rewrapped, rep.from_epoch, rep.to_epoch),
        (3, 1, 2)
    );
    assert_eq!(rep.vault_counter, before + 1);
    assert_eq!(readable(&rt), expected());
    assert_eq!(kek_epoch(&rt), 2);
    // The old KEK is kept for the recovery window and opens nothing new.
    let retired = SoftwareSeal::open_retired(&e.store("kek")).unwrap();
    assert_eq!(retired.epoch(), 1);
    let live = rt.guard().unwrap().vault.clone().unwrap();
    assert!(!live.opens_with(&retired));
    assert!(Vault::decode(&std::fs::read(e.store(VAULT_FILE)).unwrap(), &retired).is_err());
    // The new KEK is the file KEK now and the old vault file no longer opens
    // under it.
    let now = SoftwareSeal::open(&e.store("kek")).unwrap();
    assert_eq!(now.epoch(), 2);
    assert!(Vault::decode(&old_file, &now).is_err());
    assert!(!SoftwareSeal::has_next(&e.store("kek")));
    no_plaintext(e.dir.path());
    drop(rt);
    assert!(serves(e.cfg()));
}

#[test]
fn a_second_rotation_waits_for_the_erase_and_the_erase_needs_the_drill() {
    let e = env();
    let rt = e.stocked();
    assert_eq!(
        rt.erase_retired_seal(ADMIN),
        Err(Refusal::Vault(VaultFault::NothingToRetire))
    );
    rt.seal_migrate(ADMIN, &SealTarget::RotateKek).unwrap();
    assert_eq!(
        rt.seal_migrate(ADMIN, &SealTarget::RotateKek),
        Err(Refusal::Vault(VaultFault::SealRetirePending))
    );
    assert_eq!(rt.erase_retired_seal(ADMIN + 1), Err(Refusal::Unauthorized));
    assert!(SoftwareSeal::has_retired(&e.store("kek")));
    rt.erase_retired_seal(ADMIN).unwrap();
    assert!(!SoftwareSeal::has_retired(&e.store("kek")));
    rt.seal_migrate(ADMIN, &SealTarget::RotateKek).unwrap();
    assert_eq!(kek_epoch(&rt), 3);
    assert_eq!(readable(&rt), expected());
    drop(rt);
    assert!(serves(e.cfg()));
}

#[test]
fn the_erase_is_refused_when_the_old_material_still_opens_the_vault() {
    // A drill that finds the old key still opens the vault must not erase.
    let e = env();
    let rt = e.stocked();
    rt.seal_migrate(ADMIN, &SealTarget::RotateKek).unwrap();
    // Plant the live KEK as the "retired" one: it opens everything.
    let live = e.store("kek/software.kek");
    let retired = e.store("kek/software.kek.retired");
    std::fs::copy(&live, &retired).unwrap();
    assert_eq!(
        rt.erase_retired_seal(ADMIN),
        Err(Refusal::Vault(VaultFault::Tampered))
    );
    assert!(retired.exists());
}

// ---- a migration to the operator seal ------------------------------------------

#[test]
fn a_migration_to_the_operator_seal_keeps_every_entry_readable() {
    let e = env();
    let svc = service(&e);
    let rt = e.stocked();
    let old_file = std::fs::read(e.store(VAULT_FILE)).unwrap();
    let rep = rt
        .seal_migrate(
            ADMIN,
            &SealTarget::Operator {
                socket: svc.socket.clone(),
            },
        )
        .unwrap();
    assert_eq!(rep.entries_rewrapped, 3);
    assert_eq!(rep.from_profile, "software-sealed-development");
    assert_eq!(rep.to_profile, crate::operator_seal::PROFILE);
    assert_eq!(readable(&rt), expected());
    // The old software KEK stays for the window and opens nothing new.
    let old_kek = SoftwareSeal::open(&e.store("kek")).unwrap();
    let live = rt.guard().unwrap().vault.clone().unwrap();
    assert!(!live.opens_with(&old_kek));
    assert!(disk_vault(&e, &old_kek).is_err());
    no_plaintext(e.dir.path());
    drop(rt);
    // The operator configuration opens it. The software one refuses and
    // leaves the files alone.
    assert!(serves(e.operator_cfg(&svc.socket)));
    assert!(Runtime::open(e.cfg()).is_err());
    assert!(serves(e.operator_cfg(&svc.socket)));
    // The pre-migration file opens under no operator seal.
    let op = OperatorSeal::connect_unix(
        &svc.socket,
        operator_seal::load_instance(&e.store(""), false).unwrap(),
        unsafe { libc::getuid() },
    )
    .unwrap();
    assert!(Vault::decode(&old_file, &op).is_err());
}

#[test]
fn the_operator_service_down_refuses_and_changes_nothing() {
    let e = env();
    let rt = e.stocked();
    let before = std::fs::read(e.store(VAULT_FILE)).unwrap();
    let dead = e.dir.path().join("none.sock");
    assert!(rt
        .seal_migrate(ADMIN, &SealTarget::Operator { socket: dead })
        .is_err());
    assert_eq!(std::fs::read(e.store(VAULT_FILE)).unwrap(), before);
    assert_eq!(readable(&rt), expected());
}

// ---- a slow seal service (testing-design.md, "Time bounds under disk stall") ----

/// As [`service`], with the service itself, to slow one operation down.
fn slowable_service(e: &Env) -> (Arc<SealService>, Service) {
    let socket = e.dir.path().join("s.sock");
    let svc = Arc::new(SealService::open_or_create(&e.dir.path().join("svc")).unwrap());
    let uid = unsafe { libc::getuid() };
    let handle = spawn(Arc::clone(&svc), &socket, uid).unwrap();
    (
        svc,
        Service {
            _handle: handle,
            socket,
        },
    )
}

/// A store sealed by `front`'s service, with a next KEK staged there.
fn staged_rotation(e: &Env, front: &Service) -> Arc<Runtime> {
    let rt = e.stocked();
    let target = SealTarget::Operator {
        socket: front.socket.clone(),
    };
    rt.seal_migrate(ADMIN, &target).unwrap();
    assert_eq!(ServiceAdmin::unix(&front.socket).stage(), Ok(2));
    Arc::new(rt)
}

/// Starts a rotation whose mark the service holds back for `mark`, and returns
/// once the service has that request.
fn rotation_waiting_for_its_mark(
    rt: &Arc<Runtime>,
    svc: &SealService,
    mark: Duration,
) -> std::thread::JoinHandle<Result<SealMigrationReport, Refusal>> {
    svc.stall(OP_MARK, mark);
    let rt = Arc::clone(rt);
    let rotation = std::thread::spawn(move || rt.seal_migrate(ADMIN, &SealTarget::RotateKek));
    let begun = Instant::now();
    while svc.stalls() == 0 {
        assert!(!rotation.is_finished(), "the rotation ended with no mark");
        assert!(begun.elapsed() < Duration::from_secs(60), "no mark");
        std::thread::sleep(Duration::from_millis(10));
    }
    rotation
}

#[test]
fn a_slow_mark_delays_a_rotation_and_holds_back_no_denial() {
    let e = env();
    let (svc, front) = slowable_service(&e);
    let rt = staged_rotation(&e, &front);
    // Longer than the 5 s a call answered from memory may take, and long
    // beside the denial's own disk writes on a stalled disk.
    let mark = Duration::from_secs(25);
    let rotation = rotation_waiting_for_its_mark(&rt, &svc, mark);
    let asked = Instant::now();
    rt.deny(RESPONDER, Scope::Principal(APP)).unwrap();
    assert!(
        asked.elapsed() < mark - Duration::from_secs(5),
        "the denial took {:?}",
        asked.elapsed()
    );
    assert!(!rotation.is_finished(), "the denial waited for the mark");
    assert_eq!(rotation.join().unwrap().unwrap().to_epoch, 2);
    // The service has the mark, so it promotes.
    assert_eq!(ServiceAdmin::unix(&front.socket).promote(2), Ok(()));
}

#[test]
fn a_mark_the_service_refuses_poisons_the_vault() {
    let e = env();
    let (svc, front) = slowable_service(&e);
    let rt = staged_rotation(&e, &front);
    let rotation = rotation_waiting_for_its_mark(&rt, &svc, Duration::from_secs(3));
    // Revoked after the commit and before the mark is decided.
    let id = operator_seal::load_instance(&e.store(""), false).unwrap();
    OperatorSeal::connect_unix(&front.socket, id, unsafe { libc::getuid() })
        .unwrap()
        .revoke()
        .unwrap();
    assert_eq!(rotation.join().unwrap(), Err(Refusal::Unavailable));
    let value = Zeroizing::new(MARK1.to_vec());
    assert_eq!(
        rt.import_secret(ADMIN, APP, "/app/four", 1, "prov-a", value),
        Err(vf(VaultFault::Poisoned))
    );
}

#[test]
fn a_migration_of_a_live_vault_refuses_a_registration_over_five_seconds() {
    let e = env();
    let (svc, front) = slowable_service(&e);
    let rt = e.stocked();
    let before = std::fs::read(e.store(VAULT_FILE)).unwrap();
    svc.stall(OP_REGISTER, Duration::from_secs(20));
    let begun = Instant::now();
    let target = SealTarget::Operator {
        socket: front.socket.clone(),
    };
    assert_eq!(
        rt.seal_migrate(ADMIN, &target),
        Err(vf(VaultFault::Seal(SealError::Unavailable)))
    );
    assert!(begun.elapsed() < Duration::from_secs(20));
    assert_eq!(std::fs::read(e.store(VAULT_FILE)).unwrap(), before);
    assert_eq!(readable(&rt), expected());
}

#[test]
fn a_new_vault_waits_for_a_slow_registration() {
    let e = env();
    let (svc, front) = slowable_service(&e);
    let dir = e.store("");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let rt = Runtime::bootstrap(e.operator_cfg(&front.socket)).unwrap();
    rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
    svc.stall(OP_REGISTER, Duration::from_secs(8));
    let begun = Instant::now();
    rt.init_vault(ADMIN).unwrap();
    assert!(begun.elapsed() >= Duration::from_secs(8));
}

#[test]
fn migration_from_the_operator_seal_is_refused() {
    let e = env();
    let svc = service(&e);
    let rt = e.stocked();
    let t = SealTarget::Operator {
        socket: svc.socket.clone(),
    };
    rt.seal_migrate(ADMIN, &t).unwrap();
    // A rotation of the service's own KEK needs a staged KEK (ADR 0037):
    // with none staged it is refused by name and changes nothing.
    assert_eq!(
        rt.seal_migrate(ADMIN, &SealTarget::RotateKek),
        Err(Refusal::Vault(VaultFault::Seal(
            crate::seal::SealError::RotationState
        )))
    );
    // A migration to the operator seal again is refused by the same name.
    assert_eq!(
        rt.seal_migrate(
            ADMIN,
            &SealTarget::Operator {
                socket: svc.socket.clone()
            }
        ),
        Err(Refusal::Vault(VaultFault::OperatorSealMigration))
    );
    // Erase the old software KEK after the drill: the operator seal serves.
    rt.erase_retired_seal(ADMIN).unwrap();
    assert!(!SoftwareSeal::exists(&e.store("kek")));
    drop(rt);
    assert!(serves(e.operator_cfg(&svc.socket)));
}

// ---- a crash at each step ------------------------------------------------------

const POINTS: [&str; 5] = [
    "new_key",
    "rewrap_half",
    "before_activation",
    "after_activation",
    "after_install",
];

fn crash_at(point: &'static str, f: impl FnOnce() -> Result<SealMigrationReport, Refusal>) {
    seal_migration::CRASH.with(|c| c.set(Some(point)));
    let r = f();
    seal_migration::CRASH.with(|c| c.set(None));
    assert_eq!(r, Err(Refusal::Unavailable), "{point}");
}

/// Before the activation record the old vault is the valid one.
fn activated(point: &str) -> bool {
    matches!(point, "after_activation" | "after_install")
}

#[test]
fn a_crash_at_each_step_of_a_kek_rotation_leaves_one_valid_vault() {
    for point in POINTS {
        let e = env();
        let rt = e.stocked();
        let before = counter(&rt);
        crash_at(point, || rt.seal_migrate(ADMIN, &SealTarget::RotateKek));
        drop(rt);
        // Restart: exactly the old vault or exactly the new one, all entries.
        let (rt, _) = Runtime::open(e.cfg()).unwrap_or_else(|x| panic!("{point}: {x:?}"));
        assert_eq!(readable(&rt), expected(), "{point}");
        let (want_counter, want_epoch) = if activated(point) {
            (before + 1, 2)
        } else {
            (before, 1)
        };
        assert_eq!(
            (counter(&rt), kek_epoch(&rt)),
            (want_counter, want_epoch),
            "{point}"
        );
        // The files agree: no leftover file, and the KEK on disk is the
        // vault's epoch. A staged key that never activated is erased.
        assert!(!e.store(VAULT_NEW_FILE).exists(), "{point}");
        assert!(!SoftwareSeal::has_next(&e.store("kek")), "{point}");
        assert_eq!(
            SoftwareSeal::open(&e.store("kek")).unwrap().epoch(),
            want_epoch
        );
        assert_eq!(SoftwareSeal::has_retired(&e.store("kek")), activated(point));
        // The old KEK opens none of an activated vault.
        if activated(point) {
            let retired = SoftwareSeal::open_retired(&e.store("kek")).unwrap();
            let live = rt.guard().unwrap().vault.clone().unwrap();
            assert!(!live.opens_with(&retired), "{point}");
        }
        no_plaintext(e.dir.path());
        drop(rt);
        // A second restart still serves, and the rotation can be redone.
        assert!(serves(e.cfg()), "{point}");
        if !activated(point) {
            let (rt, _) = Runtime::open(e.cfg()).unwrap();
            rt.confirm_reconcile(RESPONDER).unwrap();
            rt.seal_migrate(ADMIN, &SealTarget::RotateKek).unwrap();
            assert_eq!(readable(&rt), expected(), "{point}");
        }
    }
}

/// How many of the two configurations start and serve every entry.
fn valid_configs(old: &Config, new: &Config) -> usize {
    usize::from(serves(old.clone())) + usize::from(serves(new.clone()))
}

#[test]
fn a_crash_at_each_step_of_an_operator_migration_leaves_one_valid_vault() {
    for point in POINTS {
        let e = env();
        let svc = service(&e);
        let rt = e.stocked();
        let before = counter(&rt);
        let target = SealTarget::Operator {
            socket: svc.socket.clone(),
        };
        crash_at(point, || rt.seal_migrate(ADMIN, &target));
        drop(rt);
        let (old, new) = (e.cfg(), e.operator_cfg(&svc.socket));
        // Never neither, never both.
        assert_eq!(valid_configs(&old, &new), 1, "{point}");
        // The valid one is the old before the record and the new after it.
        assert_eq!(serves(new.clone()), activated(point), "{point}");
        assert_eq!(serves(old.clone()), !activated(point), "{point}");
        // The refused configuration did not damage anything: both again.
        assert_eq!(valid_configs(&old, &new), 1, "{point}");
        let cfg = if activated(point) { new } else { old };
        let (rt, _) = Runtime::open(cfg).unwrap();
        assert_eq!(
            counter(&rt),
            if activated(point) { before + 1 } else { before },
            "{point}"
        );
        assert!(!e.store(VAULT_NEW_FILE).exists(), "{point}");
        no_plaintext(e.dir.path());
    }
}

#[test]
fn defeat_without_the_activation_record_a_crash_leaves_no_valid_vault() {
    // Defeat run: the new file is installed with no journal record. The same
    // check that counts one valid vault above must count none, so a missing
    // atomic record is caught by it.
    let e = env();
    let svc = service(&e);
    let rt = e.stocked();
    seal_migration::DEFEAT_ACTIVATION_RECORD.with(|c| c.set(true));
    let r = rt.seal_migrate(
        ADMIN,
        &SealTarget::Operator {
            socket: svc.socket.clone(),
        },
    );
    seal_migration::DEFEAT_ACTIVATION_RECORD.with(|c| c.set(false));
    assert_eq!(r, Err(Refusal::Unavailable));
    drop(rt);
    assert_eq!(valid_configs(&e.cfg(), &e.operator_cfg(&svc.socket)), 0);
}

#[test]
fn defeat_without_the_activation_record_a_kek_rotation_loses_the_vault() {
    let e = env();
    let rt = e.stocked();
    seal_migration::DEFEAT_ACTIVATION_RECORD.with(|c| c.set(true));
    let r = rt.seal_migrate(ADMIN, &SealTarget::RotateKek);
    seal_migration::DEFEAT_ACTIVATION_RECORD.with(|c| c.set(false));
    assert_eq!(r, Err(Refusal::Unavailable));
    drop(rt);
    // The new file is installed, the journal does not know it and the staged
    // KEK is erased as uncommitted: the vault is unreadable.
    assert!(!serves(e.cfg()));
}

#[test]
fn a_planted_file_that_is_not_the_committed_one_is_not_rolled_forward() {
    let e = env();
    let rt = e.stocked();
    let good = std::fs::read(e.store(VAULT_FILE)).unwrap();
    drop(rt);
    let mut bad = good.clone();
    let n = bad.len() / 2;
    bad[n] ^= 1;
    std::fs::write(e.store(VAULT_NEW_FILE), &bad).unwrap();
    assert!(serves(e.cfg()));
    assert!(!e.store(VAULT_NEW_FILE).exists());
    assert_eq!(std::fs::read(e.store(VAULT_FILE)).unwrap(), good);
}

/// A crash between the creation of the staged KEK file and its sync leaves a
/// short or empty file. No commit used it, so the start erases it. Found by
/// `tests/key_rotation_failure_process.rs` (a SIGKILL during `seal rotate-kek`).
#[test]
fn a_staged_kek_cut_short_by_a_crash_is_erased_and_the_store_starts() {
    for cut in [0usize, 7, 15, 40] {
        let e = env();
        let rt = e.stocked();
        let good = std::fs::read(e.store(VAULT_FILE)).unwrap();
        drop(rt);
        let next = e.store("kek").join(crate::seal::KEK_NEXT_FILE);
        std::fs::write(&next, vec![0x5au8; cut]).unwrap();
        std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(serves(e.cfg()), "cut at {cut} bytes");
        assert!(!next.exists(), "the cut staged KEK stayed");
        assert_eq!(std::fs::read(e.store(VAULT_FILE)).unwrap(), good);
    }
}

/// A whole-size staged file that is not a KEK is not a crash artifact: the
/// start still refuses and keeps it for the operator.
#[test]
fn a_whole_size_staged_file_that_is_not_a_kek_still_refuses_the_start() {
    let e = env();
    let rt = e.stocked();
    drop(rt);
    let next = e.store("kek").join(crate::seal::KEK_NEXT_FILE);
    std::fs::write(&next, vec![0x5au8; 48]).unwrap();
    std::fs::set_permissions(&next, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!serves(e.cfg()));
    assert!(next.exists());
}

// ---- team mode ------------------------------------------------------------------

struct Team {
    approvers: Vec<SoftwareApprover>,
}

fn team() -> Team {
    Team {
        approvers: ["alice", "bob", "carol"]
            .iter()
            .map(|n| SoftwareApprover::generate(n).unwrap())
            .collect(),
    }
}

fn sign(request: &[u8], payload: &[u8], by: &[&str], t: &Team) -> Vec<u8> {
    let req = ApprovalRequest::decode(request).unwrap();
    Bundle {
        request: request.to_vec(),
        payload: payload.to_vec(),
        sigs: by
            .iter()
            .map(|n| {
                t.approvers
                    .iter()
                    .find(|a| a.approver_id() == *n)
                    .unwrap()
                    .approve(&req)
                    .unwrap()
            })
            .collect(),
    }
    .encode()
}

fn enroll(rt: &Runtime, t: &Team) {
    let mut entries: Vec<RosterEntry> = t
        .approvers
        .iter()
        .map(|a| RosterEntry {
            id: a.approver_id().to_string(),
            public_key: a.public_key(),
            tier: ApproverTier::Software,
            revoked: false,
        })
        .collect();
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    let payload = Roster {
        store_id: STORE,
        epoch: 1,
        threshold: 2,
        entries,
    }
    .encode();
    let req = rt
        .approval_request(
            ADMIN,
            &TeamRequestSpec {
                action: ApprovalAction::RosterChange,
                target: String::new(),
                payload: payload.clone(),
                recipient_key_hash: None,
                validity_secs: 300,
            },
        )
        .unwrap();
    rt.approval_execute(ADMIN, &sign(&req, &payload, &["alice", "bob", "carol"], t))
        .unwrap();
}

fn ask(rt: &Runtime, target: &SealTarget) -> PendingRequest {
    rt.seal_migration_request(ADMIN, target, 300).unwrap()
}

fn bundle(rt: &Runtime, t: &Team, target: &SealTarget, by: &[&str]) -> Vec<u8> {
    let p = ask(rt, target);
    sign(&p.request, &p.payload, by, t)
}

#[test]
fn team_mode_refuses_a_plain_admin_call_and_a_quorum_migrates() {
    let e = env();
    let t = team();
    let rt = e.stocked();
    enroll(&rt, &t);
    let before = counter(&rt);
    // A plain administrator call is refused and changes nothing.
    assert_eq!(
        rt.seal_migrate(ADMIN, &SealTarget::RotateKek),
        Err(Refusal::QuorumRequired)
    );
    assert_eq!((counter(&rt), kek_epoch(&rt)), (before, 1));
    assert!(!SoftwareSeal::has_next(&e.store("kek")));
    let target = SealTarget::RotateKek;
    // Below the quorum.
    let one = bundle(&rt, &t, &target, &["alice"]);
    assert_eq!(
        rt.seal_migrate_approved(ADMIN, &one, &target),
        Err(Refusal::Approval(ApprovalFault::BelowQuorum))
    );
    assert_eq!(kek_epoch(&rt), 1);
    // A bundle made for another target does not run this one.
    let other = SealTarget::Operator {
        socket: e.dir.path().join("x.sock"),
    };
    let wrong = bundle(&rt, &t, &other, &["alice", "bob"]);
    assert_eq!(
        rt.seal_migrate_approved(ADMIN, &wrong, &target),
        Err(Refusal::Approval(ApprovalFault::BadPayload))
    );
    // Two of three approve: it runs, once.
    let good = bundle(&rt, &t, &target, &["bob", "carol"]);
    let rep = rt.seal_migrate_approved(ADMIN, &good, &target).unwrap();
    assert_eq!((rep.from_epoch, rep.to_epoch), (1, 2));
    assert_eq!(readable(&rt), expected());
    assert_eq!(
        rt.seal_migrate_approved(ADMIN, &good, &target),
        Err(Refusal::Approval(ApprovalFault::Replayed))
    );
    drop(rt);
    // Team mode and the migration both survive a restart.
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(readable(&rt), expected());
    assert_eq!(kek_epoch(&rt), 2);
    assert_eq!(
        rt.seal_migrate(ADMIN, &SealTarget::RotateKek),
        Err(Refusal::QuorumRequired)
    );
}

#[test]
fn a_bundle_goes_stale_when_the_vault_changes_after_the_request() {
    let e = env();
    let t = team();
    let rt = e.stocked();
    enroll(&rt, &t);
    let target = SealTarget::RotateKek;
    let b = bundle(&rt, &t, &target, &["alice", "bob"]);
    rt.import_secret(
        ADMIN,
        APP,
        "/app/late",
        1,
        "prov-a",
        Zeroizing::new(b"late".to_vec()),
    )
    .unwrap();
    assert!(matches!(
        rt.seal_migrate_approved(ADMIN, &b, &target),
        Err(Refusal::Approval(
            ApprovalFault::BadPayload | ApprovalFault::StalePrecondition
        ))
    ));
    assert_eq!(kek_epoch(&rt), 1);
}

#[test]
fn the_defeat_of_the_quorum_check_is_a_plain_call_that_would_pass() {
    // Without team mode the same plain call succeeds: the refusal above is the
    // quorum rule, not a failure of the migration itself.
    let e = env();
    let rt = e.stocked();
    assert!(rt.seal_migrate(ADMIN, &SealTarget::RotateKek).is_ok());
}

#[test]
fn a_non_admin_call_is_refused() {
    let e = env();
    let rt = e.stocked();
    assert_eq!(
        rt.seal_migrate(APP, &SealTarget::RotateKek),
        Err(Refusal::Unauthorized)
    );
}

// ---- the erase of the retired seal needs a quorum in team mode -----------------

fn retire_bundle(rt: &Runtime, t: &Team, by: &[&str]) -> Vec<u8> {
    let p = rt.seal_retire_request(ADMIN, 300).unwrap();
    sign(&p.request, &p.payload, by, t)
}

/// A team-mode store that rotated its KEK by quorum, so a retired KEK waits.
fn rotated_team_store(e: &Env, t: &Team) -> Runtime {
    let rt = e.stocked();
    enroll(&rt, t);
    let b = bundle(&rt, t, &SealTarget::RotateKek, &["alice", "bob"]);
    rt.seal_migrate_approved(ADMIN, &b, &SealTarget::RotateKek)
        .unwrap();
    assert!(SoftwareSeal::has_retired(&e.store("kek")));
    rt
}

#[test]
fn team_mode_refuses_a_plain_erase_of_the_retired_seal_and_a_quorum_erases_it() {
    let e = env();
    let t = team();
    let rt = e.stocked();
    enroll(&rt, &t);
    // A migration bundle made before the rotation, kept for later.
    let mig = bundle(&rt, &t, &SealTarget::RotateKek, &["alice", "bob"]);
    let b = bundle(&rt, &t, &SealTarget::RotateKek, &["alice", "bob"]);
    rt.seal_migrate_approved(ADMIN, &b, &SealTarget::RotateKek)
        .unwrap();
    assert!(SoftwareSeal::has_retired(&e.store("kek")));
    // A plain administrator call is refused and the retired KEK stays.
    assert_eq!(rt.erase_retired_seal(ADMIN), Err(Refusal::QuorumRequired));
    assert!(SoftwareSeal::has_retired(&e.store("kek")));
    // Below the quorum.
    let one = retire_bundle(&rt, &t, &["alice"]);
    assert_eq!(
        rt.erase_retired_seal_approved(ADMIN, &one),
        Err(Refusal::Approval(ApprovalFault::BelowQuorum))
    );
    assert!(SoftwareSeal::has_retired(&e.store("kek")));
    // A migration bundle does not erase.
    assert!(rt.erase_retired_seal_approved(ADMIN, &mig).is_err());
    assert!(SoftwareSeal::has_retired(&e.store("kek")));
    // Two of three approve: it erases, once.
    let good = retire_bundle(&rt, &t, &["bob", "carol"]);
    rt.erase_retired_seal_approved(ADMIN, &good).unwrap();
    assert!(!SoftwareSeal::has_retired(&e.store("kek")));
    assert_eq!(readable(&rt), expected());
    assert_eq!(
        rt.erase_retired_seal_approved(ADMIN, &good),
        Err(Refusal::Approval(ApprovalFault::Replayed))
    );
    // Nothing is left to retire: no request is made for it.
    assert_eq!(
        rt.seal_retire_request(ADMIN, 300).err(),
        Some(Refusal::Vault(VaultFault::NothingToRetire))
    );
    drop(rt);
    // The approval is in the journal: a restart replays it without a fault.
    let (rt, _) = Runtime::open(e.cfg()).unwrap();
    assert_eq!(readable(&rt), expected());
}

#[test]
fn defeat_a_plain_erase_in_team_mode_runs_without_the_quorum() {
    // The defeat switch removes the quorum rule: the call the test above
    // refuses then erases the retired KEK, so that refusal is the rule.
    let e = env();
    let t = team();
    let rt = rotated_team_store(&e, &t);
    rt.guard().unwrap().cfg.defeat_seal_erase_quorum = true;
    assert_eq!(rt.erase_retired_seal(ADMIN), Ok(()));
    assert!(!SoftwareSeal::has_retired(&e.store("kek")));
}

// ---- a restore under the operator seal -------------------------------------------

#[test]
fn a_backup_under_the_operator_seal_restores_onto_a_new_store_bound_to_a_service() {
    let e = env();
    let svc = service(&e);
    let rt = e.stocked();
    rt.seal_migrate(
        ADMIN,
        &SealTarget::Operator {
            socket: svc.socket.clone(),
        },
    )
    .unwrap();
    rt.erase_retired_seal(ADMIN).unwrap();
    let backup = e.dir.path().join("backup.vault");
    let info = rt.backup_vault(ADMIN, &backup).unwrap();
    let prior = operator_seal::load_instance(&e.store(""), false).unwrap();
    drop(rt);
    let b_dir = e.dir.path().join("b");
    std::fs::create_dir(&b_dir).unwrap();
    std::fs::set_permissions(&b_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut bcfg = Config::new(&b_dir, STORE);
    bcfg.admins = BTreeSet::from([ADMIN]);
    bcfg.responders = BTreeSet::from([RESPONDER]);
    bcfg.seal_service = Some(svc.socket.clone());
    let req = |instance| RestoreRequest {
        uid: ADMIN,
        evidence: FencingEvidence::DevelopmentUnfenced,
        freshness: Freshness::Checkpoint {
            incarnation: info.incarnation,
            counter: info.counter,
            manifest_hash: info.manifest_hash,
        },
        prior_latch: PriorLatch::Unavailable,
        prior_seal_instance: instance,
    };
    // The service instance of the old store is required, and a wrong one
    // opens nothing. Neither leaves a vault or an instance file behind.
    let none = Runtime::restore(bcfg.clone(), &backup, req(None)).err();
    assert_eq!(none, Some(Refusal::Vault(VaultFault::PriorSealRequired)));
    assert!(Runtime::restore(bcfg.clone(), &backup, req(Some([0x55; 16]))).is_err());
    assert!(!b_dir.join(VAULT_FILE).exists());
    assert!(!b_dir.join(operator_seal::INSTANCE_FILE).exists());
    // The restore: a new incarnation, a new service instance, every entry kept.
    let (rt, report) = Runtime::restore(bcfg.clone(), &backup, req(Some(prior))).unwrap();
    assert_eq!(report.new_incarnation, 2);
    assert_eq!(readable(&rt), expected());
    let new = operator_seal::load_instance(&b_dir, false).unwrap();
    assert_ne!(new, prior);
    assert!(!SoftwareSeal::exists(&b_dir.join("kek")));
    no_plaintext(e.dir.path());
    rt.confirm_reconcile(RESPONDER).unwrap();
    drop(rt);
    // The restored store starts under the service, and only under it.
    let (rt, _) = Runtime::open(bcfg).unwrap();
    assert_eq!(readable(&rt), expected());
    drop(rt);
    let mut soft = Config::new(&b_dir, STORE);
    soft.admins = BTreeSet::from([ADMIN]);
    assert!(Runtime::open(soft).is_err());
    // The old instance is still bound to the old incarnation: the backup
    // restores again from it, so a failed restore can be retried. The second
    // restore replaces the first restore's instance at the same incarnation
    // (ADR 0022 and 0029).
    let c_dir = e.dir.path().join("c");
    std::fs::create_dir(&c_dir).unwrap();
    std::fs::set_permissions(&c_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut ccfg = Config::new(&c_dir, STORE);
    ccfg.admins = BTreeSet::from([ADMIN]);
    ccfg.seal_service = Some(svc.socket.clone());
    let (rt, _) = Runtime::restore(ccfg, &backup, req(Some(prior))).unwrap();
    assert_eq!(readable(&rt), expected());
}
