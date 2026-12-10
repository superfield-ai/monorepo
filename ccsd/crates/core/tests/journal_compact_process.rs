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
    Command::new(env!("CARGO_BIN_EXE_ccsd-ctl"))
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
