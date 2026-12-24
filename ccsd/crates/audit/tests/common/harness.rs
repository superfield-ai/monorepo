//! The real-process harness of `ship_process.rs` and `load_process.rs`: the
//! real `ccsd`, which starts the real `ccsd-audit-shipper`, plus the real sink
//! and verifier processes. One UID, one host.

#![allow(dead_code)]

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_audit::sink::{hex, AuditSink, RemoteSink, StreamId};
use ccsd_core::audit::AuditRecord;
use ccsd_core::journal::{replay_readonly, Event};
use ccsd_core::receipt::ReceiptIssuer;
use ccsd_protocol::{read_frame, write_frame, Frame, Message};

use crate::common::scratch;

pub const KEY_ID: [u8; 16] = [4; 16];
pub const SEED: [u8; 32] = [5; 32];

pub fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn private(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
}

pub fn wait_for<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `target/<profile>/ccsd`, building it if this test run did not.
fn ccsd_bin() -> PathBuf {
    core_bin("ccsd")
}

/// `target/<profile>/<name>` of a `ccsd-core` binary, building it if this test run did not.
fn core_bin(name: &str) -> PathBuf {
    let me = std::env::current_exe().unwrap();
    let dir = me.parent().unwrap().parent().unwrap();
    let p = dir.join(name);
    if !p.is_file() {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut b = Command::new(cargo);
        b.args(["build", "--offline", "-p", "ccsd-core", "--bin", name]);
        if dir.file_name().is_some_and(|n| n == "release") {
            b.arg("--release");
        }
        assert!(b.status().unwrap().success(), "cannot build {name}");
    }
    assert!(p.is_file(), "no {name} at {}", p.display());
    p
}

/// Starts `ccsd-seal-service` with its KEK in `root/seal` and its socket at `root/seal.sock`, and returns it with the
/// flags that make `ccsd` keep no KEK and ask it: no software seal is left (feature `ccsd-software-seal-retired`,
/// ccsd ADR 0022).
fn seal_service(root: &Path) -> (Proc, Vec<String>) {
    let socket = root.join("seal.sock");
    let mut child = Command::new(core_bin("ccsd-seal-service"))
        .arg("--dir")
        .arg(root.join("seal"))
        .arg("--socket")
        .arg(&socket)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start ccsd-seal-service");
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let (mut key, mut line) = (None, String::new());
    while err.read_line(&mut line).unwrap_or(0) > 0 {
        if let Some(k) = line.strip_prefix("ccsd-seal-service: public key ") {
            key = Some(k.trim().to_owned());
        }
        if line.contains("listening on") {
            break;
        }
        line.clear();
    }
    let key = key.unwrap_or_else(|| panic!("ccsd-seal-service printed no public key: {line}"));
    // Keep its stderr open, so a later line never meets a closed pipe.
    std::thread::spawn(move || std::io::copy(&mut err, &mut std::io::sink()));
    let flags = vec![
        "--seal-service".into(),
        socket.display().to_string(),
        "--seal-service-uid".into(),
        me().to_string(),
        "--seal-service-key".into(),
        key,
    ];
    (Proc(child), flags)
}

pub struct Proc(Child);

impl Proc {
    pub fn pid(&self) -> i32 {
        self.0.id() as i32
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_ready(mut cmd: Command) -> Proc {
    let mut child = cmd.stdout(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    Proc(child)
}

pub struct Stack {
    pub root: PathBuf,
    pub sink_sock: PathBuf,
    pub sink: Option<Proc>,
    pub verifier: Proc,
    pub ccsd: Child,
    /// The seal service that holds the store's KEK, kept across core's restarts.
    pub seal: Proc,
    pub sock: PathBuf,
    pub journal: PathBuf,
    pub log: Arc<Mutex<String>>,
    /// The `ccsd` arguments after `--create-store`, for a restart.
    pub args: Vec<String>,
}

impl Drop for Stack {
    fn drop(&mut self) {
        let _ = self.ccsd.kill();
        let _ = self.ccsd.wait();
    }
}

pub fn start_sink(root: &Path, sock: &Path) -> Proc {
    start_sink_with(root, sock, &[])
}

/// The sink with extra flags, such as the test-only `--test-stall-ms`.
pub fn start_sink_with(root: &Path, sock: &Path, extra: &[&str]) -> Proc {
    let dir = root.join("sink");
    private(&dir);
    let mut c = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-audit-sink")
            .unwrap()
            .leak(),
    );
    c.args([
        "--dir",
        dir.to_str().unwrap(),
        "--socket",
        sock.to_str().unwrap(),
    ]);
    c.args(extra);
    spawn_ready(c)
}

/// `lie`: run the shipper with `--test-lie`. `trusted_issuer`: pin the
/// verifier's key (receipts-only trust). `sink`: start the sink process.
pub fn stack(name: &str, lie: bool, trusted_issuer: bool, sink: bool) -> Stack {
    let root = scratch(name);
    let sink_sock = root.join("s.sock");
    let sink = sink.then(|| start_sink(&root, &sink_sock));
    let ver_dir = root.join("ver");
    private(&ver_dir);
    let seed_file = ver_dir.join("seed");
    std::fs::write(&seed_file, hex(&SEED)).unwrap();
    std::fs::set_permissions(&seed_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let ver_sock = root.join("v.sock");
    let store = root.join("store");
    private(&store);
    let sock = root.join("c.sock");
    // The verifier learns every epoch's audit key from core's own socket and
    // checks the kernel's answer for who runs core (ADR 0032). No key file.
    let mut v = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-audit-verifier")
            .unwrap()
            .leak(),
    );
    v.args([
        "--serve",
        ver_sock.to_str().unwrap(),
        "--sink",
        sink_sock.to_str().unwrap(),
        "--seed-file",
        seed_file.to_str().unwrap(),
        "--key-id",
        &hex(&KEY_ID),
        "--core-socket",
        sock.to_str().unwrap(),
        "--core-uid",
        &me().to_string(),
    ]);
    let verifier = spawn_ready(v);

    let shipper = &*std::env::var("CARGO_BIN_EXE_ccsd-audit-shipper")
        .unwrap()
        .leak();
    let prog = root.join("ship.sh");
    let extra = if lie { " --test-lie" } else { "" };
    std::fs::write(&prog, format!("#!/bin/sh\nexec {shipper} \"$@\"{extra}\n")).unwrap();
    std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o700)).unwrap();
    let spec = root.join("ship.json");
    std::fs::write(
        &spec,
        format!(
            r#"{{"uid":{},"verifier_uid":{},"sink_socket":"{}","verifier_socket":"{}","poll_ms":100}}"#,
            me(),
            me(),
            sink_sock.display(),
            ver_sock.display()
        ),
    )
    .unwrap();
    let uid = me().to_string();
    let (seal, seal_flags) = seal_service(&root);
    let mut args: Vec<String> = vec![
        "--socket".into(),
        sock.display().to_string(),
        "--allow-uid".into(),
        uid.clone(),
        "--store".into(),
        store.display().to_string(),
        "--admin".into(),
        uid,
        "--audit-shipper".into(),
        spec.display().to_string(),
        "--audit-shipper-bin".into(),
        prog.display().to_string(),
    ];
    args.extend(seal_flags);
    if trusted_issuer {
        let issuer = ReceiptIssuer::from_seed(&SEED, KEY_ID).unwrap();
        args.push("--receipt-issuer-key".into());
        args.push(format!("{}:{}", hex(&KEY_ID), hex(&issuer.public_key())));
    }
    let log = Arc::new(Mutex::new(String::new()));
    let mut first = args.clone();
    first.push("--create-store".into());
    let ccsd = spawn_ccsd(&first, &log);
    Stack {
        root,
        sink_sock,
        sink,
        verifier,
        ccsd,
        seal,
        sock,
        journal: store.join("journal.log"),
        log,
        args,
    }
}

/// Starts `ccsd` and waits for it to listen. Its stderr goes to `log`.
fn spawn_ccsd(args: &[String], log: &Arc<Mutex<String>>) -> Child {
    let before = log.lock().unwrap().matches("listening on").count();
    let mut ccsd = Command::new(ccsd_bin())
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start ccsd");
    let mut reader = BufReader::new(ccsd.stderr.take().unwrap());
    let l2 = Arc::clone(log);
    std::thread::spawn(move || {
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            l2.lock().unwrap().push_str(&line);
            line.clear();
        }
    });
    let end = Instant::now() + Duration::from_secs(30);
    while log.lock().unwrap().matches("listening on").count() <= before {
        assert!(
            Instant::now() < end,
            "ccsd did not start: {}",
            log.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    ccsd
}

impl Stack {
    /// Stops `ccsd` with SIGTERM (its exact PID, so the supervised shipper is
    /// stopped with it) and starts it again on the same store. A new stream
    /// epoch begins.
    pub fn restart_core(&mut self) {
        self.stop_core();
        self.start_core();
    }

    /// Stops `ccsd` with SIGTERM and waits for it. Its journal is then free.
    pub fn stop_core(&mut self) {
        // SAFETY: SIGTERM to the exact pid of the child this test started.
        assert_eq!(
            unsafe { libc::kill(self.ccsd.id() as i32, libc::SIGTERM) },
            0
        );
        let _ = self.ccsd.wait();
        let _ = std::fs::remove_file(&self.sock);
    }

    /// Starts `ccsd` again on the same store, after [`Stack::stop_core`].
    pub fn start_core(&mut self) {
        let id = self
            .log()
            .split("with store id ")
            .nth(1)
            .and_then(|r| r.split_whitespace().next().map(str::to_string))
            .expect("the store id in ccsd's log");
        let mut args = self.args.clone();
        args.extend(["--store-id".to_string(), id]);
        self.ccsd = spawn_ccsd(&args, &self.log);
    }

    pub fn audit_key(&self) -> [u8; 65] {
        let mut key = None;
        replay_readonly(&self.journal, |e, _| {
            if let Event::Started { audit_key, .. } = e {
                key = Some(*audit_key);
            }
            Ok(())
        })
        .unwrap();
        key.expect("a start record")
    }

    pub fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id: [1; 16],
                message,
            },
        )
        .unwrap();
        read_frame(&mut s).unwrap().message
    }

    /// One session prepare, with no policy applied: refused `NoPolicy` (3), or
    /// `AuditDeadline` (22) once the deadline passed. Either way core makes
    /// one audit record. Returns the refusal code.
    pub fn prepare(&self) -> u16 {
        match self.call(Message::SessionPrepare {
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
            scopes: vec!["connect".into()],
            destination: None,
            delivery_mode: 0,
        }) {
            Message::RuntimeRefused { code, .. } => code,
            other => panic!("prepare: {other:?}"),
        }
    }

    /// (acknowledged, head, health, trust)
    pub fn status(&self) -> (u64, u64, u8, u8) {
        match self.call(Message::AuditStatusRequest) {
            Message::AuditStatus { status } => (
                status.acknowledged,
                status.head,
                status.health,
                status.trust,
            ),
            other => panic!("status: {other:?}"),
        }
    }

    pub fn stream(&self) -> StreamId {
        match self.call(Message::AuditPull { after: 0, max: 1 }) {
            Message::AuditBatch { batch } => StreamId {
                store_id: batch.store_id,
                incarnation: batch.incarnation,
                epoch: batch.epoch,
            },
            other => panic!("pull: {other:?}"),
        }
    }

    pub fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }

    /// The pid of shipper start number `n`, from ccsd's own log.
    pub fn shipper_pid(&self, n: u64) -> i32 {
        let want = format!("(start {n})");
        wait_for(&format!("shipper start {n}"), 600, || {
            self.log()
                .lines()
                .find(|l| l.contains("audit shipper: started pid") && l.contains(&want))
                .and_then(|l| l.split("started pid ").nth(1))
                .and_then(|r| r.split_whitespace().next())
                .and_then(|p| p.parse().ok())
        })
    }

    pub fn actions(&self) -> Vec<(u8, u16)> {
        let mut v = Vec::new();
        replay_readonly(&self.journal, |_, a| {
            if let Some(a) = a {
                let r = AuditRecord::decode(&a.bytes).unwrap();
                v.push((r.action, r.outcome));
            }
            Ok(())
        })
        .unwrap();
        v
    }

    /// Waits until core's acknowledged sequence has reached its head, and the
    /// head has stopped moving.
    pub fn caught_up(&self) -> (u64, u64) {
        wait_for("acknowledged == head", 600, || {
            let (a, h, ..) = self.status();
            (h > 0 && a == h).then_some((a, h))
        })
    }

    /// The retained sequences, read from the sink process.
    pub fn retained(&self) -> Vec<u64> {
        RemoteSink::new(&self.sink_sock)
            .sequences(self.stream())
            .unwrap()
    }
}
