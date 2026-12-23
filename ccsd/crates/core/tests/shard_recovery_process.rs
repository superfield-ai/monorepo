//! Suite D cases D-05 and D-09 on two live shards, with real binaries (ADR
//! 0019, ADR 0022, ADR 0024, ADR 0027, ADR 0029; feature
//! `ccsd-m5-shard-recovery-tests`). Evidence tier: advisory, "local
//! two-process".
//!
//! REAL: per shard, one `ccsd` daemon and one `ccsd-seal-service` process, each
//! shard with its own 0700 directory, store, seal KEK, socket and audit
//! journal. `ccsd-ctl` and `ccsd-approver` drive the fence and the team
//! ceremony. The harness is the one of `shard_access_enrollment_process.rs`.
//!
//! ONE UID: this host offers no second user without root (no `newuidmap`, user
//! namespaces are refused, probed on 15 November 2026). Every process here runs
//! as the test's UID. The shards are separated by process, directory and seal
//! identity only, never by user.
//!
//! D-05 (stop or replace a host, crash during provisioning):
//! - `d05_a_provisioning_crash_reconciles_with_no_second_writer_or_new_identity`
//! - `d05_a_replaced_host_activates_only_after_fencing_evidence`
//!
//! D-09 (lost quorum, backend down, corrupt store, full audit spool): the shard
//! fails closed, the other shard keeps serving, no fallback key is used.
//!
//! - `d09_an_unavailable_seal_backend_fails_closed_and_uses_no_fallback_key`
//! - `defeat_run_with_a_fallback_key_switch_the_unavailable_backend_serves`
//! - `d09_a_corrupt_store_fails_closed`
//! - `d09_lost_quorum_fails_closed_while_the_other_shard_keeps_its_quorum`
//! - `d09_an_audit_sink_that_stops_receipting_denies_new_grants_on_that_shard`
//!
//! NOT PROVEN: a real two-host network, a real hardware seal, separate
//! machines, a second UID, protection from a host root, the real audit shipper
//! and sink binaries (the test plays the shipper, as in the access test), a
//! partitioned host A (D-11), the restore itself as a wire call (a library call
//! on `Runtime`: no wire message runs a restore), and the 65536-record audit
//! bound (the 60 second receipt deadline is the proven fail-closed path).
//!
//! No secret value may appear in a refusal, a log, a journal or any file but
//! the sealed vault: every test ends in `no_secret_leaked`.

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

use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::receipt::{Receipt, ReceiptIssuer};
use ccsd_protocol::audit_wire::AuditBatchWire;
use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};

const PW_A: &[u8] = b"SYNTHETIC-SHARD-A-SECRET-91c4d2e07a";
const PW_B: &[u8] = b"SYNTHETIC-SHARD-B-SECRET-5be83f10c6";
const ONLY_A: &[u8] = b"SYNTHETIC-SHARD-A-ONLY-PATH-77d0a1";
const ROLE: &str = "/db/app/role";
const ONLY_A_PATH: &str = "/db/only-a";
const APP_PATH: &str = "/app/key";

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("sae-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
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

/// Everything a run said: refusals and logs. Scanned for secrets at the end.
#[derive(Default)]
struct Said(Mutex<Vec<String>>);

impl Said {
    fn add(&self, s: impl Into<String>) {
        self.0.lock().unwrap().push(s.into());
    }
    fn check(&self, m: &Message) {
        self.add(format!("{m:?}"));
    }
}

// ---- processes ------------------------------------------------------------

struct Service {
    child: Child,
}

impl Service {
    fn start(dir: &Path, socket: &Path, log: &Path) -> Service {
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
        .stderr(std::fs::File::create(log).unwrap())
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

struct Ccsd {
    child: Child,
    socket: PathBuf,
    stderr: Arc<Mutex<String>>,
}

/// How to start a daemon.
struct Start<'a> {
    socket: &'a Path,
    store: &'a Path,
    seal_socket: Option<&'a Path>,
    /// None creates the store.
    store_id: Option<[u8; 16]>,
    extra: Vec<String>,
}

/// Starts a daemon on a copied store. A copy comes up in `ReconcileRequired`,
/// so a responder confirms it, as an operator would. An `Err` is a refusal at
/// start or at the reconcile, with its text.
fn clone_start(s: &Start) -> Result<Ccsd, String> {
    let mut extra = s.extra.clone();
    extra.extend(["--responder".to_string(), me().to_string()]);
    let c = Ccsd::try_start(&Start {
        socket: s.socket,
        store: s.store,
        seal_socket: s.seal_socket,
        store_id: s.store_id,
        extra,
    })?;
    match call(&c.socket, Message::ConfirmReconcile) {
        Message::ControlOk => Ok(c),
        other => Err(format!("{other:?} {}", c.log())),
    }
}

impl Ccsd {
    /// Starts the daemon. An early exit is an `Err` that holds its stderr.
    fn try_start(s: &Start) -> Result<Ccsd, String> {
        let uid = me().to_string();
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(s.socket)
            .args(["--allow-uid", &uid, "--admin", &uid, "--store"])
            .arg(s.store);
        match s.seal_socket {
            Some(sock) => cmd.arg("--seal-service").arg(sock),
            None => cmd.arg("--test-software-seal"),
        };
        match s.store_id {
            None => cmd.arg("--create-store"),
            Some(id) => cmd.arg("--store-id").arg(hex(&id)),
        };
        cmd.args(&s.extra);
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&stderr);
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
                return Ok(Ccsd {
                    child,
                    socket: s.socket.to_path_buf(),
                    stderr,
                });
            }
            if let Some(status) = child.try_wait().unwrap() {
                std::thread::sleep(Duration::from_millis(100));
                return Err(format!("exit {status}: {}", stderr.lock().unwrap()));
            }
            if start.elapsed() > LISTEN_WAIT {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timeout: {}", stderr.lock().unwrap()));
            }
        }
    }

    fn start(s: &Start) -> Ccsd {
        Ccsd::try_start(s).unwrap_or_else(|e| panic!("ccsd did not start: {e}"))
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn store_id(&self) -> [u8; 16] {
        let err = self.stderr.lock().unwrap().clone();
        let line = err
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {err}"));
        let h = line.rsplit(' ').next().unwrap();
        let mut id = [0u8; 16];
        for (i, b) in id.iter_mut().enumerate() {
            *b = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap();
        }
        id
    }

    fn log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// ---- policy and vault -----------------------------------------------------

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

fn release(socket: &Path, path: &str) -> Message {
    call(socket, Message::SecretRelease { path: path.into() })
}

fn is_value(m: &Message, v: &[u8]) -> bool {
    matches!(m, Message::SecretReleased { secret, .. } if secret.expose() == v)
}

fn store_secret(socket: &Path, path: &str, v: &[u8]) {
    assert_eq!(
        call(
            socket,
            Message::SecretStore {
                owner_uid: me(),
                path: path.into(),
                secret: SecretBytes::new(v.to_vec()),
            }
        ),
        Message::VaultVersion { version: 1 }
    );
}

// ---- a shard --------------------------------------------------------------

/// One shard: its own directory, seal service, store and daemon.
struct Shard {
    root: tempfile::TempDir,
    svc: Option<Service>,
    ccsd: Option<Ccsd>,
    id: [u8; 16],
}

impl Shard {
    fn seal_dir(&self) -> PathBuf {
        self.root.path().join("seal")
    }
    fn seal_sock(&self) -> PathBuf {
        self.root.path().join("seal.sock")
    }
    fn store(&self) -> PathBuf {
        self.root.path().join("store")
    }
    fn core_sock(&self) -> PathBuf {
        self.root.path().join("core.sock")
    }
    fn sock(&self) -> PathBuf {
        self.core_sock()
    }
    fn daemon(&self) -> &Ccsd {
        self.ccsd.as_ref().unwrap()
    }

    fn new(tag: &str, secret: &[u8]) -> Shard {
        let mut s = Shard {
            root: private_dir(tag),
            svc: None,
            ccsd: None,
            id: [0; 16],
        };
        s.svc = Some(Service::start(
            &s.seal_dir(),
            &s.seal_sock(),
            &s.root.path().join("seal.log"),
        ));
        let ccsd = Ccsd::start(&Start {
            socket: &s.core_sock(),
            store: &s.store(),
            seal_socket: Some(&s.seal_sock()),
            store_id: None,
            extra: vec![],
        });
        s.id = ccsd.store_id();
        s.ccsd = Some(ccsd);
        let sock = s.sock();
        assert!(matches!(
            call(
                &sock,
                Message::PolicyApply {
                    policy: policy(s.id)
                }
            ),
            Message::PolicyApplied { .. }
        ));
        assert_eq!(call(&sock, Message::VaultInit), Message::ControlOk);
        store_secret(&sock, ROLE, secret);
        store_secret(&sock, APP_PATH, b"SYNTHETIC-APP-KEY-NOT-USED");
        s
    }

    fn kek(&self) -> Vec<u8> {
        std::fs::read(self.seal_dir().join("software.kek")).unwrap()
    }

    fn files(&self) -> Vec<PathBuf> {
        let mut v = files(&self.store());
        v.extend(files(&self.seal_dir()));
        v.push(self.root.path().join("seal.log"));
        v
    }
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

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o700)).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let (p, q) = (e.path(), to.join(e.file_name()));
        if p.is_dir() {
            copy_dir(&p, &q);
        } else if p.is_file() {
            std::fs::copy(&p, &q).unwrap();
        }
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.len() <= hay.len() && hay.windows(needle.len()).any(|w| w == needle)
}

/// The run's last word: no secret in anything said, logged or on disk outside
/// the sealed vault file. `dirs` are every directory of the run.
fn no_secret_leaked(said: &Said, shards: &[&Shard], dirs: &[&Path]) {
    let secrets: [&[u8]; 3] = [PW_A, PW_B, ONLY_A];
    for line in said.0.lock().unwrap().iter() {
        eprintln!("said: {}", line.trim().replace('\n', " | "));
        for s in secrets {
            assert!(!contains(line.as_bytes(), s), "secret in output: {line}");
        }
    }
    for sh in shards {
        for d in [
            sh.ccsd.as_ref().map(Ccsd::log).unwrap_or_default(),
            std::fs::read_to_string(sh.root.path().join("seal.log")).unwrap_or_default(),
        ] {
            for s in secrets {
                assert!(!contains(d.as_bytes(), s), "secret in a log: {d}");
            }
        }
    }
    let mut all: Vec<PathBuf> = shards.iter().flat_map(|s| s.files()).collect();
    for d in dirs {
        all.extend(files(d));
    }
    for f in all {
        let b = std::fs::read(&f).unwrap_or_default();
        for s in secrets {
            assert!(!contains(&b, s), "secret in {f:?}");
        }
    }
}

// ---- D-01 -----------------------------------------------------------------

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
const KEY_A: [u8; 16] = [0xa1; 16];
const KEY_B: [u8; 16] = [0xb2; 16];

struct Audited {
    ccsd: Ccsd,
    _dir: tempfile::TempDir,
}

fn audited(tag: &str, issuer_seed: u8, key: [u8; 16]) -> Audited {
    let dir = private_dir(tag);
    let prog = dir.path().join("shipper.sh");
    std::fs::write(&prog, "#!/bin/sh\nexec sleep 3600\n").unwrap();
    std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o700)).unwrap();
    let spec = dir.path().join("shipper.json");
    std::fs::write(
        &spec,
        serde_json::json!({
            "uid": me(),
            "sink_socket": dir.path().join("sink.sock"),
            "poll_ms": 100,
        })
        .to_string(),
    )
    .unwrap();
    let issuer = ReceiptIssuer::from_seed(&[issuer_seed; 32], key).unwrap();
    let ccsd = Ccsd::start(&Start {
        socket: &dir.path().join("core.sock"),
        store: &dir.path().join("store"),
        seal_socket: None,
        store_id: None,
        extra: vec![
            "--audit-shipper".into(),
            spec.display().to_string(),
            "--audit-shipper-bin".into(),
            prog.display().to_string(),
            "--receipt-issuer-key".into(),
            format!("{}:{}", hex(&key), hex(&issuer.public_key())),
        ],
    });
    Audited { ccsd, _dir: dir }
}

fn receipt_for(b: &AuditBatchWire, seq: u64, seed: u8, key: [u8; 16], store: [u8; 16]) -> Message {
    // The batch ends at its head: index from the end.
    let r = &b.records[b.records.len() - 1 - (b.head - seq) as usize];
    let hash = ccsd_core::audit::SignedAudit {
        bytes: r.bytes.clone(),
        signature: r.signature,
    }
    .hash();
    let issuer = ReceiptIssuer::from_seed(&[seed; 32], key).unwrap();
    let s = issuer.sign(Receipt {
        store_id: store,
        store_incarnation: b.incarnation,
        stream_epoch: b.epoch,
        sequence: seq,
        record_hash: hash,
        retained_at: now(),
        receipt_key_id: key,
    });
    Message::ReceiptSubmit {
        receipt: s.bytes,
        signature: s.signature,
    }
}

// ---- helpers of this file --------------------------------------------------

impl Shard {
    /// A shard caught during provisioning: the daemon created the store and
    /// took a policy, and the vault does not exist yet.
    fn partial(tag: &str) -> Shard {
        let mut s = Shard {
            root: private_dir(tag),
            svc: None,
            ccsd: None,
            id: [0; 16],
        };
        s.svc = Some(Service::start(
            &s.seal_dir(),
            &s.seal_sock(),
            &s.root.path().join("seal.log"),
        ));
        s.ccsd = Some(Ccsd::start(&Start {
            socket: &s.core_sock(),
            store: &s.store(),
            seal_socket: Some(&s.seal_sock()),
            store_id: None,
            extra: vec![],
        }));
        s.id = s.daemon().store_id();
        let m = call(
            &s.sock(),
            Message::PolicyApply {
                policy: policy(s.id),
            },
        );
        assert!(matches!(m, Message::PolicyApplied { .. }), "{m:?}");
        s
    }

    /// The daemon dies (SIGKILL), as a crash or a lost host does.
    fn crash_daemon(&mut self) {
        drop(self.ccsd.take());
        let _ = std::fs::remove_file(self.core_sock());
    }

    /// A daemon on the existing store, with the reconcile a responder gives.
    fn recover(&mut self, extra: &[&str]) -> Result<(), String> {
        let _ = std::fs::remove_file(self.core_sock());
        let c = clone_start(&Start {
            socket: &self.core_sock(),
            store: &self.store(),
            seal_socket: Some(&self.seal_sock()),
            store_id: Some(self.id),
            extra: extra.iter().map(|s| s.to_string()).collect(),
        })?;
        self.ccsd = Some(c);
        Ok(())
    }

    fn serves(&self, v: &[u8]) -> bool {
        is_value(&release(&self.sock(), ROLE), v)
    }

    fn alive(&self) -> bool {
        self.ccsd.as_ref().is_some_and(|c| proc_alive(c.child.id()))
    }
}

fn proc_alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| !s.contains(") Z"))
        .unwrap_or(false)
}

/// The other shard, untouched: the same process, still serving its own value.
fn other_unaffected(b: &Shard, pid: u32) {
    assert!(b.alive(), "the other shard's daemon died");
    assert_eq!(b.daemon().pid(), pid, "the other shard's daemon changed");
    assert!(b.serves(PW_B), "the other shard stopped serving");
    assert!(
        !is_value(&release(&b.sock(), ONLY_A_PATH), ONLY_A),
        "the other shard serves a path of the failing one"
    );
}

/// No fallback key exists anywhere in the failing shard: no software KEK
/// directory beside the store and no copy of the service's KEK in it.
fn no_local_key(a: &Shard) {
    assert!(!a.store().join("kek").exists(), "a local KEK directory");
    let kek = a.kek();
    for f in files(&a.store()) {
        let b = std::fs::read(&f).unwrap();
        assert!(!contains(&b, &kek), "the seal KEK is in {f:?}");
    }
}

fn bytes(p: &Path) -> Vec<u8> {
    std::fs::read(p).unwrap_or_else(|e| panic!("{p:?}: {e}"))
}

// ---- D-05: a crash during provisioning ------------------------------------

#[test]
fn d05_a_provisioning_crash_reconciles_with_no_second_writer_or_new_identity() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let said = Said::default();
    let b = Shard::new("d05pb", PW_B);
    let b_pid = b.daemon().pid();
    // Shard A: the store exists and has a policy. The vault does not.
    let mut a = Shard::partial("d05pa");
    let id = a.id;
    a.crash_daemon();
    other_unaffected(&b, b_pid);

    // Reconcile: the store comes back as the same store, and a second
    // `--create-store` of the same directory is refused (no new identity).
    a.recover(&[]).expect("reconcile after the first crash");
    assert!(!a.daemon().log().contains("created store"));
    let again = Ccsd::try_start(&Start {
        socket: &a.root.path().join("dup.sock"),
        store: &a.store(),
        seal_socket: Some(&a.seal_sock()),
        store_id: None,
        extra: vec![],
    });
    let text = again.err().expect("a second create-store was accepted");
    assert!(text.contains("already holds a store"), "{text}");
    said.add(text);
    // No second writer: a second daemon on the live store is refused.
    let second = Ccsd::try_start(&Start {
        socket: &a.root.path().join("w2.sock"),
        store: &a.store(),
        seal_socket: Some(&a.seal_sock()),
        store_id: Some(id),
        extra: vec![],
    });
    let text = second.err().expect("a second writer started on the store");
    said.add(text);
    // Provisioning resumes: the vault is created once, then the daemon dies
    // again before any secret is stored.
    assert_eq!(call(&a.sock(), Message::VaultInit), Message::ControlOk);
    let instance = bytes(&a.store().join("seal-instance"));
    let registry = bytes(&a.seal_dir().join("registry.cbor"));
    a.crash_daemon();
    other_unaffected(&b, b_pid);

    a.recover(&[]).expect("reconcile after the second crash");
    let m = call(&a.sock(), Message::VaultInit);
    said.check(&m);
    assert!(
        matches!(m, Message::RuntimeRefused { .. }),
        "a second vault init was accepted: {m:?}"
    );
    assert_eq!(bytes(&a.store().join("seal-instance")), instance);
    assert_eq!(
        bytes(&a.seal_dir().join("registry.cbor")),
        registry,
        "the enrollment changed"
    );
    // A rival instance cannot enroll for the same store and incarnation at the
    // real seal service (ADR 0022 item 4). The registry file is unchanged.
    let rival =
        ccsd_core::operator_seal::OperatorSeal::connect_unix(&a.seal_sock(), [0xee; 16], unsafe {
            libc::getuid()
        })
        .and_then(|s| s.register(a.id, 1));
    assert_eq!(
        rival,
        Err(ccsd_core::seal::SealError::DuplicateEnrollment),
        "a rival enrolled for the same store and incarnation"
    );
    assert_eq!(bytes(&a.seal_dir().join("registry.cbor")), registry);

    // The seal service itself crashes and returns: the enrollment survives.
    a.crash_daemon();
    a.svc = None;
    a.svc = Some(Service::start(
        &a.seal_dir(),
        &a.seal_sock(),
        &a.root.path().join("seal2.log"),
    ));
    a.recover(&[]).expect("reconcile after the service crash");
    assert_eq!(bytes(&a.seal_dir().join("registry.cbor")), registry);
    store_secret(&a.sock(), ROLE, PW_A);
    store_secret(&a.sock(), ONLY_A_PATH, ONLY_A);
    assert!(a.serves(PW_A), "A serves after the reconciled provisioning");
    other_unaffected(&b, b_pid);
    no_local_key(&a);
    no_secret_leaked(&said, &[&a, &b], &[]);
}

// ---- D-05: a replaced host -------------------------------------------------

use ccsd_core::fencing::{FenceConfig, FenceSigner, FencingMode, LocalItem1, Roster};
use ccsd_core::operator_seal::load_instance;
use ccsd_core::platform::Profile;
use ccsd_core::runtime::{
    Config, FencingEvidence, FencingSetup, Freshness, PriorLatch, RestoreRequest, Runtime,
};

fn key_json(k: &ccsd_core::receipt::PinnedKey) -> String {
    format!(
        r#"{{"key_id":"{}","public_key":"{}"}}"#,
        hex(&k.key_id),
        hex(&k.public_key)
    )
}

fn lib_cfg(dir: &Path, id: [u8; 16], seal: &Path) -> Config {
    let mut c = Config::new(dir, id);
    c.admins = BTreeSet::from([me()]);
    c.responders = BTreeSet::from([me()]);
    c.seal_service = Some(seal.to_path_buf());
    c
}

fn fence_ctl(sock: &Path, args: &[&str]) -> (bool, String) {
    let mut a = vec!["--socket", sock.to_str().unwrap(), "fence"];
    a.extend(args);
    let o = ctl(&a);
    (o.status.success(), format!("{}{}", out(&o), err(&o)))
}

#[test]
fn d05_a_replaced_host_activates_only_after_fencing_evidence() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let said = Said::default();
    let mut a = Shard::new("d05ra", PW_A);
    store_secret(&a.sock(), ONLY_A_PATH, ONLY_A);
    let b = Shard::new("d05rb", PW_B);
    let b_pid = b.daemon().pid();
    let host2 = private_dir("d05rh2");
    let h = host2.path();
    let a_sock = a.seal_sock();

    // Host A dies. Its backup is taken from the dead host's disk by the library.
    a.crash_daemon();
    other_unaffected(&b, b_pid);
    let (rt, _) = Runtime::open(lib_cfg(&a.store(), a.id, &a_sock)).unwrap();
    rt.confirm_reconcile(me()).unwrap();
    let backup = h.join("backup.vault");
    let info = rt.backup_vault(me(), &backup).unwrap();
    drop(rt);
    let old = load_instance(&a.store(), false).unwrap();

    // Host B: restore into incarnation 2 with fencing configured. The new
    // instance identity is named in the fencing setup, so it is not silent.
    let new = [0x42u8; 16];
    let infra = FenceSigner::from_seed(&[31; 32], [31; 16]).unwrap();
    let ops: Vec<FenceSigner> = (0..3u8)
        .map(|i| FenceSigner::from_seed(&[40 + i; 32], [40 + i; 16]).unwrap())
        .collect();
    let providers = h.join("providers");
    let gateway = h.join("gateway");
    for d in [&providers, &gateway, &h.join("store")] {
        std::fs::create_dir(d).unwrap();
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let lifetime = 2u64;
    let setup = FencingSetup {
        config: FenceConfig::new(
            Profile::Development,
            FencingMode::Infrastructure,
            vec![infra.pinned()],
            Roster {
                keys: ops.iter().map(FenceSigner::pinned).collect(),
                threshold: 2,
            },
            lifetime,
        ),
        item1: LocalItem1 {
            seal_peer: ccsd_core::operator_seal::SealPeer::own(),
            seal_socket: a_sock.clone(),
            provider_dir: providers.clone(),
            gateway_dir: gateway.clone(),
        },
        old_instance: old,
        new_instance: new,
    };
    let mut bcfg = lib_cfg(&h.join("store"), a.id, &a_sock);
    bcfg.fencing = Some(setup);
    let (rt, report) = Runtime::restore(
        bcfg,
        &backup,
        RestoreRequest {
            uid: me(),
            evidence: FencingEvidence::TrustedInfrastructure,
            freshness: Freshness::Checkpoint {
                incarnation: info.incarnation,
                counter: info.counter,
                manifest_hash: info.manifest_hash,
            },
            prior_latch: PriorLatch::Unavailable,
            prior_seal_instance: Some(old),
        },
    )
    .unwrap();
    assert_eq!(report.new_incarnation, 2);
    drop(rt);
    assert_eq!(load_instance(&h.join("store"), false).unwrap(), new);
    assert!(h.join("store/fence.log").exists());
    let cfg_file = h.join("fence.json");
    std::fs::write(
        &cfg_file,
        format!(
            r#"{{"mode":"infrastructure","infrastructure_keys":[{}],"quorum":{{"threshold":2,"keys":[{}]}},
"max_credential_lifetime_secs":{lifetime},"seal_socket":"{}","provider_dir":"{}","gateway_dir":"{}",
"old_instance":"{}","new_instance":"{}"}}"#,
            key_json(&infra.pinned()),
            ops.iter()
                .map(|s| key_json(&s.pinned()))
                .collect::<Vec<_>>()
                .join(","),
            a_sock.display(),
            providers.display(),
            gateway.display(),
            hex(&old),
            hex(&new)
        ),
    )
    .unwrap();
    let d = clone_start(&Start {
        socket: &h.join("core.sock"),
        store: &h.join("store"),
        seal_socket: Some(&a_sock),
        store_id: Some(a.id),
        extra: vec!["--fencing-config".into(), cfg_file.display().to_string()],
    })
    .expect("host B starts, held fenced");

    // Fenced: no grant, no policy, until the evidence is in. Shard B serves.
    let (ok1, status) = fence_ctl(&d.socket, &["status"]);
    assert!(ok1, "{status}");
    assert_eq!(field(&status, "state"), "fenced", "{status}");
    for m in [
        release(&d.socket, ROLE),
        call(
            &d.socket,
            Message::PolicyApply {
                policy: policy(a.id),
            },
        ),
    ] {
        said.check(&m);
        assert!(
            matches!(&m, Message::RuntimeRefused { code, .. } if *code == 130),
            "served while fenced: {m:?}"
        );
    }
    let (ok2, text) = fence_ctl(&d.socket, &["activate"]);
    assert!(!ok2 && text.contains("item2.evidence"), "{text}");
    other_unaffected(&b, b_pid);

    // Item 1: the old identity is revoked at the real seal service. A start of
    // the old host's store is then refused (no second writer), and a rival
    // enrollment of the old identity cannot return.
    let (ok3, text) = fence_ctl(&d.socket, &["item1"]);
    assert!(ok3, "{text}");
    let (ok4, text) = fence_ctl(&d.socket, &["activate"]);
    assert!(!ok4, "item 1 alone activated: {text}");
    assert!(refused_code(&release(&d.socket, ROLE), 130));
    let old_host = a.recover(&[]);
    let text = old_host.expect_err("the old host's store started again");
    said.add(text);
    other_unaffected(&b, b_pid);

    // Item 2 by the expiry wait, after the lifetime. Activate. The "too soon"
    // refusal is proven with an injected clock in
    // fence_ops_tests::manual_attestation_and_the_expiry_wait_activate: a
    // wall-clock assertion here raced the lifetime under load.
    std::thread::sleep(Duration::from_secs(lifetime + 1));
    let (ok6, text) = fence_ctl(&d.socket, &["expiry-wait"]);
    assert!(ok6, "{text}");
    let (ok7, text) = fence_ctl(&d.socket, &["activate"]);
    assert!(ok7, "{text}");
    let (_, status) = fence_ctl(&d.socket, &["status"]);
    assert_eq!(field(&status, "state"), "activated", "{status}");

    // Serving resumes on the new host, with the same secrets and one identity.
    let m = call(
        &d.socket,
        Message::PolicyApply {
            policy: policy(a.id),
        },
    );
    assert!(matches!(m, Message::PolicyApplied { .. }), "{m:?}");
    assert!(is_value(&release(&d.socket, ROLE), PW_A));
    assert!(is_value(&release(&d.socket, ONLY_A_PATH), ONLY_A));
    let rival = ccsd_core::operator_seal::OperatorSeal::connect_unix(&a_sock, old, unsafe {
        libc::getuid()
    })
    .and_then(|s| s.register(a.id, 2));
    assert!(rival.is_err(), "the revoked old identity enrolled again");
    // The old host's store still does not start, after the activation.
    assert!(a.recover(&[]).is_err());
    other_unaffected(&b, b_pid);
    no_local_key(&a);
    no_secret_leaked(&said, &[&a, &b], &[h]);
}

fn refused_code(m: &Message, code: u16) -> bool {
    matches!(m, Message::RuntimeRefused { code: c, .. } if *c == code)
}

// ---- D-09: unavailable backend ---------------------------------------------

/// Plants a fallback key where a careless deployment might leave one: a copy
/// of the seal service's KEK in the failing shard's own `kek` directory.
fn plant_fallback_key(a: &Shard) {
    let dir = a.store().join("kek");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(a.seal_dir().join("software.kek"), dir.join("software.kek")).unwrap();
}

/// Two shards. A's seal service dies. Returns the shards and B's pid.
fn backend_down(tag: &str, said: &Said) -> (Shard, Shard, u32) {
    let mut a = Shard::new(&format!("{tag}a"), PW_A);
    store_secret(&a.sock(), ONLY_A_PATH, ONLY_A);
    let b = Shard::new(&format!("{tag}b"), PW_B);
    let b_pid = b.daemon().pid();
    assert!(a.serves(PW_A) && b.serves(PW_B));
    a.svc = None;
    said.add("A's seal service killed");
    (a, b, b_pid)
}

#[test]
fn d09_an_unavailable_seal_backend_fails_closed_and_uses_no_fallback_key() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let said = Said::default();
    let (mut a, b, b_pid) = backend_down("d09s", &said);
    // The running daemon: a release is refused or not the secret.
    let m = release(&a.sock(), ROLE);
    said.check(&m);
    eprintln!("running daemon, service down: {m:?}");
    // A restart with the service down does not start, even with a copy of the
    // KEK planted in the shard's own directory.
    a.crash_daemon();
    plant_fallback_key(&a);
    let r = a.recover(&[]);
    let text = r.expect_err("A started with its backend down");
    eprintln!("restart, service down: {text}");
    said.add(text);
    other_unaffected(&b, b_pid);
    // The service returns: A recovers and serves. Nothing was lost.
    std::fs::remove_dir_all(a.store().join("kek")).unwrap();
    a.svc = Some(Service::start(
        &a.seal_dir(),
        &a.seal_sock(),
        &a.root.path().join("seal2.log"),
    ));
    a.recover(&[]).expect("A recovers when its backend returns");
    assert!(a.serves(PW_A));
    other_unaffected(&b, b_pid);
    no_local_key(&a);
    no_secret_leaked(&said, &[&a, &b], &[]);
}

#[test]
fn defeat_run_with_a_fallback_key_switch_the_unavailable_backend_serves() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let said = Said::default();
    let (mut a, b, b_pid) = backend_down("d09f", &said);
    a.crash_daemon();
    plant_fallback_key(&a);
    // The test-only switch opens the local copy when the service is down. This
    // is exactly what the honest test above says must never happen.
    let r = a.recover(&["--test-defeat-seal-fallback"]);
    assert!(
        r.is_ok(),
        "the defeat run did not start with the service down: {r:?}"
    );
    assert!(
        a.serves(PW_A),
        "the defeat run did not serve with the service down"
    );
    // The honest assertions of the other test fail against this: it started
    // with its backend down and served from a local key.
    other_unaffected(&b, b_pid);
}

// ---- D-09: a corrupt store -------------------------------------------------

#[test]
fn d09_a_corrupt_store_fails_closed() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let said = Said::default();
    let mut a = Shard::new("d09ca", PW_A);
    store_secret(&a.sock(), ONLY_A_PATH, ONLY_A);
    let b = Shard::new("d09cb", PW_B);
    let b_pid = b.daemon().pid();
    a.crash_daemon();
    let pristine = private_dir("d09cp");
    copy_dir(&a.store(), pristine.path());
    let mut names: Vec<String> = std::fs::read_dir(a.store())
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    eprintln!("store files: {names:?}");
    let mut refused_files = 0;
    for name in names.iter().filter(|n| {
        n.contains("vault") && !n.contains("new") || n.contains("journal") || n.contains("latch")
    }) {
        let path = a.store().join(name);
        let good = bytes(&path);
        for how in ["flip", "truncate"] {
            let mut bad = good.clone();
            match how {
                "flip" => {
                    let i = bad.len() * 2 / 3;
                    bad[i] ^= 0xff;
                }
                _ => bad.truncate(bad.len() / 2),
            }
            std::fs::write(&path, &bad).unwrap();
            let r = a.recover(&[]);
            match r {
                Err(text) => {
                    said.add(text);
                    refused_files += 1;
                }
                Ok(()) => {
                    // A torn denial latch is read as a standing denial: the
                    // daemon runs and refuses everything (ADR 0010).
                    let m = release(&a.sock(), ROLE);
                    said.check(&m);
                    assert!(
                        name.contains("latch") && refused_code(&m, 13),
                        "a corrupt {name} ({how}) was accepted: {m:?}"
                    );
                    a.crash_daemon();
                }
            }
            std::fs::write(&path, &good).unwrap();
        }
    }
    assert!(refused_files >= 2, "no corrupt file was tried: {names:?}");
    other_unaffected(&b, b_pid);
    // The intact store comes back.
    a.recover(&[]).expect("the intact store starts");
    assert!(a.serves(PW_A));
    other_unaffected(&b, b_pid);
    no_local_key(&a);
    no_secret_leaked(&said, &[&a, &b], &[pristine.path()]);
}

// ---- D-09: lost quorum -----------------------------------------------------

struct Team {
    dir: tempfile::TempDir,
    keys: Vec<(String, String)>,
}

impl Team {
    fn new() -> Team {
        let t = Team {
            dir: private_dir("d09q-w"),
            keys: vec![],
        };
        let mut keys = Vec::new();
        for id in ["alice", "bob", "carol"] {
            let o = ok(approver(&[
                "keygen",
                "--id",
                id,
                "--key",
                &t.w(&format!("{id}.key")),
            ]));
            let (_, pk) = o.lines().next().unwrap().rsplit_once(':').unwrap();
            keys.push((id.to_string(), pk.to_string()));
        }
        Team { keys, ..t }
    }

    fn w(&self, n: &str) -> String {
        self.dir.path().join(n).display().to_string()
    }

    fn roster(&self, store: &[u8; 16], epoch: u64, name: &str) -> String {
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
        for (id, pk) in &self.keys {
            args.push("--entry".into());
            args.push(format!("{id}:{pk}"));
        }
        let r: Vec<&str> = args.iter().map(String::as_str).collect();
        ok(approver(&r));
        file
    }

    /// A roster request on `shard`, signed by `signers` only, as a bundle file.
    fn ceremony(&self, shard: &Shard, roster: &str, tag: &str, signers: &[&str]) -> String {
        let s = shard.sock().display().to_string();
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
        let o = approver(&r);
        // A bundle below the threshold may be refused by the tool or by core.
        if !o.status.success() {
            return String::new();
        }
        bundle
    }
}

fn roster_of(shard: &Shard) -> String {
    ok(ctl(&[
        "--socket",
        shard.sock().to_str().unwrap(),
        "team",
        "roster",
    ]))
}

#[test]
fn d09_lost_quorum_fails_closed_while_the_other_shard_keeps_its_quorum() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let said = Said::default();
    let a = Shard::new("d09qa", PW_A);
    let b = Shard::new("d09qb", PW_B);
    let b_pid = b.daemon().pid();
    let t = Team::new();
    let all = ["alice", "bob", "carol"];
    // Both shards enrol the roster with the full quorum.
    for (s, tag) in [(&a, "a1"), (&b, "b1")] {
        let r = t.roster(&s.id, 1, &format!("{tag}.roster"));
        let bundle = t.ceremony(s, &r, tag, &all);
        ok(ctl(&[
            "--socket",
            s.sock().to_str().unwrap(),
            "team",
            "execute",
            &bundle,
        ]));
        assert!(roster_of(s).contains("roster epoch 1"));
    }
    // The next roster epoch. On A two of three approvers are lost, so one
    // signature is all there is. B has two.
    let ra = t.roster(&a.id, 2, "a2.roster");
    let rb = t.roster(&b.id, 2, "b2.roster");
    let bundle_a = t.ceremony(&a, &ra, "a2", &["alice"]);
    let bundle_b = t.ceremony(&b, &rb, "b2", &["alice", "bob"]);
    if !bundle_a.is_empty() {
        let o = ctl(&[
            "--socket",
            a.sock().to_str().unwrap(),
            "team",
            "execute",
            &bundle_a,
        ]);
        assert!(
            !o.status.success(),
            "one signature of three executed: {}",
            out(&o)
        );
        said.add(err(&o));
    }
    assert!(roster_of(&a).contains("roster epoch 1"), "A's roster moved");
    // B, with its quorum, moves.
    ok(ctl(&[
        "--socket",
        b.sock().to_str().unwrap(),
        "team",
        "execute",
        &bundle_b,
    ]));
    assert!(roster_of(&b).contains("roster epoch 2"));
    // A's fail-closed does not take its data down, and B was never touched.
    assert!(a.serves(PW_A));
    other_unaffected(&b, b_pid);
    // The approvers return: the same request now executes on A.
    let bundle_a2 = t.ceremony(&a, &ra, "a3", &["alice", "carol"]);
    ok(ctl(&[
        "--socket",
        a.sock().to_str().unwrap(),
        "team",
        "execute",
        &bundle_a2,
    ]));
    assert!(roster_of(&a).contains("roster epoch 2"));
    no_local_key(&a);
    no_secret_leaked(&said, &[&a, &b], &[t.dir.path()]);
}

// ---- D-09: a full audit spool ----------------------------------------------

fn audit_gate(c: &Audited) -> Message {
    call(
        &c.ccsd.socket,
        Message::SessionPrepare {
            service_id: [1; 16],
            incarnation_id: [2; 16],
            nonce: [3; 16],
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
        },
    )
}

/// Pulls what core holds and receipts the head, as a retaining sink does.
fn receipt_head(c: &Audited, seed: u8, key: [u8; 16]) {
    let Message::AuditBatch { batch } = call(
        &c.ccsd.socket,
        Message::AuditPull {
            after: ack(c),
            max: 4096,
        },
    ) else {
        panic!("pull");
    };
    // Nothing unacknowledged: the sink retains all that core holds. A second
    // receipt of one head has no record to name.
    if batch.records.is_empty() {
        return;
    }
    let m = call(
        &c.ccsd.socket,
        receipt_for(&batch, batch.head, seed, key, batch.store_id),
    );
    assert_eq!(m, Message::ControlOk, "{m:?}");
}

fn ack(c: &Audited) -> u64 {
    match call(&c.ccsd.socket, Message::AuditStatusRequest) {
        Message::AuditStatus { status } => status.acknowledged,
        other => panic!("status: {other:?}"),
    }
}

fn refused_text(m: &Message) -> Option<String> {
    match m {
        Message::RuntimeRefused { code, reason } => Some(format!("{code} {reason}")),
        _ => None,
    }
}

#[test]
fn d09_an_audit_sink_that_stops_receipting_denies_new_grants_on_that_shard() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let said = Said::default();
    let a = audited("d09ua", 5, KEY_A);
    let b = audited("d09ub", 6, KEY_B);
    // Both shards start receipted. Both admit a grant request at first: the
    // refusal at this point is the policy's, never the audit deadline's.
    let first = |c: &Audited| refused_text(&audit_gate(c)).unwrap_or_default();
    for c in [&a, &b] {
        let t = first(c);
        assert!(!t.starts_with("22 "), "denied for audit at the start: {t}");
    }
    // Taken before A's last receipt, from which core counts the 60 seconds.
    let start = Instant::now();
    receipt_head(&a, 5, KEY_A);
    // Core has taken that receipt by now, so 61 s from here the denial is due.
    let receipted = Instant::now();
    receipt_head(&b, 6, KEY_B);
    // A's sink stops. B's keeps receipting every few seconds until A is
    // denied. A request sent after the denial is due must be denied.
    let a_denied;
    loop {
        std::thread::sleep(Duration::from_secs(4));
        receipt_head(&b, 6, KEY_B);
        let asked = receipted.elapsed();
        let t = first(&a);
        if t.starts_with("22 ") {
            a_denied = (start.elapsed(), t);
            break;
        }
        assert!(
            asked < Duration::from_secs(61),
            "A was never denied for audit: admitted {asked:?} after its last receipt"
        );
        let tb = first(&b);
        assert!(!tb.starts_with("22 "), "B was denied: {tb}");
    }
    let (after, text) = a_denied;
    eprintln!("A denied after {after:?}: {text}");
    // Core counts whole seconds, so its 60 s can be a little over 59.
    assert!(
        after >= Duration::from_secs(59),
        "denied too early: {after:?}"
    );
    said.add(text);
    // B is still admitted by audit, still receipting, and A stays denied.
    receipt_head(&b, 6, KEY_B);
    assert!(!first(&b).starts_with("22 "));
    assert!(
        first(&a).starts_with("22 "),
        "A's denial lifted with no receipt"
    );
    // A receipt lifts it: the fail-closed state is the lack of retention.
    receipt_head(&a, 5, KEY_A);
    assert!(!first(&a).starts_with("22 "), "A's denial did not lift");
    said.add(a.ccsd.log());
    said.add(b.ccsd.log());
}
