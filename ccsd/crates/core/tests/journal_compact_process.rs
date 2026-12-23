//! The operator's way back from a full journal (feature
//! `ccsd-journal-compacts-and-warns-before-its-bound`, ADR 0024 "Journal
//! compaction and sizing"). The staging host of 8 December 2026 filled its
//! 64 MiB journal and answered every request `JournalFault` (code 25). The
//! only way back then was a new store, which lost the vault.
//!
//! Here a store with a policy and a vault holding a synthetic secret is
//! filled to the real 64 MiB bound. It does not start. The real `ccsd-ctl
//! journal compact` runs on it, and the store starts with the same vault file,
//! the same secret and its policy. The other files of the store are
//! byte-identical.
//!
//! - `defeat_run_the_full_store_does_not_start_without_the_command`: the same
//!   store with no command stays down, so the first test's start is the
//!   command's doing.
//! - `defeat_run_a_new_store_has_no_secret`: what the operator had to do
//!   before, a new store, answers no such secret.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use ccsd_core::journal::{self, Event, Journal};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Request, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config, Runtime, SessionIds};

const STORE: [u8; 16] = [9; 16];
const ADMIN: u32 = 2;
const RESPONDER: u32 = 1;
const APP: u32 = 1000;
const BROKER: u32 = 3000;
const ROOT: &[u8] = b"SYNTHETIC-PROVIDER-ROOT-7f3a9c-do-not-leak";

fn cfg(dir: &Path) -> Config {
    let mut c = Config::new(dir, STORE);
    c.admins = BTreeSet::from([ADMIN]);
    c.responders = BTreeSet::from([RESPONDER]);
    c.brokers = BTreeMap::from([(BROKER, "prov-a".to_string())]);
    c
}

fn policy() -> Policy {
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
}

fn request() -> Request {
    Request {
        action: Action::Authorize,
        uid: APP,
        path: "/app/key".into(),
        tier: 1,
        assurance: 1,
        local_lifetime_secs: 60,
        upstream_lifetime_secs: None,
        scopes: BTreeSet::from(["read".to_string()]),
        destination: Some("api.example".into()),
        delivery_mode: DeliveryMode::CcsdProxy,
    }
}

fn ids() -> SessionIds {
    SessionIds {
        service_id: [1; 16],
        incarnation_id: [101; 16],
        nonce: [51; 16],
        digest: [8; 32],
        job_deadline: None,
    }
}

/// A stopped store with a policy and a vault holding `ROOT`.
fn store(dir: &Path) {
    let rt = Runtime::bootstrap(cfg(dir)).unwrap();
    rt.apply_policy(ADMIN, &policy().encode()).unwrap();
    rt.init_vault(ADMIN).unwrap();
    rt.import_secret(
        ADMIN,
        APP,
        "/app/key",
        1,
        "prov-a",
        zeroize::Zeroizing::new(ROOT.to_vec()),
    )
    .unwrap();
}

/// Fills the journal of the stopped store to its bound, as an open connection
/// does: records of a proxied request, which replay as nothing.
fn fill(dir: &Path) -> u64 {
    let path = dir.join("journal.log");
    let mut j = Journal::open(&path, |_, _| Ok(())).unwrap();
    let mut n = 0u64;
    while j
        .write(
            &Event::ProxyIntent {
                time: 1_500,
                session_id: [7; 16],
                broker_uid: BROKER,
                kind: journal::PROXY_REAUTH,
                request_hash: [n as u8; 32],
            },
            None,
        )
        .is_ok()
    {
        n += 1;
    }
    while j.write(&Event::AuditOnly { time: 1_500 }, None).is_ok() {}
    j.durability().wait(j.written()).unwrap();
    std::fs::metadata(&path).unwrap().len()
}

fn other_files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if p.is_file() && !name.starts_with("journal") {
            out.insert(PathBuf::from(&name), std::fs::read(&p).unwrap());
        }
    }
    out
}

fn ctl(dir: &Path) -> std::process::Output {
    Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args(["journal", "compact", "--store"])
        .arg(dir)
        .env_clear()
        .output()
        .unwrap()
}

#[test]
fn a_full_journal_is_recovered_by_ccsd_ctl_with_the_vault_and_the_policy_intact() {
    let d = tempfile::tempdir().unwrap();
    store(d.path());
    let size = fill(d.path());
    assert!(size > 60 * 1024 * 1024, "{size}");
    let files = other_files(d.path());
    assert!(files.contains_key(Path::new("vault.db")) || !files.is_empty());
    assert!(
        Runtime::open(cfg(d.path())).is_err(),
        "a full store started"
    );

    let out = ctl(d.path());
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("journal.log.old"), "{text}");
    assert_eq!(
        other_files(d.path()),
        files,
        "a file besides the journal changed"
    );
    assert!(
        std::fs::metadata(d.path().join("journal.log"))
            .unwrap()
            .len()
            < 1024 * 1024
    );
    assert_eq!(
        std::fs::metadata(d.path().join("journal.log.old"))
            .unwrap()
            .len(),
        size
    );

    let (rt, _) = Runtime::open(cfg(d.path())).expect("the store starts");
    assert_eq!(rt.inspect_secret(ADMIN, "/app/key").unwrap().len(), 1);
    assert!(rt.verify_audit().is_ok());
    // A journal that stopped writing is an unclean stop: a responder
    // reconciles, as after any crash (ADR 0010). Then it grants again.
    rt.confirm_reconcile(RESPONDER).unwrap();
    let id = rt
        .prepare_session(APP, ids(), request())
        .expect("it grants again");
    assert_ne!(id, [0; 16]);
}

#[test]
fn defeat_run_the_full_store_does_not_start_without_the_command() {
    let d = tempfile::tempdir().unwrap();
    store(d.path());
    fill(d.path());
    assert!(Runtime::open(cfg(d.path())).is_err());
    assert!(Runtime::open(cfg(d.path())).is_err());
}

#[test]
fn defeat_run_a_new_store_has_no_secret() {
    let d = tempfile::tempdir().unwrap();
    store(d.path());
    fill(d.path());
    // A new store in a new directory, which is what the operator had to make.
    let fresh = tempfile::tempdir().unwrap();
    let rt = Runtime::bootstrap(cfg(fresh.path())).unwrap();
    assert!(rt.inspect_secret(ADMIN, "/app/key").is_err());
}

#[test]
fn a_running_store_is_refused_and_a_missing_store_is_named() {
    let d = tempfile::tempdir().unwrap();
    store(d.path());
    let held = Journal::open(&d.path().join("journal.log"), |_, _| Ok(())).unwrap();
    let out = ctl(d.path());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("stop ccsd"));
    drop(held);
    let out = ctl(&d.path().join("nowhere"));
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot compact"));
}

// ---- after a secret sync import (ADR 0041) ---------------------------------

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

/// A private directory under `$HOME/tmp`.
fn home_tmp(tag: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}
const SYNC_PREFIX: &str = "/env/staging";
const SYNC_PATHS: [&str; 2] = ["/env/staging/a", "/env/staging/b"];

fn synced_value(path: &str) -> Vec<u8> {
    format!("SYNTHETIC-SYNCED-{path}-5d2a").into_bytes()
}

/// A target policy that lets `APP` release each synced path.
fn release_policy(store: [u8; 16]) -> Policy {
    Policy {
        store_id: store,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "synced".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Release]),
                uids: BTreeSet::from([APP]),
                paths: SYNC_PATHS.iter().map(|p| p.to_string()).collect(),
                tiers: BTreeSet::from([0]),
            },
            constraints: Constraints {
                delivery_modes: Some(BTreeSet::from([DeliveryMode::SocketRelease])),
                ..Default::default()
            },
        }],
        sources: BTreeMap::new(),
    }
}

#[test]
fn a_compaction_after_a_sync_import_keeps_the_synced_values_and_their_provenance() {
    let s = home_tmp("jcs-src");
    let t = home_tmp("jcs-dst");
    let mut scfg = Config::new(s.path(), SYNC_SOURCE);
    scfg.admins = BTreeSet::from([ADMIN]);
    let src = Runtime::bootstrap(scfg).unwrap();
    src.init_vault(ADMIN).unwrap();
    for p in SYNC_PATHS {
        src.store_static_secret(ADMIN, APP, p, zeroize::Zeroizing::new(synced_value(p)))
            .unwrap();
    }
    let dst = Runtime::bootstrap(cfg(t.path())).unwrap();
    dst.apply_policy(ADMIN, &release_policy(STORE).encode())
        .unwrap();
    dst.init_vault(ADMIN).unwrap();
    assert_eq!(sync_stores(&src, &dst, ADMIN, SYNC_PREFIX, APP), (2, 0));
    let same: Vec<(String, String)> = SYNC_PATHS
        .iter()
        .map(|p| (p.to_string(), "same".to_string()))
        .collect();
    assert_eq!(sync_check(&src, &dst, ADMIN, SYNC_PREFIX), same);
    let rows_before = dst
        .sync_offer(
            ADMIN,
            &ccsd_protocol::sync_wire::SyncOfferRequestWire {
                prefix: SYNC_PREFIX.into(),
                mode: ccsd_protocol::sync_wire::SYNC_OFFER_CHECK,
                key_hash: [0; 32],
            },
        )
        .unwrap()
        .rows;
    let vault_before = std::fs::read(t.path().join("vault.db")).unwrap();
    dst.shutdown_clean().map_err(|_| "clean stop").unwrap();

    let out = ctl(t.path());
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}");
    assert!(t.path().join("journal.log.old").exists(), "{text}");
    assert_eq!(
        std::fs::read(t.path().join("vault.db")).unwrap(),
        vault_before,
        "the compaction changed the vault file"
    );

    let (dst, _) = Runtime::open(cfg(t.path())).expect("the store starts");
    let _ = dst.confirm_reconcile(RESPONDER);
    assert!(dst.verify_audit().is_ok());
    for p in SYNC_PATHS {
        let got = dst.release_static_secret(APP, p).expect("released");
        assert!(got.expose() == synced_value(p), "{p}: the bytes differ");
    }
    let rows_after = dst
        .sync_offer(
            ADMIN,
            &ccsd_protocol::sync_wire::SyncOfferRequestWire {
                prefix: SYNC_PREFIX.into(),
                mode: ccsd_protocol::sync_wire::SYNC_OFFER_CHECK,
                key_hash: [0; 32],
            },
        )
        .unwrap()
        .rows;
    assert_eq!(rows_after, rows_before, "the provenance changed");
    assert_eq!(sync_check(&src, &dst, ADMIN, SYNC_PREFIX), same);
    // A second sync finds nothing to do.
    assert_eq!(sync_stores(&src, &dst, ADMIN, SYNC_PREFIX, APP), (0, 0));
}
