//! Local two-process deployment of the external checkpoint store (ADR 0031,
//! feature `ccsd-m5-external-checkpoint-store`).
//!
//! Three real processes: the write-once sink (`ccsd-audit-sink`, its own 0700
//! directory), the checkpoint store (`ccsd-checkpoint-store`, its own 0700
//! head directory and its own signing seed), and this test, which runs core's
//! `Runtime` as the store being checkpointed. One UID runs all of them: a
//! second user needs sudo, which is root, and was not used. Tier: local
//! two-process, one UID, advisory.
//!
//! Not proven: a real two-host network, a real object-lock store, a hardware
//! seal, separate machines, a second user, a writer that can also change the
//! head directory.

mod common;
use common::scratch;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use ccsd_audit::sink::hex;
use ccsd_core::checkpoint::{CheckpointSetup, RemoteCheckpointStore};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{
    Config, FencingEvidence, Freshness, PriorLatch, Refusal, RestoreRequest, Runtime,
};
use ccsd_core::vault::VaultFault;
use zeroize::Zeroizing;

const STORE: [u8; 16] = [0x63; 16];
const SEED: [u8; 32] = [8; 32];

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn private(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
}

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(bin: &str, args: &[&str]) -> (Proc, Vec<String>) {
    let mut p = Proc(
        Command::new(bin)
            .args(args)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut r = BufReader::new(p.0.stdout.take().unwrap());
    let mut lines = vec![];
    loop {
        let mut l = String::new();
        assert!(r.read_line(&mut l).unwrap() > 0, "process exited early");
        let l = l.trim().to_string();
        let done = l == "ready";
        lines.push(l);
        if done {
            return (p, lines);
        }
    }
}

struct World {
    root: PathBuf,
    _sink: Proc,
    _ckpt: Proc,
    ckpt_sock: PathBuf,
    verifier_key: [u8; 32],
}

fn world(name: &str) -> World {
    let root = scratch(name);
    let (sink_dir, head_dir) = (root.join("sink"), root.join("head"));
    private(&sink_dir);
    private(&head_dir);
    let sink_sock = root.join("sink.sock");
    let ckpt_sock = root.join("ckpt.sock");
    let seed = head_dir.join("seed");
    std::fs::write(&seed, hex(&SEED)).unwrap();
    std::fs::set_permissions(&seed, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (sink, _) = spawn(
        &*std::env::var("CARGO_BIN_EXE_ccsd-audit-sink")
            .unwrap()
            .leak(),
        &[
            "--dir",
            sink_dir.to_str().unwrap(),
            "--socket",
            sink_sock.to_str().unwrap(),
        ],
    );
    let (ckpt, lines) = spawn(
        &*std::env::var("CARGO_BIN_EXE_ccsd-checkpoint-store")
            .unwrap()
            .leak(),
        &[
            "--sink",
            sink_sock.to_str().unwrap(),
            "--head-dir",
            head_dir.join("live").to_str().unwrap(),
            "--seed-file",
            seed.to_str().unwrap(),
            "--socket",
            ckpt_sock.to_str().unwrap(),
        ],
    );
    let key = lines[0].strip_prefix("key ").unwrap();
    let verifier_key = ccsd_audit::sink::unhex(key).unwrap().try_into().unwrap();
    World {
        root,
        _sink: sink,
        _ckpt: ckpt,
        ckpt_sock,
        verifier_key,
    }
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
                actions: BTreeSet::from([Action::Release]),
                uids: BTreeSet::from([me()]),
                paths: BTreeSet::from(["/app/**".to_string()]),
                tiers: BTreeSet::from([1]),
            },
            constraints: Constraints {
                delivery_modes: Some(BTreeSet::from([DeliveryMode::SocketRelease])),
                ..Default::default()
            },
        }],
        sources: Default::default(),
    }
}

fn cfg(dir: &Path, w: &World, hardened: bool) -> Config {
    let mut c = Config::new(dir, STORE);
    c.admins = BTreeSet::from([me()]);
    c.responders = BTreeSet::from([me()]);
    c.checkpoint = Some(CheckpointSetup {
        store: Arc::new(RemoteCheckpointStore::new(&w.ckpt_sock)),
        verifier_key: w.verifier_key,
        hardened,
    });
    c
}

fn secret(rt: &Runtime, path: &str) {
    rt.import_secret(
        me(),
        me(),
        path,
        1,
        "prov-a",
        Zeroizing::new(b"SYNTHETIC-ROOT".to_vec()),
    )
    .unwrap();
}

fn request(f: Freshness) -> RestoreRequest {
    RestoreRequest {
        uid: me(),
        evidence: FencingEvidence::DevelopmentUnfenced,
        freshness: f,
        prior_latch: PriorLatch::Unavailable,
        prior_seal_instance: None,
    }
}

fn target(w: &World, from: &Path, name: &str, hardened: bool) -> Config {
    let t = w.root.join(name);
    private(&t);
    private(&t.join("kek"));
    std::fs::copy(from.join("kek/software.kek"), t.join("kek/software.kek")).unwrap();
    cfg(&t, w, hardened)
}

fn objects(w: &World) -> Vec<PathBuf> {
    let mut out = vec![];
    for d in std::fs::read_dir(w.root.join("sink")).unwrap() {
        for f in std::fs::read_dir(d.unwrap().path()).unwrap() {
            out.push(f.unwrap().path());
        }
    }
    out.sort();
    out
}

#[test]
fn commits_publish_restore_reads_freshness_and_a_stale_sink_is_refused() {
    let w = world("ckpt-proc");
    let primary = w.root.join("primary");
    private(&primary);
    let rt = Runtime::bootstrap(cfg(&primary, &w, true)).unwrap();
    rt.apply_policy(me(), &policy().encode()).unwrap();
    rt.init_vault(me()).unwrap();
    secret(&rt, "/app/a");
    // Criterion 1: each vault commit retained one signed checkpoint.
    assert_eq!(objects(&w).len(), 2);
    let backup = w.root.join("backup.vault");
    let info = rt.backup_vault(me(), &backup).unwrap();

    // The backup is the newest commit: a hardened restore from the store passes.
    let (rt1, report) = Runtime::restore(
        target(&w, &primary, "t1", true),
        &backup,
        request(Freshness::External),
    )
    .unwrap();
    assert!(report.freshness_proven);
    assert_eq!(report.from_counter, info.counter);
    // The restore's commit published too.
    assert_eq!(objects(&w).len(), 3);

    // The primary is now the older incarnation. Its commit stands but the
    // service refuses to publish it, so it cannot become newest (review of
    // 11 December 2026, finding C2, ADR 0031).
    secret(&rt, "/app/b");
    assert_eq!(objects(&w).len(), 3);

    // Criterion 2: the restored incarnation commits again, so the backup is
    // now older than the newest checkpoint and is refused as rolled back.
    rt1.confirm_reconcile(me()).unwrap();
    let before = objects(&w).len();
    secret(&rt1, "/app/c");
    assert_eq!(objects(&w).len(), before + 1);
    drop(rt1);
    let t2 = w.root.join("t2");
    let err = Runtime::restore(
        target(&w, &primary, "t2", true),
        &backup,
        request(Freshness::External),
    )
    .err()
    .unwrap();
    assert_eq!(err, Refusal::Vault(VaultFault::StaleBackup));
    assert!(!t2.join("journal.log").exists());

    // Defeat run: the newest checkpoint file is removed from the sink, as if
    // an older snapshot were put back. The backup now equals the sink's newest
    // checkpoint, so it would pass if the sink were trusted alone. The live
    // head does not match, so the restore is refused and proves nothing.
    let newest = objects(&w).pop().unwrap();
    let dir = newest.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::remove_file(&newest).unwrap();
    std::fs::remove_file(objects(&w).pop().unwrap()).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    assert_eq!(objects(&w).len(), 2);
    let err = Runtime::restore(
        target(&w, &primary, "t3", true),
        &backup,
        request(Freshness::External),
    )
    .err()
    .unwrap();
    assert_eq!(err, Refusal::Vault(VaultFault::CheckpointUnavailable));
}

#[test]
fn a_dead_store_refuses_a_hardened_restore_and_development_reset_reports_unproven() {
    let w = world("ckpt-dead");
    let primary = w.root.join("primary");
    private(&primary);
    let rt = Runtime::bootstrap(cfg(&primary, &w, true)).unwrap();
    rt.apply_policy(me(), &policy().encode()).unwrap();
    rt.init_vault(me()).unwrap();
    let backup = w.root.join("backup.vault");
    rt.backup_vault(me(), &backup).unwrap();
    // Point the restore at a socket nobody listens on.
    let dead = World {
        root: w.root.clone(),
        _sink: Proc(Command::new("true").spawn().unwrap()),
        _ckpt: Proc(Command::new("true").spawn().unwrap()),
        ckpt_sock: w.root.join("nobody.sock"),
        verifier_key: w.verifier_key,
    };
    let err = Runtime::restore(
        target(&dead, &primary, "t1", true),
        &backup,
        request(Freshness::External),
    )
    .err()
    .unwrap();
    assert_eq!(err, Refusal::Vault(VaultFault::CheckpointUnavailable));
    // A hardened store takes no development reset.
    let err = Runtime::restore(
        target(&dead, &primary, "t2", true),
        &backup,
        request(Freshness::DevelopmentReset),
    )
    .err()
    .unwrap();
    assert_eq!(err, Refusal::Vault(VaultFault::FreshnessRequired));
    // Development: the explicit reset restores and reports freshness unproven.
    let (_rt, report) = Runtime::restore(
        target(&dead, &primary, "t3", false),
        &backup,
        request(Freshness::DevelopmentReset),
    )
    .unwrap();
    assert!(!report.freshness_proven);
}
