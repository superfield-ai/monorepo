//! Seal migration against the operator seal service as a real second process
//! (ADR 0026, ADR 0022, feature `ccsd-m5-seal-migration-and-kek-rotation`).
//! Evidence tier: advisory, "local two-process".
//!
//! REAL: the `ccsd-seal-service` binary with its own 0700 directory and KEK, and
//! core's runtime and vault code in this test process with its own 0700 store
//! directory and software KEK. The migration moves a software-sealed vault to
//! the service, the service process is killed and restarted, and a secret is
//! released to a broker through the migrated vault. Both processes run as ONE
//! UID (this test's): a second user cannot be used without root, so they are
//! separated by process and by directory only, not by user.
//!
//! NOT PROVEN: a real two-host network, a real host or hardware seal,
//! separate machines, protection from a host root, a crash by process kill or
//! power cut in the middle of the migration (the step-by-step crash matrix in
//! `seal_migration.rs` uses failpoints in one process), or the `ccsd` daemon
//! driving a migration (there is no wire message).
//!
//! - `a_software_vault_migrates_to_a_service_process_and_survives_its_restart`
//! - `a_dead_service_refuses_the_migration_and_leaves_the_vault_alone`

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use support::LISTEN_WAIT;

use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{
    BrokerRequest, Config, Evidence, Liveness, Refusal, Runtime, SealTarget, SessionIds,
};
use zeroize::Zeroizing;

const STORE: [u8; 16] = [7; 16];
const PW: &[u8] = b"SYNTHETIC-MIGRATION-PROCESS-SECRET-2b8e91";
const APP: u32 = 1000;
const BROKER: u32 = 3000;
const PATH: &str = "/app/key";

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("smp-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

struct Service {
    child: Child,
}

impl Service {
    fn start(dir: &Path, socket: &Path) -> Service {
        let _ = std::fs::remove_file(socket);
        let mut child = Command::new(
            &*std::env::var("CARGO_BIN_EXE_ccsd-seal-service")
                .unwrap()
                .leak(),
        )
        .arg("--dir")
        .arg(dir)
        .arg("--socket")
        .arg(socket)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
        let start = Instant::now();
        while !socket.exists() {
            if let Some(s) = child.try_wait().unwrap() {
                panic!("service exited before listening: {s}");
            }
            assert!(start.elapsed() < LISTEN_WAIT, "no socket");
            std::thread::sleep(Duration::from_millis(10));
        }
        Service { child }
    }

    /// Kills the pid this test started.
    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn cfg(store: &Path, seal_socket: Option<&Path>) -> Config {
    let mut c = Config::new(store, STORE);
    c.admins = BTreeSet::from([me()]);
    c.responders = BTreeSet::from([me()]);
    c.brokers = BTreeMap::from([(BROKER, "prov-a".to_string())]);
    c.seal_service = seal_socket.map(Path::to_path_buf);
    c
}

fn policy() -> Vec<u8> {
    Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Authorize]),
                uids: BTreeSet::from([APP]),
                paths: BTreeSet::from(["/app/**".to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        }],
        sources: BTreeMap::new(),
    }
    .encode()
}

/// What a broker gets for `PATH` in a new session: the real release path.
fn released(rt: &Runtime, n: u8) -> Result<Vec<u8>, Refusal> {
    let ids = SessionIds {
        service_id: [n; 16],
        incarnation_id: [n + 100; 16],
        nonce: [n + 50; 16],
        digest: [n + 7; 32],
        job_deadline: None,
    };
    let t = now();
    let req = ccsd_core::policy::Request {
        action: Action::Authorize,
        uid: APP,
        path: PATH.into(),
        tier: 1,
        assurance: 1,
        local_lifetime_secs: 30,
        upstream_lifetime_secs: None,
        scopes: BTreeSet::new(),
        destination: Some("api.example".into()),
        delivery_mode: DeliveryMode::CcsdProxy,
    };
    let id = rt.prepare_session(APP, ids, req)?;
    rt.bind_session(
        APP,
        id,
        Evidence {
            incarnation_id: [n + 100; 16],
            nonce: [n + 50; 16],
            service_id: [n; 16],
            digest: [n + 7; 32],
            observed_at: t,
        },
    )?;
    let s = rt.release_to_broker(
        BROKER,
        id,
        BrokerRequest {
            path: PATH.into(),
            destination: Some("api.example".into()),
            scopes: BTreeSet::new(),
        },
        Liveness {
            incarnation_id: [n + 100; 16],
            observed_at: t,
        },
    )?;
    Ok(s.expose().to_vec())
}

fn open(cfg: Config) -> Result<Runtime, Refusal> {
    let (rt, _) = Runtime::open(cfg)?;
    rt.confirm_reconcile(me())?;
    Ok(rt)
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn a_software_vault_migrates_to_a_service_process_and_survives_its_restart() {
    let svc_dir = private_dir("svc");
    let store_root = private_dir("store");
    let store = store_root.path().join("s");
    std::fs::create_dir(&store).unwrap();
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = svc_dir.path().join("s.sock");
    let svc_data = svc_dir.path().join("data");
    let svc = Service::start(&svc_data, &socket);

    let rt = Runtime::bootstrap(cfg(&store, None)).unwrap();
    rt.apply_policy(me(), &policy()).unwrap();
    rt.init_vault(me()).unwrap();
    rt.import_secret(me(), APP, PATH, 1, "prov-a", Zeroizing::new(PW.to_vec()))
        .unwrap();
    drop(rt);
    // The software-sealed vault serves before the migration.
    let rt = open(cfg(&store, None)).unwrap();
    assert_eq!(released(&rt, 1).unwrap(), PW);
    let report = rt
        .seal_migrate(
            me(),
            &SealTarget::Operator {
                socket: socket.clone(),
            },
        )
        .unwrap();
    assert_eq!(report.entries_rewrapped, 1);
    assert_eq!(report.to_profile, "operator-seal-local");
    assert_eq!(released(&rt, 2).unwrap(), PW);
    drop(rt);
    // The service process dies and a new one starts on the same directory.
    svc.kill();
    assert!(open(cfg(&store, Some(&socket))).is_err(), "no fallback");
    let _svc2 = Service::start(&svc_data, &socket);
    let rt = open(cfg(&store, Some(&socket))).unwrap();
    assert_eq!(released(&rt, 3).unwrap(), PW);
    // The old software KEK, still in the store's directory, opens nothing of
    // the migrated vault, and the software configuration refuses to start.
    drop(rt);
    assert!(Runtime::open(cfg(&store, None)).is_err());
    // After the restore drill the old KEK is erased and the service still serves.
    let rt = open(cfg(&store, Some(&socket))).unwrap();
    rt.erase_retired_seal(me()).unwrap();
    assert_eq!(released(&rt, 4).unwrap(), PW);
    drop(rt);
    for d in [store_root.path(), svc_dir.path()] {
        walk(d, &mut |p| {
            let b = std::fs::read(p).unwrap_or_default();
            assert!(!contains(&b, PW), "{p:?}");
        });
    }
    let _ = &svc_data;
}

#[test]
fn a_dead_service_refuses_the_migration_and_leaves_the_vault_alone() {
    let store_root = private_dir("store2");
    let store = store_root.path().join("s");
    std::fs::create_dir(&store).unwrap();
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
    let rt = Runtime::bootstrap(cfg(&store, None)).unwrap();
    rt.apply_policy(me(), &policy()).unwrap();
    rt.init_vault(me()).unwrap();
    rt.import_secret(me(), APP, PATH, 1, "prov-a", Zeroizing::new(PW.to_vec()))
        .unwrap();
    let before = std::fs::read(store.join("vault.db")).unwrap();
    let dead = store_root.path().join("dead.sock");
    assert!(rt
        .seal_migrate(me(), &SealTarget::Operator { socket: dead })
        .is_err());
    assert_eq!(std::fs::read(store.join("vault.db")).unwrap(), before);
    assert_eq!(released(&rt, 1).unwrap(), PW);
}

fn walk(dir: &Path, f: &mut dyn FnMut(&Path)) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, f);
        } else {
            f(&p);
        }
    }
}

// ---- a store that imported a secret sync (ADR 0041) ------------------------

/// Copies every static secret under `prefix` from `src` to `dst` through the
/// runtime calls the daemon serves for `ccsd-ctl secret sync`: the target's
/// offer, the source's sealed export, and the target's import and commit.
/// Returns the committed (installed, retired).
fn sync_stores(src: &Runtime, dst: &Runtime, admin: u32, prefix: &str, owner: u32) -> (u64, u64) {
    use ccsd_core::runtime::{sync_key_hash, SyncExportReply};
    use ccsd_protocol::sync_wire::{
        SyncExportWire, SyncImportWire, SyncOfferRequestWire, SYNC_EXPORT_RUN, SYNC_OFFER_NEW,
    };
    let offer = dst
        .sync_offer(
            admin,
            &SyncOfferRequestWire {
                prefix: prefix.into(),
                mode: SYNC_OFFER_NEW,
                key_hash: [0; 32],
            },
        )
        .unwrap();
    let key_hash = sync_key_hash(&offer.public_key);
    let reply = src
        .sync_export(
            admin,
            &SyncExportWire {
                offer,
                prefix: prefix.into(),
                revive: Vec::new(),
                mode: SYNC_EXPORT_RUN,
                bundle: Vec::new(),
            },
        )
        .unwrap();
    let SyncExportReply::Exported(exported, entries) = reply else {
        panic!("no export");
    };
    dst.sync_import_begin(
        admin,
        SyncImportWire {
            key_hash,
            source_store_id: exported.store_id,
            source_incarnation: exported.incarnation,
            sender_public: exported.sender_public,
            owner_uid: owner,
            adopt: false,
            accept_source_incarnation: 0,
            revive: Vec::new(),
            count: entries.len() as u64,
        },
    )
    .unwrap();
    for e in entries {
        dst.sync_import_entry(admin, &key_hash, e).unwrap();
    }
    let c = dst.sync_commit(admin, &key_hash).unwrap();
    (c.installed, c.retired)
}

/// What `ccsd-ctl secret sync --check` prints for `prefix`, from the same
/// two reads it makes and its own state function.
fn sync_check(src: &Runtime, dst: &Runtime, admin: u32, prefix: &str) -> Vec<(String, String)> {
    use ccsd_core::runtime::SyncExportReply;
    use ccsd_protocol::sync_wire::{
        SyncExportWire, SyncOfferRequestWire, SyncOfferWire, SYNC_EXPORT_LIST, SYNC_OFFER_CHECK,
        SYNC_SOURCE_ACTIVE,
    };
    let empty = SyncOfferWire {
        store_id: [0; 16],
        incarnation: 0,
        public_key: Vec::new(),
        expires_at: 0,
        rows: Vec::new(),
    };
    let SyncExportReply::List(list) = src
        .sync_export(
            admin,
            &SyncExportWire {
                offer: empty,
                prefix: prefix.into(),
                revive: Vec::new(),
                mode: SYNC_EXPORT_LIST,
                bundle: Vec::new(),
            },
        )
        .unwrap()
    else {
        panic!("no list");
    };
    let rows = dst
        .sync_offer(
            admin,
            &SyncOfferRequestWire {
                prefix: prefix.into(),
                mode: SYNC_OFFER_CHECK,
                key_hash: [0; 32],
            },
        )
        .unwrap()
        .rows;
    list.rows
        .iter()
        .map(|s| {
            let t = rows.iter().find(|r| r.path == s.path);
            let state = ccsd_core::secret_sync_client::check_state(
                &list.store_id,
                list.incarnation,
                Some((s.version, s.state == SYNC_SOURCE_ACTIVE)),
                t,
            );
            (s.path.clone(), state.to_string())
        })
        .collect()
}

const SYNC_SOURCE: [u8; 16] = [8; 16];
const SYNC_PREFIX: &str = "/env/staging";
const SYNC_PATH: &str = "/env/staging/a";
const SYNCED: &[u8] = b"SYNTHETIC-MIGRATION-SYNCED-VALUE-4e61";

fn release_policy() -> Vec<u8> {
    Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "synced".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Release]),
                uids: BTreeSet::from([APP]),
                paths: BTreeSet::from([SYNC_PATH.to_string()]),
                tiers: BTreeSet::from([0]),
            },
            constraints: Constraints {
                delivery_modes: Some(BTreeSet::from([DeliveryMode::SocketRelease])),
                ..Default::default()
            },
        }],
        sources: BTreeMap::new(),
    }
    .encode()
}

/// The synced path is released, its provenance rows are `rows`, and the
/// check prints `same`.
fn assert_synced(
    src: &Runtime,
    dst: &Runtime,
    rows: &[ccsd_protocol::sync_wire::SyncRowWire],
    step: &str,
) {
    let got = dst.release_static_secret(APP, SYNC_PATH).expect(step);
    assert!(got.expose() == SYNCED, "{step}: the bytes differ");
    let now = dst
        .sync_offer(
            me(),
            &ccsd_protocol::sync_wire::SyncOfferRequestWire {
                prefix: SYNC_PREFIX.into(),
                mode: ccsd_protocol::sync_wire::SYNC_OFFER_CHECK,
                key_hash: [0; 32],
            },
        )
        .unwrap()
        .rows;
    assert_eq!(now, rows, "{step}: the provenance changed");
    assert_eq!(
        sync_check(src, dst, me(), SYNC_PREFIX),
        vec![(SYNC_PATH.to_string(), "same".to_string())],
        "{step}"
    );
}

#[test]
fn seal_migration_and_kek_rotation_keep_the_provenance_of_a_synced_store() {
    let src_dir = private_dir("sync-src");
    let mut scfg = Config::new(src_dir.path(), SYNC_SOURCE);
    scfg.admins = BTreeSet::from([me()]);
    let src = Runtime::bootstrap(scfg).unwrap();
    src.init_vault(me()).unwrap();
    src.store_static_secret(me(), APP, SYNC_PATH, Zeroizing::new(SYNCED.to_vec()))
        .unwrap();

    let svc_dir = private_dir("sync-svc");
    let store_root = private_dir("sync-dst");
    let store = store_root.path().join("s");
    std::fs::create_dir(&store).unwrap();
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = svc_dir.path().join("s.sock");
    let _svc = Service::start(&svc_dir.path().join("data"), &socket);

    let dst = Runtime::bootstrap(cfg(&store, None)).unwrap();
    dst.apply_policy(me(), &release_policy()).unwrap();
    dst.init_vault(me()).unwrap();
    assert_eq!(sync_stores(&src, &dst, me(), SYNC_PREFIX, APP), (1, 0));
    let rows = dst
        .sync_offer(
            me(),
            &ccsd_protocol::sync_wire::SyncOfferRequestWire {
                prefix: SYNC_PREFIX.into(),
                mode: ccsd_protocol::sync_wire::SYNC_OFFER_CHECK,
                key_hash: [0; 32],
            },
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source_store_id, SYNC_SOURCE);
    assert_synced(&src, &dst, &rows, "after the import");

    dst.seal_migrate(me(), &SealTarget::RotateKek).unwrap();
    assert_synced(&src, &dst, &rows, "after the KEK rotation");
    drop(dst);
    let dst = open(cfg(&store, None)).unwrap();
    assert_synced(&src, &dst, &rows, "after a restart on the new KEK");
    // The restore drill erases the old KEK before the next seal change.
    dst.erase_retired_seal(me()).unwrap();
    assert_synced(&src, &dst, &rows, "after the old KEK is erased");

    let report = dst
        .seal_migrate(
            me(),
            &SealTarget::Operator {
                socket: socket.clone(),
            },
        )
        .unwrap();
    assert_eq!(report.entries_rewrapped, 1);
    assert_synced(&src, &dst, &rows, "after the seal migration");
    drop(dst);
    let dst = open(cfg(&store, Some(&socket))).unwrap();
    assert_synced(&src, &dst, &rows, "after a restart on the seal service");
    // A second sync finds nothing to do.
    assert_eq!(sync_stores(&src, &dst, me(), SYNC_PREFIX, APP), (0, 0));
    assert_synced(&src, &dst, &rows, "after a second sync");
}
