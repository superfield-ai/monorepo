//! Suite D case D-06: each key kind rotates separately, on two live shards,
//! with real binaries (ADR 0011, ADR 0021, ADR 0022, ADR 0024, ADR 0026, ADR
//! 0029, ADR 0032; feature `ccsd-m5-key-rotation-failure-tests`). Evidence
//! tier: advisory, "local two-process".
//!
//! This is the rotation of CCSD's own keys. It is not the provider credential
//! rotation (`rotation_*.rs`, merged in M4), which changes a secret at an
//! upstream provider.
//!
//! REAL: per shard one `ccsd` daemon in its own 0700 directory, store and
//! socket. The seal tests add the real `ccsd-seal-service`. `ccsd-ctl` runs
//! the KEK rotation and the roster ceremony, `ccsd-approver` signs. The test
//! process plays the audit sink and verifier: it holds the issuer keys and
//! signs the receipts (the real shipper, sink and verifier processes are in
//! `crates/audit/tests/ship_process.rs`).
//!
//! ONE UID: this host offers no second user without root (no `newuidmap`,
//! user namespaces refused, probed on 15 November 2026). Every process runs as
//! the test's UID. The shards are separated by process, directory and seal
//! identity only, never by user.
//!
//! How each key kind rotates (what exists, not what is imagined):
//! * Receipt issuer key: the pin set is the `--receipt-issuer-key` flags, so it
//!   changes by a stop and a start of core.
//! * Audit signing key: core makes a new one at every start (a new stream
//!   epoch, ADR 0032) and, since ADR 0036, on `ccsd-ctl audit rotate-key`
//!   while it runs. A receipt pin rotation therefore also starts a new audit
//!   epoch: that is stated, and the cases that must show "only one authority
//!   changed" keep the pins fixed.
//! * Workload key: `KeyCreate`, then `KeyDelete` of the old one. Keys live in
//!   memory only (`keys.rs`) and must not survive a restart, a clean one or a
//!   crash (ADR 0036).
//! * Host identity: the seal service instance. A restore into the next
//!   incarnation takes a new identity, and the revoke of the old one is the
//!   operator's step (the fencing sequence of ADR 0027 is proven in
//!   `shard_recovery_process.rs` and is not repeated).
//! * KEK: `ccsd-ctl seal rotate-kek` on a software-sealed store.
//! * Approver roster: a `RosterChange` bundle with the next roster epoch.
//!
//! Cases:
//! - `receipt_issuer_key_rotates_alone_and_the_retired_key_is_refused`
//! - `defeat_run_a_retired_receipt_key_still_honored_wrongly_passes`
//! - `audit_signing_key_rotates_with_each_epoch_and_a_stale_epoch_is_refused`
//! - `workload_key_rotates_and_the_deleted_key_is_refused`
//! - `the_audit_key_rotates_while_core_runs_and_a_kill_leaves_a_verifiable_journal`
//! - `host_identity_rotates_and_the_old_identity_is_refused`
//! - `kek_rotates_alone_and_a_stale_vault_is_refused`
//! - `a_kill_during_kek_rotation_leaves_one_valid_vault`
//! - `approver_roster_rotates_and_a_stale_roster_epoch_is_refused`
//!
//! "Rotate with the sink down" is the receipt and audit cases: no receipt is
//! returned between a restart and the new key's first receipt, so core fails
//! closed (a restart treats the backlog as past the 60 s deadline, code 22)
//! and the rotation still completes, because rotation is not gated (ADR
//! 0032).
//!
//! NOT PROVEN: a real two-host network, a real hardware seal, separate
//! machines, a second UID, a rotation of the seal service's own KEK (built in
//! ADR 0037, proven in `seal_service_kek_rotation_process.rs`), the step-exact crash
//! matrix of a seal migration (failpoints, `seal_migration_tests.rs`), and the
//! window between the registration of a new host identity and the revoke of
//! the old one outside the fencing path.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use support::LISTEN_WAIT;

use ccsd_core::audit::{verifying_key, SignedAudit};
use ccsd_core::operator_seal::{load_instance, OperatorSeal};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::receipt::{Receipt, ReceiptIssuer};
use ccsd_core::runtime::{Config, FencingEvidence, Freshness, PriorLatch, RestoreRequest, Runtime};
use ccsd_protocol::audit_wire::{AuditBatchWire, AuditEpochWire};
use ccsd_protocol::{read_frame, write_frame, ErrorCode, Frame, Message, SecretBytes};

const PW_A: &[u8] = b"SYNTHETIC-KEYROT-SHARD-A-SECRET-3f9a1c";
const PW_B: &[u8] = b"SYNTHETIC-KEYROT-SHARD-B-SECRET-b27e40";
const ROLE: &str = "/db/app/role";
const APP_PATH: &str = "/app/key";
const KEY_A1: [u8; 16] = [0xa1; 16];
const KEY_A2: [u8; 16] = [0xa2; 16];
const KEY_B: [u8; 16] = [0xb1; 16];
/// Issuer seeds. Seed 5 signs under `KEY_A1`, 7 under `KEY_A2`, 6 under `KEY_B`.
const SEED_A1: u8 = 5;
const SEED_A2: u8 = 7;
const SEED_B: u8 = 6;

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("kr-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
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

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.len() <= hay.len() && hay.windows(needle.len()).any(|w| w == needle)
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

fn run(bin: &str, args: &[&str]) -> Output {
    Command::new(bin)
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .expect("run")
}

fn ctl(args: &[&str]) -> Output {
    run(
        &*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak(),
        args,
    )
}

fn approver(args: &[&str]) -> Output {
    run(
        &*std::env::var("CARGO_BIN_EXE_ccsd-approver").unwrap().leak(),
        args,
    )
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn ok(o: Output) -> String {
    assert!(o.status.success(), "failed: {}{}", out(&o), err(&o));
    out(&o)
}

fn field(text: &str, name: &str) -> String {
    text.lines()
        .find_map(|l| l.strip_prefix(&format!("{name} ")))
        .unwrap_or_else(|| panic!("no {name} line in {text}"))
        .to_string()
}

// ---- processes ------------------------------------------------------------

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
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn policy(store: [u8; 16]) -> Vec<u8> {
    Policy {
        store_id: store,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![
            Rule {
                id: "release".into(),
                kind: RuleKind::Allow,
                selectors: Selectors {
                    actions: BTreeSet::from([Action::Release]),
                    uids: BTreeSet::from([me()]),
                    paths: BTreeSet::from(["/db/**".to_string()]),
                    tiers: BTreeSet::from([0]),
                },
                constraints: Constraints {
                    delivery_modes: Some(BTreeSet::from([DeliveryMode::SocketRelease])),
                    ..Default::default()
                },
            },
            Rule {
                id: "auth".into(),
                kind: RuleKind::Allow,
                selectors: Selectors {
                    actions: BTreeSet::from([Action::Authorize]),
                    uids: BTreeSet::from([me()]),
                    paths: BTreeSet::from(["/app/**".to_string()]),
                    tiers: BTreeSet::from([1]),
                },
                constraints: Constraints {
                    max_local_lifetime_secs: Some(60),
                    delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                    ..Default::default()
                },
            },
        ],
        sources: Default::default(),
    }
    .encode()
}

fn is_value(m: &Message, v: &[u8]) -> bool {
    matches!(m, Message::SecretReleased { secret, .. } if secret.expose() == v)
}

fn refusal_code(m: &Message) -> Option<u16> {
    match m {
        Message::RuntimeRefused { code, .. } => Some(*code),
        _ => None,
    }
}

/// One shard: a daemon in its own directory with a provisioned vault.
struct Node {
    dir: tempfile::TempDir,
    store: PathBuf,
    sock: PathBuf,
    seal: Option<PathBuf>,
    /// The issuer keys core pins, when this shard has an audit shipper.
    audit: bool,
    child: Option<Child>,
    log: Arc<Mutex<String>>,
    id: [u8; 16],
}

impl Node {
    /// Creates the store, applies the policy, makes the vault and stores one
    /// secret. `pins` is `Some` for a shard with an audit shipper.
    fn new(tag: &str, seal: Option<&Path>, pins: Option<&[(u8, [u8; 16])]>, secret: &[u8]) -> Node {
        let dir = private_dir(tag);
        let mut n = Node {
            store: dir.path().join("store"),
            sock: dir.path().join("core.sock"),
            dir,
            seal: seal.map(Path::to_path_buf),
            audit: pins.is_some(),
            child: None,
            log: Arc::default(),
            id: [0; 16],
        };
        if n.audit {
            n.write_shipper();
        }
        n.spawn(true, pins.unwrap_or(&[]), &[]).unwrap();
        let log = n.log.lock().unwrap().clone();
        let line = log
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {log}"));
        let h = line.rsplit(' ').next().unwrap();
        for (i, b) in n.id.iter_mut().enumerate() {
            *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap();
        }
        let m = n.call(Message::PolicyApply {
            policy: policy(n.id),
        });
        assert!(matches!(m, Message::PolicyApplied { .. }), "{m:?}");
        assert_eq!(n.call(Message::VaultInit), Message::ControlOk);
        n.store_secret(ROLE, secret);
        n.store_secret(APP_PATH, b"SYNTHETIC-APP-KEY-NOT-USED");
        n
    }

    fn write_shipper(&self) {
        let d = self.dir.path();
        let prog = d.join("shipper.sh");
        std::fs::write(&prog, "#!/bin/sh\nexec sleep 3600\n").unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            d.join("shipper.json"),
            serde_json::json!({
                "uid": me(),
                "verifier_uid": me(),
                "sink_socket": d.join("sink.sock"),
                "poll_ms": 100,
            })
            .to_string(),
        )
        .unwrap();
    }

    /// Starts a daemon. `create` makes the store. An `Err` is an early exit.
    fn spawn(
        &mut self,
        create: bool,
        pins: &[(u8, [u8; 16])],
        extra: &[String],
    ) -> Result<(), String> {
        let _ = std::fs::remove_file(&self.sock);
        let uid = me().to_string();
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(&self.sock)
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .arg("--store")
            .arg(&self.store);
        match &self.seal {
            Some(s) => cmd.arg("--seal-service").arg(s),
            None => cmd.arg("--test-software-seal"),
        };
        if create {
            cmd.arg("--create-store");
        } else {
            cmd.arg("--store-id").arg(hex(&self.id));
        }
        if self.audit {
            let d = self.dir.path();
            cmd.arg("--audit-shipper")
                .arg(d.join("shipper.json"))
                .arg("--audit-shipper-bin")
                .arg(d.join("shipper.sh"));
            for (seed, key) in pins {
                let issuer = ReceiptIssuer::from_seed(&[*seed; 32], *key).unwrap();
                cmd.arg("--receipt-issuer-key").arg(format!(
                    "{}:{}",
                    hex(key),
                    hex(&issuer.public_key())
                ));
            }
        }
        cmd.args(extra);
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        self.log = Arc::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&self.log);
        std::thread::spawn(move || {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                sink.lock().unwrap().push_str(&line);
                if line.contains("listening on") {
                    let _ = tx.send(());
                }
                line.clear();
            }
        });
        let start = Instant::now();
        loop {
            if rx.recv_timeout(Duration::from_millis(50)).is_ok() {
                self.child = Some(child);
                return Ok(());
            }
            if let Some(status) = child.try_wait().unwrap() {
                std::thread::sleep(Duration::from_millis(100));
                return Err(format!("exit {status}: {}", self.log.lock().unwrap()));
            }
            if start.elapsed() > LISTEN_WAIT {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timeout: {}", self.log.lock().unwrap()));
            }
        }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().unwrap().id()
    }

    fn alive(&self) -> bool {
        self.child.as_ref().is_some_and(|c| {
            std::fs::read_to_string(format!("/proc/{}/stat", c.id()))
                .map(|s| !s.contains(") Z"))
                .unwrap_or(false)
        })
    }

    /// A clean stop: SIGTERM to the exact child. The store reopens clean.
    fn stop(&mut self) {
        let mut c = self.child.take().unwrap();
        // SAFETY: SIGTERM to the exact pid of the child this test started.
        assert_eq!(unsafe { libc::kill(c.id() as i32, libc::SIGTERM) }, 0);
        let _ = c.wait();
    }

    /// A crash: SIGKILL of the exact child.
    fn crash(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// A start on the existing store, with the reconcile a responder gives
    /// (a crash leaves the store unclean).
    fn restart(&mut self, pins: &[(u8, [u8; 16])], extra: &[String]) -> Result<(), String> {
        self.spawn(false, pins, extra)?;
        let _ = call(&self.sock, Message::ConfirmReconcile);
        Ok(())
    }

    fn call(&self, m: Message) -> Message {
        call(&self.sock, m)
    }

    fn release(&self) -> Message {
        self.call(Message::SecretRelease { path: ROLE.into() })
    }

    fn serves(&self, v: &[u8]) -> bool {
        is_value(&self.release(), v)
    }

    fn store_secret(&self, path: &str, v: &[u8]) {
        assert_eq!(
            self.call(Message::SecretStore {
                owner_uid: me(),
                path: path.into(),
                secret: SecretBytes::new(v.to_vec()),
            }),
            Message::VaultVersion { version: 1 }
        );
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    /// The bytes of every file under the store's KEK directory.
    fn kek_bytes(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut v: Vec<_> = files(&self.store.join("kek"))
            .into_iter()
            .map(|p| {
                let b = std::fs::read(&p).unwrap();
                (p, b)
            })
            .collect();
        v.sort();
        v
    }

    // ---- audit ----

    /// A refused grant request: makes one audit record, and its refusal code
    /// is 22 once the audit deadline has passed.
    fn grant_code(&self) -> u16 {
        let m = self.call(Message::SessionPrepare {
            service_id: [1; 16],
            incarnation_id: [2; 16],
            nonce: fresh_nonce(),
            digest: [4; 32],
            job_deadline: None,
            path: "/app/db".into(),
            tier: 1,
            assurance: 0,
            local_lifetime_secs: 60,
            upstream_lifetime_secs: None,
            scopes: vec![],
            destination: None,
            delivery_mode: 0,
        });
        refusal_code(&m).unwrap_or(0)
    }

    fn pull(&self) -> AuditBatchWire {
        match self.call(Message::AuditPull {
            after: 0,
            max: 4096,
        }) {
            Message::AuditBatch { batch } => batch,
            other => panic!("pull: {other:?}"),
        }
    }

    /// (acknowledged, head)
    fn status(&self) -> (u64, u64) {
        match self.call(Message::AuditStatusRequest) {
            Message::AuditStatus { status } => (status.acknowledged, status.head),
            other => panic!("status: {other:?}"),
        }
    }

    fn epochs(&self) -> Vec<AuditEpochWire> {
        match self.call(Message::AuditEpochsRequest) {
            Message::AuditEpochs { epochs } => epochs,
            other => panic!("epochs: {other:?}"),
        }
    }

    /// The receipt a sink under `seed` and `key` returns for the head.
    fn head_receipt(&self, seed: u8, key: [u8; 16]) -> Message {
        let b = self.pull();
        assert!(b.head > 0, "no record to receipt");
        receipt(&b, b.head, seed, key)
    }

    /// Returns the receipt for the head and requires that core takes it.
    fn receipt_head(&self, seed: u8, key: [u8; 16]) {
        let m = self.call(self.head_receipt(seed, key));
        assert_eq!(m, Message::ControlOk, "{m:?}");
    }

    /// The test is this shard's sink: it returns receipts until core holds no
    /// unacknowledged record. Core's audit timers run only while one is
    /// unacknowledged (ADR 0011: an alert record after 10 s, denial after
    /// 60 s), so after this the shard's epochs stay as they are, and its next
    /// operation is not denied for audit, however long the test takes.
    fn settle_audit(&self, seed: u8, key: [u8; 16]) {
        // A receipt can add its own audit record, so one may not be enough.
        for _ in 0..8 {
            let (acknowledged, head) = self.status();
            if acknowledged == head {
                return;
            }
            self.receipt_head(seed, key);
        }
        panic!(
            "core still holds unacknowledged records: {:?}",
            self.status()
        );
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.crash();
    }
}

/// A nonce no earlier request used, so a refusal is never a replay.
fn fresh_nonce() -> [u8; 16] {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let mut n = [0u8; 16];
    n[..8].copy_from_slice(
        &NEXT
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .to_le_bytes(),
    );
    n[8..].copy_from_slice(&now().to_le_bytes());
    n
}

fn hash_of(b: &AuditBatchWire, seq: u64) -> [u8; 32] {
    b.records
        .iter()
        .find(|r| {
            ccsd_core::audit::AuditRecord::decode(&r.bytes)
                .unwrap()
                .sequence
                == seq
        })
        .map(|r| {
            SignedAudit {
                bytes: r.bytes.clone(),
                signature: r.signature,
            }
            .hash()
        })
        .unwrap_or_else(|| panic!("sequence {seq} not in the batch"))
}

/// A receipt for `seq` of `b`, signed by the issuer of `seed` under `key`.
fn receipt(b: &AuditBatchWire, seq: u64, seed: u8, key: [u8; 16]) -> Message {
    let issuer = ReceiptIssuer::from_seed(&[seed; 32], key).unwrap();
    let s = issuer.sign(Receipt {
        store_id: b.store_id,
        store_incarnation: b.incarnation,
        stream_epoch: b.epoch,
        sequence: seq,
        record_hash: hash_of(b, seq),
        retained_at: now(),
        receipt_key_id: key,
    });
    Message::ReceiptSubmit {
        receipt: s.bytes,
        signature: s.signature,
    }
}

/// Nothing a run says or writes may hold a secret value.
fn no_secret_leaked(said: &[String], nodes: &[&Node], extra: &[&Path]) {
    let secrets: [&[u8]; 2] = [PW_A, PW_B];
    for line in said {
        for s in secrets {
            assert!(!contains(line.as_bytes(), s), "secret in output: {line}");
        }
    }
    let mut all: Vec<PathBuf> = Vec::new();
    for n in nodes {
        for s in secrets {
            assert!(!contains(n.log().as_bytes(), s), "secret in a log");
        }
        all.extend(files(&n.store));
    }
    for d in extra {
        all.extend(files(d));
    }
    for f in all {
        let b = std::fs::read(&f).unwrap_or_default();
        for s in secrets {
            assert!(!contains(&b, s), "secret in {f:?}");
        }
    }
}

/// What a rotation of one key kind must not change on that shard.
#[derive(Debug, PartialEq, Eq)]
struct Others {
    store_id: [u8; 16],
    incarnation: u64,
    kek: Vec<(PathBuf, Vec<u8>)>,
}

fn others(n: &Node) -> Others {
    let incarnation = match n.call(Message::AuditPull { after: 0, max: 1 }) {
        Message::AuditBatch { batch } => batch.incarnation,
        _ => 0,
    };
    Others {
        store_id: n.id,
        incarnation,
        kek: n.kek_bytes(),
    }
}

// ---- the receipt issuer key ------------------------------------------------

/// What the stale receipt did.
struct Stale {
    refused_code: Option<u16>,
    ack_moved: bool,
    grant_after: u16,
}

/// Rotates shard A's issuer key K1 to K2 in two steps (both pinned, then K2
/// only) with the sink silent, and submits a receipt signed by the retired K1.
/// `defeat` starts the last step with the retired key still honored.
fn rotate_receipt_key(defeat: bool) -> (Stale, Vec<String>) {
    let mut said = Vec::new();
    let mut a = Node::new("r1a", None, Some(&[(SEED_A1, KEY_A1)]), PW_A);
    let b = Node::new("r1b", None, Some(&[(SEED_B, KEY_B)]), PW_B);
    let b_pid = b.pid();
    // Both shards serve and are receipted under their own key.
    for (n, seed, key) in [(&a, SEED_A1, KEY_A1), (&b, SEED_B, KEY_B)] {
        n.grant_code();
        n.receipt_head(seed, key);
        assert_ne!(n.grant_code(), 22, "denied for audit at the start");
    }
    let before = others(&a);

    // Step 1: both keys pinned. The sink is silent across the restart, so
    // core fails closed until a receipt covers the new epoch's head.
    a.stop();
    a.restart(&[(SEED_A1, KEY_A1), (SEED_A2, KEY_A2)], &[])
        .unwrap();
    assert_ne!(a.grant_code(), 22, "denied at once, before any deadline");
    // The old key still works in the overlap and lifts the denial.
    a.receipt_head(SEED_A1, KEY_A1);
    assert_ne!(a.grant_code(), 22);

    // Step 2: the old key is retired. Sink silent again.
    let mut extra: Vec<String> = vec![];
    if defeat {
        let old = ReceiptIssuer::from_seed(&[SEED_A1; 32], KEY_A1).unwrap();
        extra = vec![
            "--test-defeat-retired-receipt-key".into(),
            format!("{}:{}", hex(&KEY_A1), hex(&old.public_key())),
        ];
    }
    a.stop();
    a.restart(&[(SEED_A2, KEY_A2)], &extra).unwrap();
    // The sink is down: no receipt returns for longer than the 60 s deadline.
    // The rotation already completed, because rotation is not gated.
    a.grant_code();
    std::thread::sleep(Duration::from_secs(62));
    assert_eq!(
        a.grant_code(),
        22,
        "the sink is down and grants are not denied"
    );
    assert_eq!(
        refusal_code(&a.release()),
        Some(22),
        "a secret release is not denied with the sink down"
    );
    let (ack_before, _) = a.status();
    let m = a.call(a.head_receipt(SEED_A1, KEY_A1));
    said.push(format!("{m:?}"));
    let (ack_after, head) = a.status();
    let stale = Stale {
        refused_code: refusal_code(&m),
        ack_moved: ack_after > ack_before,
        grant_after: a.grant_code(),
    };
    if !defeat {
        // The new key lifts it.
        a.receipt_head(SEED_A2, KEY_A2);
        // The receipt's own audit record may sit above it.
        let (ack, _) = a.status();
        assert!(ack >= head, "the new key's receipt did not advance");
        assert_ne!(a.grant_code(), 22, "the new key did not lift the denial");
        // Only the pin set changed: same store, incarnation, KEK, value.
        assert_eq!(others(&a), before, "another authority changed");
        a.settle_audit(SEED_A2, KEY_A2);
        assert!(a.serves(PW_A));
        // The other shard is the same process with the same key and serves.
        assert!(b.alive());
        assert_eq!(b.pid(), b_pid);
        b.grant_code();
        b.receipt_head(SEED_B, KEY_B);
        b.settle_audit(SEED_B, KEY_B);
        assert!(b.serves(PW_B));
        // B never honored A's keys, old or new.
        let m = b.call(b.head_receipt(SEED_A2, KEY_A2));
        assert_eq!(refusal_code(&m), Some(23), "{m:?}");
        said.push(a.log());
        said.push(b.log());
        no_secret_leaked(&said, &[&a, &b], &[]);
    }
    (stale, said)
}

#[test]
fn receipt_issuer_key_rotates_alone_and_the_retired_key_is_refused() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let (stale, _) = rotate_receipt_key(false);
    assert_eq!(
        stale.refused_code,
        Some(23),
        "the retired key was not refused"
    );
    assert!(
        !stale.ack_moved,
        "the retired key advanced the acknowledgement"
    );
    assert_eq!(stale.grant_after, 22, "the retired key lifted the denial");
}

#[test]
fn defeat_run_a_retired_receipt_key_still_honored_wrongly_passes() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID, defeat run");
    let (stale, _) = rotate_receipt_key(true);
    assert!(
        stale.ack_moved && stale.refused_code.is_none(),
        "the defeat switch did not make the stale key pass"
    );
    assert_ne!(
        stale.grant_after, 22,
        "the denial stayed under the stale key"
    );
}

// ---- the audit signing key -------------------------------------------------

fn record_verifies(r: &ccsd_protocol::audit_wire::AuditRecordWire, key: &[u8; 65]) -> bool {
    let k = verifying_key(key).unwrap();
    SignedAudit {
        bytes: r.bytes.clone(),
        signature: r.signature,
    }
    .verify(&k)
}

#[test]
fn audit_signing_key_rotates_with_each_epoch_and_a_stale_epoch_is_refused() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let mut said = Vec::new();
    let pins = [(SEED_A1, KEY_A1)];
    let mut a = Node::new("r2a", None, Some(&pins), PW_A);
    let b = Node::new("r2b", None, Some(&[(SEED_B, KEY_B)]), PW_B);
    let b_pid = b.pid();
    a.grant_code();
    let e1_batch = a.pull();
    // Both epoch lists are compared whole later, record counts included, so
    // neither shard may still owe a receipt when its list is read.
    a.settle_audit(SEED_A1, KEY_A1);
    let e1 = a.epochs();
    assert_eq!(e1.len(), 1);
    let before = others(&a);
    b.settle_audit(SEED_B, KEY_B);
    let b_epochs = b.epochs();

    // Rotation by a clean start: the pins stay fixed.
    a.stop();
    a.restart(&pins, &[]).unwrap();
    let e2 = a.epochs();
    assert_eq!(e2.len(), 2, "no new epoch after a start");
    assert_eq!(e2[0], e1[0], "the first epoch's key or binding changed");
    assert_ne!(
        e2[1].audit_key, e2[0].audit_key,
        "the audit key did not change"
    );
    assert!(e2[1].epoch > e2[0].epoch);
    // Epoch one's records verify under epoch one's key and no other.
    for r in &e1_batch.records {
        assert!(record_verifies(r, &e2[0].audit_key));
        assert!(
            !record_verifies(r, &e2[1].audit_key),
            "old record under new key"
        );
    }
    // Only the audit key changed: the pins, store, KEK and value did not.
    assert_eq!(others(&a), before);
    assert!(a.serves(PW_A));

    // A stale epoch: the receipt for epoch one's head, signed by the pinned
    // issuer, is refused. The acknowledgement does not move.
    let stale = receipt(&e1_batch, e1_batch.head, SEED_A1, KEY_A1);
    let m = a.call(stale.clone());
    said.push(format!("{m:?}"));
    assert_eq!(refusal_code(&m), Some(23), "{m:?}");
    assert_eq!(a.status().0, 0);
    a.receipt_head(SEED_A1, KEY_A1);
    assert_ne!(a.grant_code(), 22);

    // A crash is a rotation too: the next start is epoch three, with a third
    // key, and the two earlier epochs stay verifiable.
    a.crash();
    a.restart(&pins, &[]).unwrap();
    let e3 = a.epochs();
    assert_eq!(e3.len(), 3, "{e3:?}");
    assert_eq!(e3[0], e2[0], "the first epoch changed");
    assert_eq!(
        e3[1].audit_key, e2[1].audit_key,
        "the second epoch's key changed"
    );
    assert_eq!(e3[1].prev_head, e2[1].prev_head);
    assert!(e3[2].audit_key != e3[0].audit_key && e3[2].audit_key != e3[1].audit_key);
    let m = a.call(stale);
    assert_eq!(refusal_code(&m), Some(23), "{m:?}");
    assert!(a.serves(PW_A));
    assert_eq!(others(&a).store_id, before.store_id);

    // The other shard never changed epoch or key.
    assert!(b.alive());
    assert_eq!(b.pid(), b_pid);
    assert_eq!(b.epochs(), b_epochs);
    assert!(b.serves(PW_B));
    said.push(a.log());
    said.push(b.log());
    no_secret_leaked(&said, &[&a, &b], &[]);
}

// ---- the workload key ------------------------------------------------------

fn key_create(n: &Node) -> ([u8; 16], [u8; 65]) {
    match n.call(Message::KeyCreate) {
        Message::KeyInfo { key_id, public_key } => (key_id, public_key),
        other => panic!("KeyCreate: {other:?}"),
    }
}

fn signs(n: &Node, key: [u8; 16]) -> bool {
    matches!(
        n.call(Message::KeySign {
            key_id: key,
            message: b"claim".to_vec()
        }),
        Message::Signature(_)
    )
}

fn unknown(n: &Node, key: [u8; 16]) -> bool {
    n.call(Message::KeyInspect(key)) == Message::Error(ErrorCode::UnknownKey)
}

#[test]
fn workload_key_rotates_and_the_deleted_key_is_refused() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let mut a = Node::new("r3a", None, None, PW_A);
    let b = Node::new("r3b", None, None, PW_B);
    let b_pid = b.pid();
    let (a_old, a_old_pub) = key_create(&a);
    let (b_key, b_pub) = key_create(&b);
    assert!(signs(&a, a_old) && signs(&b, b_key));
    let before = others(&a);

    // Rotate: a new key, then the old one is deleted.
    let (a_new, a_new_pub) = key_create(&a);
    assert_ne!(a_new_pub, a_old_pub);
    assert_eq!(a.call(Message::KeyDelete(a_old)), Message::ControlOk);
    assert!(signs(&a, a_new));
    // The stale key is refused, by sign and by inspect, and cannot return.
    assert!(!signs(&a, a_old));
    assert!(unknown(&a, a_old));
    assert_eq!(
        a.call(Message::KeyDelete(a_old)),
        Message::Error(ErrorCode::UnknownKey)
    );
    // Only the workload key changed. The vault, KEK and identity did not.
    assert_eq!(others(&a), before);
    assert!(a.serves(PW_A));
    // The other shard's key is the same key and still signs. A's keys are not
    // visible there.
    assert_eq!(
        b.call(Message::KeyInspect(b_key)),
        Message::KeyInfo {
            key_id: b_key,
            public_key: b_pub
        }
    );
    assert!(signs(&b, b_key));
    assert!(unknown(&b, a_new) && unknown(&b, a_old));
    assert!(b.alive() && b.pid() == b_pid && b.serves(PW_B));

    // A crash between the create and the delete of a rotation: the keys live
    // in memory only, so no key survives and the workload creates a new one.
    let (mid_old, _) = key_create(&a);
    let (mid_new, _) = key_create(&a);
    a.crash();
    a.restart(&[], &[]).unwrap();
    assert!(unknown(&a, mid_old) && unknown(&a, mid_new) && unknown(&a, a_new));
    // A clean stop is no different: no key survives (ADR 0036).
    let (kept, _) = key_create(&a);
    assert!(signs(&a, kept));
    a.stop();
    a.restart(&[], &[]).unwrap();
    assert!(unknown(&a, kept) && !signs(&a, kept));
    assert_eq!(
        a.call(Message::KeySign {
            key_id: kept,
            message: b"claim".to_vec()
        }),
        Message::Error(ErrorCode::UnknownKey)
    );
    let (again, again_pub) = key_create(&a);
    assert!(signs(&a, again));
    assert_ne!(again_pub, a_new_pub);
    assert!(a.serves(PW_A));
    assert!(signs(&b, b_key), "the other shard lost its key");
    let said = vec![a.log(), b.log()];
    no_secret_leaked(&said, &[&a, &b], &[]);
}

// ---- the audit key while core runs (ADR 0036) -------------------------------

fn rotate_audit_key(n: &Node) -> (bool, String) {
    let o = ctl(&["--socket", n.sock.to_str().unwrap(), "audit", "rotate-key"]);
    (o.status.success(), format!("{}{}", out(&o), err(&o)))
}

#[test]
fn the_audit_key_rotates_while_core_runs_and_a_kill_leaves_a_verifiable_journal() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let pins = [(SEED_A1, KEY_A1)];
    let a = Node::new("r8a", None, Some(&pins), PW_A);
    let b = Node::new("r8b", None, Some(&[(SEED_B, KEY_B)]), PW_B);
    let (a_pid, b_pid) = (a.pid(), b.pid());
    a.grant_code();
    let e1_batch = a.pull();
    let before = others(&a);
    b.settle_audit(SEED_B, KEY_B);
    let b_epochs = b.epochs();
    let (key_a, _) = key_create(&a);

    // Rotate with no restart: the same process, a new epoch under a new key.
    let (okay, text) = rotate_audit_key(&a);
    assert!(okay, "{text}");
    assert_eq!(a.pid(), a_pid);
    let e2 = a.epochs();
    assert_eq!(e2.len(), 2, "no new epoch");
    assert_ne!(e2[1].audit_key, e2[0].audit_key);
    assert_eq!(e2[1].prev_head, e2[0].head_hash, "the epochs do not chain");
    for r in &e1_batch.records {
        assert!(record_verifies(r, &e2[0].audit_key));
    }
    a.grant_code();
    let b2 = a.pull();
    assert_eq!(b2.epoch, e2[1].epoch);
    assert!(b2
        .records
        .iter()
        .all(|r| record_verifies(r, &e2[1].audit_key)));
    assert!(!b2
        .records
        .iter()
        .any(|r| record_verifies(r, &e2[0].audit_key)));
    // A receipt for epoch one is refused, one for the new epoch is taken.
    let stale = receipt(&e1_batch, e1_batch.head, SEED_A1, KEY_A1);
    assert_eq!(refusal_code(&a.call(stale)), Some(23));
    a.receipt_head(SEED_A1, KEY_A1);
    // Only the audit key changed: the store, KEK, workload key and value.
    assert_eq!(others(&a), before);
    a.settle_audit(SEED_A1, KEY_A1);
    assert!(signs(&a, key_a) && a.serves(PW_A));
    // The other shard never moved.
    assert!(b.alive() && b.pid() == b_pid && b.epochs() == b_epochs && b.serves(PW_B));
    drop(a);

    // A SIGKILL at an unknown step of the rotation: the journal verifies, the
    // store starts, and every epoch has its own key and chains to the last.
    let rounds: u64 = std::env::var("KR_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);
    let delays = [0u64, 300, 1_000, 2_500, 5_000, 9_000, 15_000, 30_000];
    let mut rotated_before_kill = BTreeSet::new();
    for (i, delay_us) in (0..rounds)
        .map(|r| delays[r as usize % delays.len()] + r / 8 * 137)
        .enumerate()
    {
        let mut a = Node::new(&format!("r8k{i}"), None, Some(&pins), PW_A);
        a.grant_code();
        let sock = a.sock.display().to_string();
        let mut rot = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
            .args(["--socket", &sock, "audit", "rotate-key"])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_micros(delay_us));
        a.crash();
        let _ = rot.wait();
        let journal = a.store.join("journal.log");
        assert!(
            ccsd_core::runtime::verify_audit_trail(&journal).is_ok(),
            "round {i}: the journal does not verify after the kill"
        );
        a.restart(&pins, &[])
            .unwrap_or_else(|e| panic!("round {i}: {e}"));
        let eps = a.epochs();
        rotated_before_kill.insert(eps.len());
        let keys: BTreeSet<_> = eps.iter().map(|e| e.audit_key).collect();
        assert_eq!(keys.len(), eps.len(), "round {i}: a key was reused");
        for w in eps.windows(2) {
            assert!(w[1].epoch == w[0].epoch + 1, "round {i}: {eps:?}");
            if w[0].records > 0 {
                assert_eq!(w[1].prev_head, w[0].head_hash, "round {i}: chain");
            }
        }
        assert!(
            ccsd_core::runtime::verify_audit_trail(&journal).is_ok(),
            "round {i}: the journal does not verify after the restart"
        );
        assert!(a.serves(PW_A), "round {i}: the value is gone");
        // A rotation can be run again and finishes.
        let (okay, text) = rotate_audit_key(&a);
        assert!(okay, "round {i}: {text}");
        // B's sink keeps receipting: the rounds together outlast 60 s.
        b.settle_audit(SEED_B, KEY_B);
        assert!(
            b.alive() && b.pid() == b_pid && b.serves(PW_B),
            "round {i}: B"
        );
    }
    eprintln!("epoch counts after the kill: {rotated_before_kill:?}");
    let said = vec![b.log()];
    no_secret_leaked(&said, &[&b], &[]);
}

// ---- the host identity -----------------------------------------------------

fn lib_cfg(dir: &Path, id: [u8; 16], seal: &Path) -> Config {
    let mut c = Config::new(dir, id);
    c.admins = BTreeSet::from([me()]);
    c.responders = BTreeSet::from([me()]);
    c.seal_service = Some(seal.to_path_buf());
    c
}

#[test]
fn host_identity_rotates_and_the_old_identity_is_refused() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    // One seal service serves both shards, so a change of A's identity is
    // made on the registry B also lives in.
    let root = private_dir("r4");
    let svc_sock = root.path().join("seal.sock");
    let svc_dir = root.path().join("seal");
    std::fs::create_dir(&svc_dir).unwrap();
    std::fs::set_permissions(&svc_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _svc = Service::start(&svc_dir, &svc_sock);
    let mut a = Node::new("r4a", Some(&svc_sock), None, PW_A);
    let mut b = Node::new("r4b", Some(&svc_sock), None, PW_B);
    let b_pid = b.pid();
    let (old_a, old_b) = (
        load_instance(&a.store, false).unwrap(),
        load_instance(&b.store, false).unwrap(),
    );
    assert_ne!(old_a, old_b);
    let service_kek = std::fs::read(svc_dir.join("software.kek")).unwrap();
    assert!(a.serves(PW_A) && b.serves(PW_B));

    // A's host is replaced: a backup under the old identity, a restore into
    // incarnation 2 under a new identity.
    a.crash();
    let (rt, _) = Runtime::open(lib_cfg(&a.store, a.id, &svc_sock)).unwrap();
    rt.confirm_reconcile(me()).unwrap();
    let backup = root.path().join("backup.vault");
    let info = rt.backup_vault(me(), &backup).unwrap();
    drop(rt);
    let new_dir = root.path().join("store2");
    std::fs::create_dir(&new_dir).unwrap();
    std::fs::set_permissions(&new_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (rt, report) = Runtime::restore(
        lib_cfg(&new_dir, a.id, &svc_sock),
        &backup,
        RestoreRequest {
            uid: me(),
            evidence: FencingEvidence::DevelopmentUnfenced,
            freshness: Freshness::Checkpoint {
                incarnation: info.incarnation,
                counter: info.counter,
                manifest_hash: info.manifest_hash,
            },
            prior_latch: PriorLatch::Unavailable,
            prior_seal_instance: Some(old_a),
        },
    )
    .unwrap();
    assert_eq!(report.new_incarnation, 2);
    drop(rt);
    let new_a = load_instance(&new_dir, false).unwrap();
    assert_ne!(new_a, old_a, "the host identity did not change");

    // The operator revokes the old identity at the service.
    OperatorSeal::connect_unix(&svc_sock, old_a, unsafe { libc::getuid() })
        .unwrap()
        .revoke()
        .unwrap();
    // The old identity can never enrol again, and the old store does not start.
    let rival = OperatorSeal::connect_unix(&svc_sock, old_a, unsafe { libc::getuid() })
        .and_then(|s| s.register(a.id, 2));
    assert!(rival.is_err(), "the revoked identity enrolled again");
    let old_store = a.store.clone();
    let old_start = a.restart(&[], &[]);
    let text = old_start.expect_err("the old identity's store started");
    assert!(a.child.is_none());
    // The new identity serves the same secret from the new store.
    a.store = new_dir.clone();
    a.sock = root.path().join("a2.sock");
    a.restart(&[], &[]).expect("the new identity starts");
    assert!(matches!(
        a.call(Message::PolicyApply {
            policy: policy(a.id)
        }),
        Message::PolicyApplied { .. }
    ));
    assert!(a.serves(PW_A));
    // A crash right after the rotation keeps one identity.
    a.crash();
    a.restart(&[], &[]).unwrap();
    assert_eq!(load_instance(&new_dir, false).unwrap(), new_a);
    assert!(a.serves(PW_A));

    // Only A's identity changed: the service's KEK, B's identity, B's process
    // and B's reads. A restart of B after the rotation still opens its vault.
    assert_eq!(
        std::fs::read(svc_dir.join("software.kek")).unwrap(),
        service_kek
    );
    assert_eq!(load_instance(&b.store, false).unwrap(), old_b);
    assert!(b.alive() && b.pid() == b_pid && b.serves(PW_B));
    b.crash();
    b.restart(&[], &[]).unwrap();
    assert!(b.serves(PW_B), "B's own identity stopped working");
    let said = vec![text, a.log(), b.log()];
    no_secret_leaked(&said, &[&a, &b], &[root.path(), &old_store]);
}

// ---- the KEK ---------------------------------------------------------------

fn rotate_kek(n: &Node) -> (bool, String) {
    let o = ctl(&["--socket", n.sock.to_str().unwrap(), "seal", "rotate-kek"]);
    (o.status.success(), format!("{}{}", out(&o), err(&o)))
}

fn copy_file(from: &Path, to: &Path) {
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::copy(from, to).unwrap();
}

#[test]
fn kek_rotates_alone_and_a_stale_vault_is_refused() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let mut a = Node::new("r5a", None, None, PW_A);
    let b = Node::new("r5b", None, None, PW_B);
    let b_pid = b.pid();
    let b_kek = b.kek_bytes();
    let (key, key_pub) = key_create(&a);
    let a_before = others(&a);
    // The state before the rotation: the vault and the KEK of epoch one.
    let snap = private_dir("r5s");
    for f in files(&a.store) {
        if f.file_name()
            .is_some_and(|n| n == "vault.bin" || n == "vault")
            || f.starts_with(a.store.join("kek"))
        {
            copy_file(&f, &snap.path().join(f.strip_prefix(&a.store).unwrap()));
        }
    }
    assert!(!files(snap.path()).is_empty(), "nothing was snapshotted");

    let (okay, text) = rotate_kek(&a);
    assert!(okay, "{text}");
    assert!(text.contains("epoch 2"), "{text}");
    // Only the KEK changed: a new KEK file, the old one retired, the same
    // store, incarnation, workload key and value.
    let a_after = others(&a);
    assert_eq!(a_after.store_id, a_before.store_id);
    assert_eq!(a_after.incarnation, a_before.incarnation);
    assert_ne!(a_after.kek, a_before.kek, "the KEK did not change");
    assert!(a.store.join("kek/software.kek.retired").exists());
    assert!(a.serves(PW_A));
    assert_eq!(
        a.call(Message::KeyInspect(key)),
        Message::KeyInfo {
            key_id: key,
            public_key: key_pub
        }
    );
    // The other shard's KEK, vault and process are the same.
    assert_eq!(b.kek_bytes(), b_kek);
    assert!(b.alive() && b.pid() == b_pid && b.serves(PW_B));
    // A restart serves under the new KEK.
    a.crash();
    a.restart(&[], &[]).unwrap();
    assert!(a.serves(PW_A));

    // A stale epoch: the vault and KEK of epoch one put back over the new
    // ones. The journal names the new vault, so the daemon refuses to start.
    a.crash();
    let new_state = private_dir("r5n");
    for f in files(&a.store) {
        copy_file(
            &f,
            &new_state.path().join(f.strip_prefix(&a.store).unwrap()),
        );
    }
    for f in files(snap.path()) {
        copy_file(&f, &a.store.join(f.strip_prefix(snap.path()).unwrap()));
    }
    let stale = a.restart(&[], &[]);
    let text = stale.expect_err("a stale vault and KEK started");
    assert!(a.child.is_none());
    assert!(!contains(text.as_bytes(), PW_A));
    // The new state restored: the daemon serves again, one valid state.
    for f in files(new_state.path()) {
        copy_file(&f, &a.store.join(f.strip_prefix(new_state.path()).unwrap()));
    }
    a.restart(&[], &[]).unwrap();
    assert!(a.serves(PW_A));
    assert!(b.serves(PW_B));
    let said = vec![text, a.log(), b.log()];
    no_secret_leaked(&said, &[&a, &b], &[snap.path(), new_state.path()]);
}

#[test]
fn a_kill_during_kek_rotation_leaves_one_valid_vault() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let b = Node::new("r6b", None, None, PW_B);
    let b_pid = b.pid();
    let mut epochs_seen = BTreeSet::new();
    // The kill lands at an unknown step of the rotation: each round waits a
    // different time before the SIGKILL. The step-exact matrix is the
    // failpoint test `seal_migration_tests.rs`, not repeated here.
    // `KR_ROUNDS=N` (default 8) runs more rounds, for a stress run by hand.
    let rounds: u64 = std::env::var("KR_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);
    let delays = [0u64, 300, 1_000, 2_500, 5_000, 9_000, 15_000, 30_000];
    for (i, delay_us) in (0..rounds)
        .map(|r| delays[r as usize % delays.len()] + r / 8 * 137)
        .enumerate()
    {
        let mut a = Node::new(&format!("r6a{i}"), None, None, PW_A);
        let sock = a.sock.display().to_string();
        let mut rot = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
            .args(["--socket", &sock, "seal", "rotate-kek"])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_micros(delay_us));
        a.crash();
        let _ = rot.wait();
        if let Err(e) = a.restart(&[], &[]) {
            let ls = std::process::Command::new("ls")
                .args(["-laR"])
                .arg(&a.store)
                .output()
                .unwrap();
            panic!("round {i}: no valid vault: {e}\n{}", out(&ls));
        }
        assert!(a.serves(PW_A), "round {i}: the value is gone");
        // One KEK epoch is live: the retired file exists only if epoch two is.
        let rotated = a.store.join("kek/software.kek.retired").exists();
        epochs_seen.insert(rotated);
        // A rotation can be (re)run and finishes, or waits for the erase.
        let (okay, text) = rotate_kek(&a);
        assert!(
            okay || text.contains("SealRetirePending"),
            "round {i}: {text}"
        );
        assert!(a.serves(PW_A));
        assert!(
            b.alive() && b.pid() == b_pid && b.serves(PW_B),
            "round {i}: B was affected"
        );
    }
    eprintln!("kill landed before and after the commit: {epochs_seen:?}");
}

// ---- the approver roster ---------------------------------------------------

struct Team {
    dir: tempfile::TempDir,
    keys: Vec<(String, String)>,
}

impl Team {
    fn new(ids: &[&str]) -> Team {
        let mut t = Team {
            dir: private_dir("r7w"),
            keys: vec![],
        };
        for id in ids {
            let o = ok(approver(&[
                "keygen",
                "--id",
                id,
                "--key",
                &t.w(&format!("{id}.key")),
            ]));
            let (_, pk) = o.lines().next().unwrap().rsplit_once(':').unwrap();
            t.keys.push((id.to_string(), pk.to_string()));
        }
        t
    }

    fn w(&self, n: &str) -> String {
        self.dir.path().join(n).display().to_string()
    }

    fn pk(&self, id: &str) -> &str {
        &self.keys.iter().find(|(i, _)| i == id).unwrap().1
    }

    fn roster(&self, store: &[u8; 16], epoch: u64, members: &[&str], name: &str) -> String {
        let file = self.w(name);
        let mut args = vec![
            "roster".to_string(),
            "--store".into(),
            hex(store),
            "--epoch".into(),
            epoch.to_string(),
            "--threshold".into(),
            "2".into(),
            "--out".into(),
            file.clone(),
        ];
        for id in members {
            args.push("--entry".into());
            args.push(format!("{id}:{}", self.pk(id)));
        }
        let r: Vec<&str> = args.iter().map(String::as_str).collect();
        ok(approver(&r));
        file
    }

    /// A roster request on `shard`, signed by `signers`, as a bundle file.
    /// Empty when the tool itself refuses a bundle below the threshold.
    fn ceremony(&self, shard: &Node, roster: &str, tag: &str, signers: &[&str]) -> String {
        let s = shard.sock.display().to_string();
        let sent = self.w(&format!("{tag}.sent"));
        std::fs::create_dir(&sent).unwrap();
        let o = ok(ctl(&[
            "--socket",
            &s,
            "team",
            "request",
            "roster",
            roster,
            "--out-dir",
            &sent,
        ]));
        let op = field(&o, "operation_id");
        let f = self.w(&format!("{tag}.f"));
        std::fs::create_dir(&f).unwrap();
        ok(approver(&["fetch", "--socket", &s, "--out-dir", &f]));
        let mut sigs = Vec::new();
        for id in signers {
            let sig = self.w(&format!("{tag}.{id}.sig"));
            ok(approver(&[
                "sign",
                "--id",
                id,
                "--key",
                &self.w(&format!("{id}.key")),
                "--request",
                &format!("{f}/{op}.request"),
                "--payload",
                &format!("{f}/{op}.payload"),
                "--out",
                &sig,
                "--yes",
            ]));
            sigs.push(sig);
        }
        let bundle = self.w(&format!("{tag}.bundle"));
        let mut args = vec![
            "bundle".to_string(),
            "--request".into(),
            format!("{f}/{op}.request"),
            "--payload".into(),
            format!("{f}/{op}.payload"),
            "--out".into(),
            bundle.clone(),
        ];
        for sg in &sigs {
            args.push("--sig".into());
            args.push(sg.clone());
        }
        let r: Vec<&str> = args.iter().map(String::as_str).collect();
        if !approver(&r).status.success() {
            return String::new();
        }
        bundle
    }
}

fn execute(shard: &Node, bundle: &str) -> Output {
    ctl(&[
        "--socket",
        shard.sock.to_str().unwrap(),
        "team",
        "execute",
        bundle,
    ])
}

fn roster_of(shard: &Node) -> String {
    ok(ctl(&[
        "--socket",
        shard.sock.to_str().unwrap(),
        "team",
        "roster",
    ]))
}

#[test]
fn approver_roster_rotates_and_a_stale_roster_epoch_is_refused() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let mut said = Vec::new();
    let mut a = Node::new("r8a", None, None, PW_A);
    let b = Node::new("r8b", None, None, PW_B);
    let b_pid = b.pid();
    let t = Team::new(&["alice", "bob", "carol", "dave"]);
    let old = ["alice", "bob", "carol"];
    for (n, tag) in [(&a, "a1"), (&b, "b1")] {
        let r = t.roster(&n.id, 1, &old, &format!("{tag}.roster"));
        let bundle = t.ceremony(n, &r, tag, &old);
        ok(execute(n, &bundle));
        assert!(roster_of(n).contains("roster epoch 1"));
    }
    let before = others(&a);
    let (key, key_pub) = key_create(&a);

    // A request made under epoch one, fully signed and held back.
    let held_roster = t.roster(&a.id, 2, &["alice", "bob", "carol"], "held.roster");
    let held = t.ceremony(&a, &held_roster, "held", &["alice", "bob"]);
    assert!(!held.is_empty());

    // The rotation: carol leaves and dave joins. Dave must sign for his own
    // enrolment, and the old roster's quorum signs for the change.
    let new = ["alice", "bob", "dave"];
    let r2 = t.roster(&a.id, 2, &new, "a2.roster");
    let rotate = t.ceremony(&a, &r2, "a2", &["alice", "bob", "dave"]);
    assert!(!rotate.is_empty());
    ok(execute(&a, &rotate));
    let after = roster_of(&a);
    assert!(after.contains("roster epoch 2"), "{after}");
    assert!(
        after.contains("dave") || after.contains(t.pk("dave")),
        "{after}"
    );
    // Only the roster changed.
    assert_eq!(others(&a), before);
    assert!(a.serves(PW_A));
    assert!(
        matches!(a.call(Message::KeyInspect(key)), Message::KeyInfo { public_key, .. } if public_key == key_pub)
    );

    // Stale roster epoch: the request held from epoch one is refused.
    let o = execute(&a, &held);
    assert!(
        !o.status.success(),
        "a stale epoch's bundle executed: {}",
        out(&o)
    );
    said.push(err(&o));
    assert!(roster_of(&a).contains("roster epoch 2"));
    // Stale approver: carol, who left, plus alice is one valid signature.
    let r3 = t.roster(&a.id, 3, &new, "a3.roster");
    let by_old = t.ceremony(&a, &r3, "a3", &["alice", "carol"]);
    if !by_old.is_empty() {
        let o = execute(&a, &by_old);
        assert!(
            !o.status.success(),
            "a removed approver counted: {}",
            out(&o)
        );
        said.push(err(&o));
    }
    assert!(roster_of(&a).contains("roster epoch 2"));
    // The new quorum moves it to epoch three: dave counts.
    let by_new = t.ceremony(&a, &r3, "a3b", &["alice", "dave"]);
    assert!(!by_new.is_empty());
    ok(execute(&a, &by_new));
    assert!(roster_of(&a).contains("roster epoch 3"));

    // A crash between the signatures and the execute of a rotation: the
    // roster is not half moved. One more epoch via a bundle held over the kill.
    let r4 = t.roster(&a.id, 4, &new, "a4.roster");
    let crash_bundle = t.ceremony(&a, &r4, "a4", &["alice", "bob"]);
    assert!(!crash_bundle.is_empty());
    a.crash();
    a.restart(&[], &[]).unwrap();
    assert!(
        roster_of(&a).contains("roster epoch 3"),
        "the crash moved the roster"
    );
    let o = execute(&a, &crash_bundle);
    let epoch = if o.status.success() { 4 } else { 3 };
    assert!(roster_of(&a).contains(&format!("roster epoch {epoch}")));
    if o.status.success() {
        let again = execute(&a, &crash_bundle);
        // A second execute of a consumed bundle changes nothing: it answers
        // as already recorded and the roster stays at epoch four.
        assert!(
            out(&again).contains("recorded true") || !again.status.success(),
            "a bundle executed twice: {}{}",
            out(&o),
            out(&again)
        );
        assert!(roster_of(&a).contains("roster epoch 4"));
        said.push(err(&again));
    } else {
        said.push(err(&o));
    }
    assert!(a.serves(PW_A));

    // The other shard still has the first roster, and carol still counts.
    assert!(roster_of(&b).contains("roster epoch 1"));
    assert!(b.alive() && b.pid() == b_pid && b.serves(PW_B));
    let rb = t.roster(&b.id, 2, &old, "b2.roster");
    let with_carol = t.ceremony(&b, &rb, "b2", &["alice", "carol"]);
    assert!(!with_carol.is_empty());
    ok(execute(&b, &with_carol));
    assert!(roster_of(&b).contains("roster epoch 2"));
    said.push(a.log());
    said.push(b.log());
    no_secret_leaked(&said, &[&a, &b], &[t.dir.path()]);
}
