//! `ccsd-ctl restore` with writer fencing, the operator seal service and the
//! hardened profile, against real processes (ADR 0039, ADR 0033, ADR 0027,
//! feature `ccsd-m5-ctl-restore-fencing-and-hardened-freshness`). Evidence tier:
//! advisory, "local two-process", ONE UID (a second user needs root).
//!
//! REAL processes: `ccsd-seal-service`, `ccsd-audit-sink`,
//! `ccsd-checkpoint-store` (hardened, publisher pinned), the `ccsd-ctl` binary
//! that restores, and a `ccsd` daemon that opens the restored store.
//!
//! THE RUN. Host A (library, operator seal, hardened checkpoint) stores a secret
//! and is backed up. `ccsd-ctl restore` with `--fencing-config` and
//! `--seal-socket` writes `fence.log`, prints `writer_fence Fenced` and the
//! evidence still owed. A `ccsd` daemon on the restored store refuses
//! `SecretRelease` with `Fence(Fenced)` (code 130). Without a fencing config the
//! command refuses and leaves nothing. Under `--profile hardened` it refuses
//! `--development-reset` and `--development-unfenced`, and a hardened restore
//! checks freshness from the store.
//!
//! PINNED CHECKPOINT STORE (review of 11 December 2026, finding C3). Under
//! `--profile hardened` the checkpoint socket, its UID and the verifier key come
//! from the fencing config, the install config. A `--checkpoint-key` on argv
//! that differs from it is refused, a config that root does not own is refused,
//! and a config that pins another UID for the checkpoint store is refused
//! before the restore sends it anything. A test cannot make a root-owned file,
//! so the passing runs name their own UID with `--test-install-config-owner`
//! (feature `test-install-config-owner`).
//!
//! DEFEAT RUN. `--development-unfenced` is the old behavior (no fence). The
//! same daemon on that store reaches the policy check, not the fence gate: the
//! old writer is not fenced. This is what a build that skipped the refusal would leave.
//!
//! NOT PROVEN: a real two-host network, a hardware seal, a second user, the
//! activation of the restored store (the partition test submits evidence), a
//! real provider.

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::checkpoint::{CheckpointSetup, CheckpointSigner, RemoteCheckpointStore};
use ccsd_core::fencing::FenceSigner;
use ccsd_core::operator_seal::load_instance;
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config, Runtime};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use zeroize::Zeroizing;

const STORE: [u8; 16] = [0x71; 16];
const PUBLISHER_SEED: [u8; 32] = [0x22; 32];
const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-rfence-5c19";
const ROLE: &str = "/db/app/role";
const CODE_FENCED: u16 = 130;

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn private(p: &Path) -> PathBuf {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p.to_path_buf()
}

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn target_dir() -> PathBuf {
    let me = std::env::current_exe().unwrap();
    me.parent().unwrap().parent().unwrap().to_path_buf()
}

fn audit_bin(name: &str) -> PathBuf {
    static BUILD: Once = Once::new();
    let dir = target_dir();
    BUILD.call_once(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut b = Command::new(cargo);
        b.args([
            "build",
            "--offline",
            "-p",
            "ccsd-audit",
            "--bin",
            "ccsd-audit-sink",
            "--bin",
            "ccsd-checkpoint-store",
        ]);
        if dir.file_name().is_some_and(|n| n == "release") {
            b.arg("--release");
        }
        assert!(b.status().unwrap().success(), "cannot build the audit bins");
    });
    let p = dir.join(name);
    assert!(p.is_file(), "no {name} at {}", p.display());
    p
}

fn spawn_ready(mut cmd: Command) -> (Proc, Vec<String>) {
    let mut p = Proc(
        cmd.env_clear()
            .stdin(Stdio::null())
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
            std::mem::forget(r);
            return (p, lines);
        }
    }
}

fn wait_for(p: &Path) {
    let end = Instant::now() + LISTEN_WAIT;
    while !p.exists() {
        assert!(Instant::now() < end, "no {}", p.display());
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn policy() -> Policy {
    Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![Rule {
            id: "app-role".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Release]),
                uids: BTreeSet::from([me()]),
                paths: BTreeSet::from([ROLE.to_string()]),
                tiers: BTreeSet::from([0]),
            },
            constraints: Constraints {
                delivery_modes: Some(BTreeSet::from([DeliveryMode::SocketRelease])),
                ..Default::default()
            },
        }],
        sources: Default::default(),
    }
}

struct World {
    root: tempfile::TempDir,
    _sink: Proc,
    _ckpt: Proc,
    _seal: Proc,
    seal_sock: PathBuf,
    ckpt_sock: PathBuf,
    ckpt_key: String,
    backup: PathBuf,
    old: [u8; 16],
    fence_cfg: PathBuf,
    new: [u8; 16],
}

impl World {
    fn p(&self, n: &str) -> PathBuf {
        self.root.path().join(n)
    }

    /// `ccsd-ctl restore` into a new directory `name`: (ok, output).
    fn restore(&self, name: &str, extra: &[&str]) -> (bool, String, PathBuf) {
        self.restore_with_key(name, &self.ckpt_key, extra)
    }

    /// The same with `key` as the `--checkpoint-key` on argv.
    fn restore_with_key(&self, name: &str, key: &str, extra: &[&str]) -> (bool, String, PathBuf) {
        let t = private(&self.p(name));
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
            .arg("restore")
            .args(["--backup", self.backup.to_str().unwrap()])
            .args(["--store", t.to_str().unwrap()])
            .args(["--store-id", &hex(&STORE)])
            .args(["--checkpoint-socket", self.ckpt_sock.to_str().unwrap()])
            .args(["--checkpoint-key", key])
            .args([
                "--checkpoint-publisher-seed-file",
                self.p("pub.seed").to_str().unwrap(),
            ])
            .args(["--seal-socket", self.seal_sock.to_str().unwrap()])
            .args(["--prior-seal-instance", &hex(&self.old)])
            .args(extra)
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        (out.status.success(), text, t)
    }

    fn fenced_args(&self) -> Vec<String> {
        vec![
            "--fencing-config".into(),
            self.fence_cfg.display().to_string(),
        ]
    }

    /// A `ccsd` on a restored store, optionally with the fencing config.
    fn daemon(&self, store: &Path, tag: &str, fence: bool) -> (Proc, PathBuf) {
        let socket = self.p(&format!("{tag}.sock"));
        let uid = me().to_string();
        let mut c = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        c.arg("--socket")
            .arg(&socket)
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .arg("--store")
            .arg(store)
            .arg("--store-id")
            .arg(hex(&STORE))
            .arg("--seal-service")
            .arg(&self.seal_sock);
        if fence {
            c.arg("--fencing-config").arg(&self.fence_cfg);
        }
        let mut child = c
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if line.contains("listening on") {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        if rx.recv_timeout(LISTEN_WAIT).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ccsd did not start");
        }
        (Proc(child), socket)
    }
}

fn call(socket: &Path, message: Message) -> Message {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    write_frame(
        &mut s,
        &Frame {
            request_id: [3; 16],
            message,
        },
    )
    .unwrap();
    read_frame(&mut s).unwrap().message
}

fn key_json(k: &ccsd_core::receipt::PinnedKey) -> String {
    format!(
        r#"{{"key_id":"{}","public_key":"{}"}}"#,
        hex(&k.key_id),
        hex(&k.public_key)
    )
}

fn world() -> World {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = tempfile::Builder::new()
        .prefix("crf-")
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let r = root.path().to_path_buf();
    eprintln!("ONE UID {} (a second user needs root)", me());
    // The seal service, the sink and the checkpoint store.
    let seal_sock = r.join("seal.sock");
    let mut c = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-seal-service")
            .unwrap()
            .leak(),
    );
    c.arg("--dir")
        .arg(private(&r.join("seal")))
        .arg("--socket")
        .arg(&seal_sock);
    let mut seal_child = c
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The service prints its public key, which the fencing config pins.
    let seal_key = {
        use std::io::BufRead;
        let mut r = std::io::BufReader::new(seal_child.stderr.take().unwrap());
        let mut key = String::new();
        let mut line = String::new();
        while r.read_line(&mut line).unwrap() > 0 {
            if let Some(k) = line.trim().strip_prefix("ccsd-seal-service: public key ") {
                key = k.to_string();
            }
            if line.contains("listening on") {
                break;
            }
            line.clear();
        }
        assert_eq!(key.len(), 64);
        std::thread::spawn(move || while r.read_line(&mut line).unwrap_or(0) > 0 {});
        key
    };
    let seal = Proc(seal_child);
    wait_for(&seal_sock);
    let sink_sock = r.join("s.sock");
    let mut c = Command::new(audit_bin("ccsd-audit-sink"));
    c.arg("--dir")
        .arg(private(&r.join("sink")))
        .arg("--socket")
        .arg(&sink_sock);
    let (sink, _) = spawn_ready(c);
    let head = private(&r.join("head"));
    let seed = head.join("seed");
    std::fs::write(&seed, hex(&[9; 32])).unwrap();
    std::fs::set_permissions(&seed, std::fs::Permissions::from_mode(0o600)).unwrap();
    let pub_seed = r.join("pub.seed");
    std::fs::write(&pub_seed, hex(&PUBLISHER_SEED)).unwrap();
    std::fs::set_permissions(&pub_seed, std::fs::Permissions::from_mode(0o600)).unwrap();
    let publisher_pk = hex(&CheckpointSigner::from_seed(&PUBLISHER_SEED)
        .unwrap()
        .public_key());
    let ckpt_sock = r.join("k.sock");
    let mut c = Command::new(audit_bin("ccsd-checkpoint-store"));
    c.arg("--sink")
        .arg(&sink_sock)
        .arg("--head-dir")
        .arg(head.join("live"))
        .arg("--seed-file")
        .arg(&seed)
        .arg("--socket")
        .arg(&ckpt_sock)
        .args(["--hardened", "--core-uid", &me().to_string()])
        .args(["--publisher-key", &publisher_pk])
        .args(["--store-id", &hex(&STORE)]);
    let (ckpt, lines) = spawn_ready(c);
    let ckpt_key = lines[0].strip_prefix("key ").unwrap().to_string();
    let mut verifier = [0u8; 32];
    for (i, o) in verifier.iter_mut().enumerate() {
        *o = u8::from_str_radix(&ckpt_key[2 * i..2 * i + 2], 16).unwrap();
    }

    // Host A: operator seal, hardened checkpoint, a secret, a backup.
    let a_dir = private(&r.join("hostA"));
    let mut acfg = Config::new(&a_dir, STORE);
    acfg.admins = BTreeSet::from([me()]);
    acfg.seal_service = Some(seal_sock.clone());
    acfg.checkpoint = Some(CheckpointSetup {
        store: Arc::new(
            RemoteCheckpointStore::new(&ckpt_sock).with_publisher(Arc::new(
                CheckpointSigner::from_seed(&PUBLISHER_SEED).unwrap(),
            )),
        ),
        verifier_key: verifier,
        hardened: true,
    });
    let rt = Runtime::bootstrap(acfg).unwrap();
    rt.apply_policy(me(), &policy().encode()).unwrap();
    rt.init_vault(me()).unwrap();
    rt.store_static_secret(me(), me(), ROLE, Zeroizing::new(PW.to_vec()))
        .unwrap();
    let backup = a_dir.join("backup.vault");
    rt.backup_vault(me(), &backup).unwrap();
    rt.shutdown_clean().unwrap();
    let old = load_instance(&a_dir, false).unwrap();
    let new = load_instance(&private(&r.join("newinst")), true).unwrap();

    let infra = FenceSigner::from_seed(&[31; 32], [31; 16]).unwrap();
    let ops: Vec<_> = (0..3u8)
        .map(|i| FenceSigner::from_seed(&[40 + i; 32], [40 + i; 16]).unwrap())
        .collect();
    let fence_cfg = r.join("fence.json");
    std::fs::write(
        &fence_cfg,
        format!(
            r#"{{"mode":"infrastructure","infrastructure_keys":[{}],"quorum":{{"threshold":2,"keys":[{}]}},
"max_credential_lifetime_secs":900,"seal_socket":"{}","seal_service_uid":{},"seal_service_key":"{}","provider_dir":"{}","gateway_dir":"{}",
"old_instance":"{}","new_instance":"{}",
"checkpoint_socket":"{}","checkpoint_service_uid":{},"checkpoint_key":"{}"}}"#,
            key_json(&infra.pinned()),
            ops.iter()
                .map(|s| key_json(&s.pinned()))
                .collect::<Vec<_>>()
                .join(","),
            seal_sock.display(),
            me(),
            seal_key,
            private(&r.join("providers")).display(),
            private(&r.join("gateway")).display(),
            hex(&old),
            hex(&new),
            ckpt_sock.display(),
            me(),
            ckpt_key
        ),
    )
    .unwrap();
    // The install config: not group or other writable, whatever the umask.
    std::fs::set_permissions(&fence_cfg, std::fs::Permissions::from_mode(0o644)).unwrap();
    World {
        root,
        _sink: sink,
        _ckpt: ckpt,
        _seal: seal,
        seal_sock,
        ckpt_sock,
        ckpt_key,
        backup,
        old,
        fence_cfg,
        new,
    }
}

fn fa(w: &World) -> Vec<String> {
    w.fenced_args()
}

/// Each successful restore publishes a checkpoint, so the same backup is stale
/// for the next one: every run that restores has its own world.
#[test]
fn refusals_leave_nothing_behind() {
    let w = world();
    let fa = fa(&w);
    let fa: Vec<&str> = fa.iter().map(String::as_str).collect();
    // Without a fencing config the command refuses and leaves nothing.
    let (ok, text, t) = w.restore("nofence", &[]);
    assert!(
        !ok && text.contains("old writer would not be fenced"),
        "{text}"
    );
    assert!(!t.join("fence.log").exists() && !t.join("journal.log").exists());
    // The hardened profile without a fencing config refuses too.
    let (ok, text, _) = w.restore("hnofence", &["--profile", "hardened"]);
    assert!(
        !ok && text.contains("old writer would not be fenced"),
        "{text}"
    );
    // Fencing and --development-unfenced contradict each other.
    let mut both = fa.clone();
    both.push("--development-unfenced");
    let (ok, text, _) = w.restore("both", &both);
    assert!(!ok && text.contains("contradicts"), "{text}");
    // Hardened profile: no development exception of either kind.
    for (n, flag) in [
        ("hreset", "--development-reset"),
        ("hunf", "--development-unfenced"),
    ] {
        let mut a = fa.clone();
        a.extend(["--profile", "hardened", flag]);
        let (ok, text, t) = w.restore(n, &a);
        assert!(
            !ok && text.contains("--profile hardened refuses"),
            "{n}: {text}"
        );
        assert!(!t.join("fence.log").exists(), "{n} left a fence log");
    }
}

#[test]
fn restore_with_fencing_leaves_the_store_fenced() {
    let w = world();
    assert_ne!(w.old, w.new);
    let mut a = fa(&w);
    a.push("--checkpoint-hardened".into());
    let a: Vec<&str> = a.iter().map(String::as_str).collect();
    let (ok, text, t) = w.restore("fenced", &a);
    assert!(ok, "fenced restore: {text}");
    assert!(text.contains("restored incarnation 1 -> 2"), "{text}");
    assert!(text.contains("freshness proven"), "{text}");
    assert!(text.contains("writer_fence Fenced"), "{text}");
    assert!(text.contains("evidence_owed"), "{text}");
    assert!(!text.contains("evidence_owed none"), "{text}");
    assert!(t.join("fence.log").exists(), "fence.log written");
    let (_d, sock) = w.daemon(&t, "fenced", true);
    assert_eq!(call(&sock, Message::ConfirmReconcile), Message::ControlOk);
    let m = call(&sock, Message::SecretRelease { path: ROLE.into() });
    assert!(
        matches!(m, Message::RuntimeRefused { code, .. } if code == CODE_FENCED),
        "the restored store serves nothing before evidence: {m:?}"
    );
}

#[test]
fn the_hardened_profile_restores_fenced_with_freshness_from_the_store() {
    let w = world();
    let mut a = fa(&w);
    a.extend(["--profile".into(), "hardened".into()]);
    a.extend(["--test-install-config-owner".into(), me().to_string()]);
    let a: Vec<&str> = a.iter().map(String::as_str).collect();
    let (ok, text, t) = w.restore("hardened", &a);
    assert!(ok, "hardened restore: {text}");
    assert!(text.contains("freshness proven"), "{text}");
    assert!(text.contains("writer_fence Fenced"), "{text}");
    assert!(t.join("fence.log").exists());
}

/// DEFEAT RUN: the unfenced restore is what a build that skipped the refusal
/// leaves. The old writer's copy serves at once.
#[test]
fn defeat_the_unfenced_restore_serves_without_evidence() {
    let w = world();
    let (ok, text, t) = w.restore(
        "unfenced",
        &["--development-unfenced", "--development-reset"],
    );
    assert!(ok, "unfenced restore: {text}");
    assert!(text.contains("NOT FENCED"), "{text}");
    assert!(!t.join("fence.log").exists());
    let (_d, sock) = w.daemon(&t, "unfenced", false);
    assert_eq!(call(&sock, Message::ConfirmReconcile), Message::ControlOk);
    let m = call(&sock, Message::SecretRelease { path: ROLE.into() });
    // The fence gate passes: the call reaches the policy check and is refused
    // only because a restore carries no policy. The fenced store refuses at
    // the gate with code 130 before any policy is read.
    assert!(
        matches!(&m, Message::RuntimeRefused { code, .. } if *code != CODE_FENCED),
        "without a fence nothing holds the restored store: {m:?}"
    );
}

/// Finding C3: under hardened nothing the caller says picks the checkpoint
/// store. An operator's own verifier key on argv, a config root does not own,
/// and a config that pins another UID for the store are each refused, and
/// none leaves a restored store behind.
#[test]
fn a_hardened_restore_trusts_only_the_install_configs_checkpoint_store() {
    let w = world();
    let me_s = me().to_string();
    let hardened = |cfg: &Path, owner: bool| {
        let mut a = vec![
            "--fencing-config".to_string(),
            cfg.display().to_string(),
            "--profile".into(),
            "hardened".into(),
        ];
        if owner {
            a.extend(["--test-install-config-owner".into(), me_s.clone()]);
        }
        a
    };
    let run = |name: &str, key: &str, a: &[String]| {
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        w.restore_with_key(name, key, &a)
    };
    // An operator's own checkpoint store has its own verifier key.
    let own_key = hex(&CheckpointSigner::from_seed(&[0x5a; 32])
        .unwrap()
        .public_key());
    let (ok, text, t) = run("hkey", &own_key, &hardened(&w.fence_cfg, true));
    assert!(
        !ok && text.contains("--checkpoint-key differs from the install config"),
        "{text}"
    );
    assert!(!t.join("vault.db").exists() && !t.join("fence.log").exists());
    // Production asks for root's file. This one is the test user's.
    let (ok, text, t) = run("hroot", &w.ckpt_key, &hardened(&w.fence_cfg, false));
    assert!(
        !ok && text.contains("must be a file owned by UID 0"),
        "{text}"
    );
    assert!(!t.join("vault.db").exists());
    // The config pins another UID for the checkpoint store: the restore sends
    // nothing to the socket and no freshness is proven.
    let foreign = w.p("foreign.json");
    let body = std::fs::read_to_string(&w.fence_cfg).unwrap().replace(
        &format!(r#""checkpoint_service_uid":{}"#, me()),
        &format!(r#""checkpoint_service_uid":{}"#, me() + 1),
    );
    std::fs::write(&foreign, body).unwrap();
    std::fs::set_permissions(&foreign, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (ok, text, t) = run("huid", &w.ckpt_key, &hardened(&foreign, true));
    assert!(!ok && text.contains("CheckpointUnavailable"), "{text}");
    assert!(!t.join("vault.db").exists());
    // The install config's own store restores.
    let (ok, text, _) = run("hok", &w.ckpt_key, &hardened(&w.fence_cfg, true));
    assert!(ok && text.contains("freshness proven"), "{text}");
}
