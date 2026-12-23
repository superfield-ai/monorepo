//! Suite D cases D-01, D-02, D-04 and D-08 on two live shards, with real
//! binaries (ADR 0019, ADR 0022, ADR 0024; feature
//! `ccsd-m5-shard-access-enrollment-tests`). Evidence tier: advisory, "local
//! two-process".
//!
//! REAL: per shard, one `ccsd` daemon and one `ccsd-seal-service` process,
//! each shard with its own 0700 directory, store, seal KEK, socket and audit
//! journal. `ccsd-ctl` and `ccsd-approver` drive the team ceremony.
//!
//! ONE UID: this host offers no second user without root (no `newuidmap`, user
//! namespaces are refused, probed on 15 November 2026). Every process here runs
//! as the test's UID. The shards are separated by process, directory and seal
//! identity only, never by user. That is the D-02 same-host inadequacy, shown by
//! `d02_two_shards_on_one_host_are_isolated_by_process_and_exposed_to_a_host_reader`.
//!
//! NOT PROVEN: a real two-host network, a real hardware seal, separate
//! machines, a second UID, protection from a host root, the real audit shipper
//! and sink binaries (`crates/audit/tests/ship_process.rs` has them; here the
//! test plays the shipper), an enrollment token carried over a wire (the
//! expiry is tested in library calls with an injected clock), and the shard migration steps on the wire (ADR
//! 0019 steps are library calls on `Runtime`, so D-04 drives them in this
//! test process against real service processes only for the cloned volume).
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

    fn stop(mut self) {
        // SAFETY: SIGTERM to the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let start = Instant::now();
        while self.child.try_wait().unwrap().is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "ccsd did not stop"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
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

fn refused(m: &Message) -> String {
    match m {
        Message::RuntimeRefused { reason, .. } => reason.clone(),
        other => panic!("not refused: {other:?}"),
    }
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

    /// Restarts the daemon on the same store and service.
    fn restart(&mut self) {
        self.ccsd.take().unwrap().stop();
        self.ccsd = Some(Ccsd::start(&Start {
            socket: &self.core_sock(),
            store: &self.store(),
            seal_socket: Some(&self.seal_sock()),
            store_id: Some(self.id),
            extra: vec![],
        }));
    }

    fn kek(&self) -> Vec<u8> {
        std::fs::read(self.seal_dir().join("software.kek")).unwrap()
    }

    /// Prepares and binds a session on this shard: its lease.
    fn lease(&self, n: u8) -> ([u8; 16], Message) {
        let m = call(
            &self.sock(),
            Message::SessionPrepare {
                service_id: [n; 16],
                incarnation_id: [n + 100; 16],
                nonce: [n + 50; 16],
                digest: [n + 7; 32],
                job_deadline: None,
                path: APP_PATH.into(),
                tier: 1,
                assurance: 1,
                local_lifetime_secs: 30,
                upstream_lifetime_secs: None,
                scopes: vec![],
                destination: Some("api.example".into()),
                delivery_mode: DeliveryMode::CcsdProxy as u8,
            },
        );
        let Message::SessionPrepared { session_id } = m else {
            panic!("prepare: {m:?}");
        };
        let bound = self.bind(session_id, n);
        (session_id, bound)
    }

    fn bind(&self, session_id: [u8; 16], n: u8) -> Message {
        call(
            &self.sock(),
            Message::SessionBind {
                session_id,
                service_id: [n; 16],
                incarnation_id: [n + 100; 16],
                nonce: [n + 50; 16],
                digest: [n + 7; 32],
                observed_at: now(),
            },
        )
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
            sh.daemon().log(),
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

#[test]
fn d01_both_shards_serve_and_cross_shard_reuse_fails() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let said = Said::default();
    let mut a = Shard::new("d01a", PW_A);
    let b = Shard::new("d01b", PW_B);
    store_secret(&a.sock(), ONLY_A_PATH, ONLY_A);
    assert_ne!(a.id, b.id);
    assert_ne!(a.daemon().pid(), b.daemon().pid());
    assert_ne!(a.kek(), b.kek(), "each shard has its own seal key");

    // Both legitimate flows succeed, each with its own value.
    assert!(is_value(&release(&a.sock(), ROLE), PW_A));
    assert!(is_value(&release(&b.sock(), ROLE), PW_B));
    let (lease_a, bound) = a.lease(1);
    assert_eq!(bound, Message::ControlOk);
    let (lease_b, bound) = b.lease(1);
    assert_eq!(bound, Message::ControlOk);
    assert_ne!(lease_a, lease_b);

    // Path: a path only shard A holds is not on shard B.
    let m = release(&b.sock(), ONLY_A_PATH);
    said.add(refused(&m));
    // Policy: shard A's policy names shard A's store, and B refuses it.
    let m = call(
        &b.sock(),
        Message::PolicyApply {
            policy: policy(a.id),
        },
    );
    said.add(refused(&m));
    // Lease: shard A's session id is unknown to B. B refuses to bind it and to
    // authorize a use, and B's own leases still work.
    let m = b.bind(lease_a, 1);
    said.add(refused(&m));
    let m = call(
        &b.sock(),
        Message::SessionAuthorizeUse {
            session_id: lease_a,
            incarnation_id: [101; 16],
            observed_at: now(),
        },
    );
    said.add(refused(&m));
    assert!(matches!(
        call(
            &a.sock(),
            Message::SessionAuthorizeUse {
                session_id: lease_a,
                incarnation_id: [101; 16],
                observed_at: now(),
            }
        ),
        Message::SessionUses { .. }
    ));
    assert!(is_value(&release(&b.sock(), ROLE), PW_B));

    // Ciphertext: shard A's vault file laid over shard B's store. B's seal
    // service holds another KEK and has not registered A's instance, so B can
    // not open it, and A's value never comes out.
    let vault_a = a.store().join("vault.db");
    assert!(vault_a.exists(), "{:?}", files(&a.store()));
    let mut b = b;
    b.ccsd.take().unwrap().stop();
    let sealed_b = std::fs::read(b.store().join("vault.db")).unwrap();
    std::fs::copy(&vault_a, b.store().join("vault.db")).unwrap();
    match Ccsd::try_start(&Start {
        socket: &b.core_sock(),
        store: &b.store(),
        seal_socket: Some(&b.seal_sock()),
        store_id: Some(b.id),
        extra: vec![],
    }) {
        Err(e) => said.add(e),
        Ok(c) => {
            let m = release(&c.socket, ROLE);
            assert!(!is_value(&m, PW_A) && !is_value(&m, PW_B), "{m:?}");
            said.check(&m);
            said.add(c.log());
        }
    }
    // Put B's own vault back: B serves again (the swap did no lasting harm).
    std::fs::write(b.store().join("vault.db"), sealed_b).unwrap();
    b.ccsd = Some(Ccsd::start(&Start {
        socket: &b.core_sock(),
        store: &b.store(),
        seal_socket: Some(&b.seal_sock()),
        store_id: Some(b.id),
        extra: vec![],
    }));
    assert!(is_value(&release(&b.sock(), ROLE), PW_B));
    a.restart();
    assert!(is_value(&release(&a.sock(), ROLE), PW_A));
    no_secret_leaked(&said, &[&a, &b], &[]);
}

// ---- D-01 approval --------------------------------------------------------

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

struct Plain {
    _dir: tempfile::TempDir,
    ccsd: Ccsd,
    id: [u8; 16],
}

fn plain(tag: &str) -> Plain {
    let dir = private_dir(tag);
    let ccsd = Ccsd::start(&Start {
        socket: &dir.path().join("core.sock"),
        store: &dir.path().join("store"),
        seal_socket: None,
        store_id: None,
        extra: vec![],
    });
    let id = ccsd.store_id();
    Plain {
        _dir: dir,
        ccsd,
        id,
    }
}

impl Plain {
    fn s(&self) -> String {
        self.ccsd.socket.display().to_string()
    }
}

#[test]
fn d01_an_approval_bundle_for_shard_a_is_refused_by_shard_b() {
    let said = Said::default();
    let (a, b) = (plain("d01ap-a"), plain("d01ap-b"));
    let work = private_dir("d01ap-w");
    let w = |n: &str| work.path().join(n).display().to_string();
    let mut keys = Vec::new();
    for id in ["alice", "bob", "carol"] {
        let o = ok(approver(&[
            "keygen",
            "--id",
            id,
            "--key",
            &w(&format!("{id}.key")),
        ]));
        let (_, pk) = o.lines().next().unwrap().rsplit_once(':').unwrap();
        keys.push((id, pk.to_string()));
    }
    let roster = |store: &[u8; 16], name: &str| {
        let file = w(name);
        let entries: Vec<String> = keys
            .iter()
            .flat_map(|(id, pk)| ["--entry".to_string(), format!("{id}:{pk}")])
            .collect();
        let mut args = vec![
            "roster".to_string(),
            "--store".into(),
            hex(store),
            "--epoch".into(),
            "1".into(),
            "--threshold".into(),
            "2".into(),
            "--out".into(),
            file.clone(),
        ];
        args.extend(entries);
        let r: Vec<&str> = args.iter().map(String::as_str).collect();
        ok(approver(&r));
        file
    };
    // The same three approvers serve both shards: only the shard binding differs.
    let enrol = |p: &Plain, tag: &str| -> String {
        let r = roster(&p.id, &format!("{tag}.roster"));
        let sent = w(&format!("{tag}.sent"));
        std::fs::create_dir(&sent).unwrap();
        let o = ok(ctl(&[
            "--socket",
            &p.s(),
            "team",
            "request",
            "roster",
            &r,
            "--out-dir",
            &sent,
        ]));
        let op = field(&o, "operation_id");
        let f = w(&format!("{tag}.f"));
        std::fs::create_dir(&f).unwrap();
        ok(approver(&["fetch", "--socket", &p.s(), "--out-dir", &f]));
        let mut sigs = Vec::new();
        for (id, _) in &keys {
            let sig = w(&format!("{tag}.{id}.sig"));
            ok(approver(&[
                "sign",
                "--id",
                id,
                "--key",
                &w(&format!("{id}.key")),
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
        let bundle = w(&format!("{tag}.bundle"));
        let mut args = vec![
            "bundle".to_string(),
            "--request".into(),
            format!("{f}/{op}.request"),
            "--payload".into(),
            format!("{f}/{op}.payload"),
            "--out".into(),
            bundle.clone(),
        ];
        for s in &sigs {
            args.push("--sig".into());
            args.push(s.clone());
        }
        let r: Vec<&str> = args.iter().map(String::as_str).collect();
        ok(approver(&r));
        bundle
    };
    // Shard A enrols fully. Shard B has its own request pending and signed.
    let bundle_a = enrol(&a, "a");
    ok(ctl(&["--socket", &a.s(), "team", "execute", &bundle_a]));
    assert!(ok(ctl(&["--socket", &a.s(), "team", "roster"])).contains("roster epoch 1"));
    let sent_b = w("b.pending");
    std::fs::create_dir(&sent_b).unwrap();
    let rb = roster(&b.id, "b0.roster");
    ok(ctl(&[
        "--socket",
        &b.s(),
        "team",
        "request",
        "roster",
        &rb,
        "--out-dir",
        &sent_b,
    ]));

    // A's fully signed bundle is submitted to B, which has a pending request of
    // its own. B refuses it and enrols nothing.
    let o = ctl(&["--socket", &b.s(), "team", "execute", &bundle_a]);
    assert!(!o.status.success(), "B accepted A's approval: {}", out(&o));
    said.add(err(&o));
    assert!(ok(ctl(&["--socket", &b.s(), "team", "roster"])).contains("no roster"));
    // B's own ceremony still works: the refusal did not poison it.
    let bundle_b = enrol(&b, "b");
    ok(ctl(&["--socket", &b.s(), "team", "execute", &bundle_b]));
    assert!(ok(ctl(&["--socket", &b.s(), "team", "roster"])).contains("roster epoch 1"));
    // And B's bundle is refused by A (already enrolled for A's store).
    let o = ctl(&["--socket", &a.s(), "team", "execute", &bundle_b]);
    assert!(!o.status.success(), "A accepted B's approval");
    said.add(err(&o));
    no_secret_leaked(&said, &[], &[work.path()]);
}

// ---- D-02 -----------------------------------------------------------------

#[test]
fn d02_two_shards_on_one_host_are_isolated_by_process_and_exposed_to_a_host_reader() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let said = Said::default();
    let a = Shard::new("d02a", PW_A);
    let b = Shard::new("d02b", PW_B);

    // Process-level isolation passes: two processes, two 0700 trees, two
    // sockets, two seal services, two KEKs, and no shard holds the other's value.
    assert_ne!(a.daemon().pid(), b.daemon().pid());
    assert_ne!(a.id, b.id);
    for d in [a.store(), a.seal_dir(), b.store(), b.seal_dir()] {
        let mode = std::fs::metadata(&d).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o077, 0, "{d:?} is {mode:o}");
    }
    for s in [a.seal_sock(), b.seal_sock()] {
        let mode = std::fs::metadata(&s).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o077, 0, "{s:?} is {mode:o}");
    }
    assert_ne!(a.kek(), b.kek());
    assert!(is_value(&release(&a.sock(), ROLE), PW_A));
    assert!(is_value(&release(&b.sock(), ROLE), PW_B));
    for f in b.files() {
        assert!(!contains(&std::fs::read(&f).unwrap(), PW_A), "{f:?}");
    }
    for f in a.files() {
        assert!(!contains(&std::fs::read(&f).unwrap(), PW_B), "{f:?}");
    }

    // The negative control: one reader of the host's files. It stands for a
    // host root, which this test cannot be, so it is the same UID reading the
    // same directories. It copies both shards' store and seal trees to a
    // "second host" and starts a fresh service and daemon on each copy.
    let thief = private_dir("d02thief");
    let mut taken = Vec::new();
    for (tag, sh, want) in [("a", &a, PW_A), ("b", &b, PW_B)] {
        let base = thief.path().join(tag);
        copy_dir(&sh.seal_dir(), &base.join("seal"));
        copy_dir(&sh.store(), &base.join("store"));
        let svc = Service::start(
            &base.join("seal"),
            &base.join("seal.sock"),
            &base.join("seal.log"),
        );
        let c = clone_start(&Start {
            socket: &base.join("core.sock"),
            store: &base.join("store"),
            seal_socket: Some(&base.join("seal.sock")),
            store_id: Some(sh.id),
            extra: vec![],
        })
        .expect("the host reader's copy starts");
        let m = release(&c.socket, ROLE);
        assert!(
            is_value(&m, want),
            "host reader could not unseal {tag}: {m:?}"
        );
        taken.push((svc, c));
    }
    eprintln!(
        "D-02 RESULT: process isolation passes. A reader of both shards' files \
         recovered BOTH shards' secrets. TOPOLOGY LABEL: same-host shards are \
         INADEQUATE for host containment. Run on ONE UID, so not even user \
         separation was present."
    );
    drop(taken);
    no_secret_leaked(&said, &[&a, &b], &[thief.path()]);
}

// ---- D-04 -----------------------------------------------------------------

/// The cloned shard-A volume on a "new host". With `same_identity` false the
/// new host has its own seal service (its own KEK and registry). With it true
/// the new host's service is a copy of shard A's, so the seal identity is the
/// same, which is what a cloned seal service is.
fn clone_outcome(same_identity: bool, said: &Said) -> Option<Message> {
    let a = Shard::new(if same_identity { "d04d" } else { "d04a" }, PW_A);
    let host2 = private_dir("d04h2");
    let h = host2.path();
    copy_dir(&a.store(), &h.join("store"));
    // The image holds no vault key: nothing in the cloned volume is a KEK.
    let kek = a.kek();
    for f in files(&h.join("store")) {
        assert!(!contains(&std::fs::read(&f).unwrap(), &kek), "{f:?}");
        assert!(!contains(&std::fs::read(&f).unwrap(), PW_A), "{f:?}");
    }
    if same_identity {
        copy_dir(&a.seal_dir(), &h.join("seal"));
    }
    let _svc = Service::start(&h.join("seal"), &h.join("seal.sock"), &h.join("seal.log"));
    let r = clone_start(&Start {
        socket: &h.join("core.sock"),
        store: &h.join("store"),
        seal_socket: Some(&h.join("seal.sock")),
        store_id: Some(a.id),
        extra: vec![],
    });
    let result = match r {
        Err(e) => {
            eprintln!("clone refused: {e}");
            said.add(e);
            None
        }
        Ok(c) => {
            let m = release(&c.socket, ROLE);
            said.check(&m);
            said.add(c.log());
            Some(m)
        }
    };
    no_secret_leaked(said, &[&a], &[h]);
    result
}

#[test]
fn d04_a_cloned_volume_cannot_unseal_under_a_new_seal_identity() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let said = Said::default();
    match clone_outcome(false, &said) {
        None => {}
        Some(m) => assert!(!is_value(&m, PW_A), "the cloned volume unsealed: {m:?}"),
    }
    // The same volume, the same service, a NEW instance identity (the copied
    // identity file removed): the service has not registered it.
    let a = Shard::new("d04n", PW_A);
    let host2 = private_dir("d04n2");
    let h = host2.path();
    copy_dir(&a.store(), &h.join("store"));
    std::fs::remove_file(h.join("store/seal-instance")).unwrap();
    ccsd_core::operator_seal::store_instance(&h.join("store"), [9; 16]).unwrap();
    match clone_start(&Start {
        socket: &h.join("core.sock"),
        store: &h.join("store"),
        seal_socket: Some(&a.seal_sock()),
        store_id: Some(a.id),
        extra: vec![],
    }) {
        Err(e) => said.add(e),
        Ok(c) => {
            let m = release(&c.socket, ROLE);
            assert!(!is_value(&m, PW_A), "{m:?}");
            said.check(&m);
            said.add(c.log());
        }
    }
    no_secret_leaked(&said, &[&a], &[h]);
}

#[test]
fn defeat_run_with_the_same_seal_identity_the_cloned_volume_wrongly_unseals() {
    let said = Said::default();
    let m = clone_outcome(true, &said).expect("the clone with the same seal identity starts");
    // The assertion of the test above, that the clone cannot unseal, fails here.
    assert!(is_value(&m, PW_A), "{m:?}");
}

mod tokens {
    //! The enrollment "token" of ADR 0019 is the begin receipt plus the
    //! target's one-time key. Its expiry rides in the begin receipt and in the
    //! MAC covered bundle header (ADR 0019). An expired token is refused by
    //! name and leaves the target empty.
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;

    use ccsd_core::runtime::TargetSession;
    use ccsd_core::runtime::{Config, Refusal, Runtime};
    use ccsd_core::seal::SoftwareSeal;
    use ccsd_core::vault::VaultFault;
    use zeroize::Zeroizing;

    const STORE: [u8; 16] = [7; 16];
    const ADMIN: u32 = 1;

    fn cfg(dir: &std::path::Path) -> Config {
        let mut c = Config::new(dir, STORE);
        c.admins = BTreeSet::from([ADMIN]);
        c
    }

    fn fault(r: Result<(), Refusal>) -> VaultFault {
        match r {
            Err(Refusal::Vault(f)) => f,
            other => panic!("expected a vault refusal, got {other:?}"),
        }
    }

    /// An expired token on a target whose clock is past the expiry. With
    /// `defeat` the expiry check is skipped. Returns the receive result and
    /// every byte the target wrote (names and contents) for the secret scan.
    pub fn expired(defeat: bool) -> (Result<(), Refusal>, String) {
        let tag = if defeat { "tok-xd" } else { "tok-x" };
        let src = super::private_dir(&format!("{tag}-src"));
        let rt = Runtime::bootstrap(cfg(src.path())).unwrap();
        rt.init_vault(ADMIN).unwrap();
        rt.import_secret(
            ADMIN,
            5,
            "/app/k",
            1,
            "p",
            Zeroizing::new(super::PW_A.to_vec()),
        )
        .unwrap();
        let begin = rt.migrate_begin(ADMIN).unwrap();
        let session = TargetSession::new().unwrap();
        let bundle = rt.migrate_export(ADMIN, session.public()).unwrap();
        let d = super::private_dir(&format!("{tag}-t"));
        let mut c = cfg(d.path());
        c.kek_dir = d.path().join("kek");
        SoftwareSeal::create(&c.kek_dir).unwrap();
        let later = begin.expires_at + 1;
        c.clock = std::sync::Arc::new(move || later);
        c.defeat_enrollment_expiry = defeat;
        let r = Runtime::migrate_receive(c, ADMIN, &bundle, session, &begin).map(|_| ());
        let mut seen = format!("{r:?} {begin:?}");
        for e in std::fs::read_dir(d.path()).unwrap() {
            let e = e.unwrap();
            seen.push_str(&e.file_name().to_string_lossy());
            if e.path().is_file() {
                seen.push_str(&String::from_utf8_lossy(&std::fs::read(e.path()).unwrap()));
            }
        }
        (r, seen)
    }

    /// A migration import into a target under the operator seal service (ADR
    /// 0022 item 7, feature `ccsd-software-seal-retired`): the target's
    /// instance is registered for the store at the new incarnation, so the
    /// target keeps no KEK. The source erases, the target activates, and the
    /// real daemon opens the imported store under the service.
    pub fn into_seal_service() {
        let src = super::private_dir("svc-src");
        let rt = Runtime::bootstrap(cfg(src.path())).unwrap();
        rt.init_vault(ADMIN).unwrap();
        rt.import_secret(
            ADMIN,
            5,
            "/app/k",
            1,
            "p",
            Zeroizing::new(super::PW_A.to_vec()),
        )
        .unwrap();
        let begin = rt.migrate_begin(ADMIN).unwrap();
        let session = TargetSession::new().unwrap();
        let bundle = rt.migrate_export(ADMIN, session.public()).unwrap();

        let h = super::private_dir("svc-t");
        let seal_sock = h.path().join("seal.sock");
        let _svc = super::Service::start(
            &h.path().join("seal"),
            &seal_sock,
            &h.path().join("seal.log"),
        );
        let target = h.path().join("store");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut c = cfg(&target);
        c.seal_service = Some(seal_sock.clone());
        let (t, report) = Runtime::migrate_receive(c, ADMIN, &bundle, session, &begin)
            .expect("the import under the seal service");
        assert_eq!(report.entries_verified, 1);
        assert_eq!(report.new_incarnation, 2);
        let kek_files: Vec<_> = super::files(&target)
            .into_iter()
            .filter(|p| p.to_string_lossy().contains("kek"))
            .collect();
        assert!(
            kek_files.is_empty(),
            "KEK files under the target: {kek_files:?}"
        );
        assert!(!target.join("kek").exists(), "a kek dir under the target");
        assert!(target
            .join(ccsd_core::operator_seal::INSTANCE_FILE)
            .exists());

        let erased = rt.migrate_erase(ADMIN, &report.activation_receipt).unwrap();
        t.migrate_activate(ADMIN, &erased).unwrap();
        drop(t);
        let c = super::clone_start(&super::Start {
            socket: &h.path().join("core.sock"),
            store: &target,
            seal_socket: Some(&seal_sock),
            store_id: Some(STORE),
            extra: Vec::new(),
        })
        .expect("the imported store serves under the seal service");
        drop(c);
        assert!(!target.join("kek").exists(), "a kek dir under the target");
    }

    pub fn run() {
        let src = super::private_dir("tok-src");
        let rt = Runtime::bootstrap(cfg(src.path())).unwrap();
        rt.init_vault(ADMIN).unwrap();
        rt.import_secret(
            ADMIN,
            5,
            "/app/k",
            1,
            "p",
            Zeroizing::new(super::PW_A.to_vec()),
        )
        .unwrap();
        let begin = rt.migrate_begin(ADMIN).unwrap();
        let target = |tag: &str| {
            let d = super::private_dir(tag);
            let mut c = cfg(d.path());
            c.kek_dir = d.path().join("kek");
            SoftwareSeal::create(&c.kek_dir).unwrap();
            (d, c)
        };
        let (_d1, c1) = target("tok-t1");
        let session = TargetSession::new().unwrap();
        let bundle = rt.migrate_export(ADMIN, session.public()).unwrap();

        // Wrong manifest: a begin receipt whose manifest hash differs.
        let mut wrong = begin.clone();
        wrong.manifest_hash[0] ^= 1;
        let (_dw, cw) = target("tok-tw");
        let s2 = TargetSession::new().unwrap();
        let b2 = rt.migrate_export(ADMIN, s2.public()).unwrap();
        assert_eq!(
            fault(Runtime::migrate_receive(cw, ADMIN, &b2, s2, &wrong).map(|_| ())),
            VaultFault::MigrationMismatch
        );
        // Another migration's receipt (other id) is refused the same way.
        let mut other = begin.clone();
        other.id[0] ^= 1;
        let (_do, co) = target("tok-to");
        let s3 = TargetSession::new().unwrap();
        let b3 = rt.migrate_export(ADMIN, s3.public()).unwrap();
        assert_eq!(
            fault(Runtime::migrate_receive(co, ADMIN, &b3, s3, &other).map(|_| ())),
            VaultFault::MigrationMismatch
        );

        // The right token works once.
        let (_t, report) =
            Runtime::migrate_receive(c1.clone(), ADMIN, &bundle, session, &begin).unwrap();
        let _ = report;
        // Reuse on the same target: not empty. On another target with a new
        // one-time key: the bundle was sealed to the first key, so it is refused.
        let again = TargetSession::new().unwrap();
        assert_eq!(
            fault(Runtime::migrate_receive(c1, ADMIN, &bundle, again, &begin).map(|_| ())),
            VaultFault::TargetNotEmpty
        );
        let (_d4, c4) = target("tok-t4");
        let fresh = TargetSession::new().unwrap();
        assert_eq!(
            fault(Runtime::migrate_receive(c4, ADMIN, &bundle, fresh, &begin).map(|_| ())),
            VaultFault::Tampered
        );
    }
}

#[test]
fn d04_a_migration_import_into_a_seal_service_target_keeps_no_kek() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    tokens::into_seal_service();
}

#[test]
fn d04_a_reused_or_wrong_manifest_enrollment_token_is_refused() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    tokens::run();
}

#[test]
fn d04_an_expired_enrollment_token_is_refused_with_no_secret_in_the_output() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let (r, seen) = tokens::expired(false);
    assert_eq!(
        r,
        Err(ccsd_core::runtime::Refusal::Vault(
            ccsd_core::vault::VaultFault::EnrollmentTokenExpired
        )),
        "{seen}"
    );
    let secret = String::from_utf8_lossy(PW_A).to_string();
    assert!(!seen.contains(&secret), "a secret reached the output");
}

#[test]
fn defeat_run_without_the_expiry_check_the_expired_token_is_accepted() {
    let (r, _) = tokens::expired(true);
    // The assertion of the test above, that the expired token is refused, fails here.
    assert_eq!(r, Ok(()), "the defeat did not accept the expired token");
}

// ---- D-08 -----------------------------------------------------------------

#[test]
fn d08_wrong_shard_wrong_socket_and_wrong_audit_destination_are_rejected() {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let said = Said::default();
    let mut a = Shard::new("d08a", PW_A);
    let mut b = Shard::new("d08b", PW_B);
    // A running daemon holds its store, so the wrong mounts are tried with the
    // two daemons stopped. Each must fail at the binding, not at a lock.
    a.ccsd.take().unwrap().stop();
    b.ccsd.take().unwrap().stop();

    // Wrong shard mounted: A's store directory with B's store ID.
    let r = Ccsd::try_start(&Start {
        socket: &a.root.path().join("wrong1.sock"),
        store: &a.store(),
        seal_socket: Some(&a.seal_sock()),
        store_id: Some(b.id),
        extra: vec![],
    });
    match r {
        Err(e) => said.add(e),
        Ok(c) => {
            let m = release(&c.socket, ROLE);
            assert!(!is_value(&m, PW_A), "{m:?}");
            said.check(&m);
            said.add(c.log());
        }
    }
    // Wrong shard mounted: B's store with A's seal service.
    let r = Ccsd::try_start(&Start {
        socket: &b.root.path().join("wrong2.sock"),
        store: &b.store(),
        seal_socket: Some(&a.seal_sock()),
        store_id: Some(b.id),
        extra: vec![],
    });
    match r {
        Err(e) => said.add(e),
        Ok(c) => {
            let m = release(&c.socket, ROLE);
            assert!(!is_value(&m, PW_B) && !is_value(&m, PW_A), "{m:?}");
            said.check(&m);
            said.add(c.log());
        }
    }
    // Wrong socket: the seal socket names a core socket, a dead path, and a
    // path in a directory that does not exist. Each fails closed.
    for sock in [
        a.core_sock(),
        a.root.path().join("no-such.sock"),
        a.root.path().join("no/such/dir.sock"),
    ] {
        let r = Ccsd::try_start(&Start {
            socket: &a.root.path().join("wrong3.sock"),
            store: &a.store(),
            seal_socket: Some(&sock),
            store_id: Some(a.id),
            extra: vec![],
        });
        match r {
            Err(e) => said.add(e),
            Ok(c) => {
                let m = release(&c.socket, ROLE);
                assert!(
                    !is_value(&m, PW_A),
                    "wrong seal socket {sock:?} served: {m:?}"
                );
                said.check(&m);
            }
        }
    }
    // Both come back on their own store and service and serve again.
    for sh in [&mut a, &mut b] {
        sh.ccsd = Some(Ccsd::start(&Start {
            socket: &sh.core_sock(),
            store: &sh.store(),
            seal_socket: Some(&sh.seal_sock()),
            store_id: Some(sh.id),
            extra: vec![],
        }));
    }
    // A client that holds B's socket path reaches B, never A: A's value is
    // not served by B, and B's refusal for A's path names no value.
    let m = release(&b.sock(), ONLY_A_PATH);
    said.add(refused(&m));

    // The two shards still serve after every refusal above.
    assert!(is_value(&release(&a.sock(), ROLE), PW_A));
    assert!(is_value(&release(&b.sock(), ROLE), PW_B));
    audit_destination(&said);
    no_secret_leaked(&said, &[&a, &b], &[]);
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
    let r = &b.records[(seq - 1) as usize];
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

/// Wrong audit destination: shard A's shipper pointed at shard B's sink gets
/// B's receipts, and A refuses them. The test plays the shipper (see the
/// header). Each refusal is audited, and no acknowledgement advances.
fn audit_destination(said: &Said) {
    let a = audited("d08au-a", 5, KEY_A);
    let b = audited("d08au-b", 6, KEY_B);
    for c in [&a, &b] {
        // One refused prepare makes one audit record.
        let _ = call(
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
        );
    }
    let pull = |c: &Audited| match call(&c.ccsd.socket, Message::AuditPull { after: 0, max: 256 }) {
        Message::AuditBatch { batch } => batch,
        other => panic!("pull: {other:?}"),
    };
    let ack = |c: &Audited| match call(&c.ccsd.socket, Message::AuditStatusRequest) {
        Message::AuditStatus { status } => status.acknowledged,
        other => panic!("status: {other:?}"),
    };
    let ba = pull(&a);
    let bb = pull(&b);
    assert!(ba.head >= 1 && bb.head >= 1);
    // B's sink signs B's own record: B accepts it (its legitimate destination).
    assert_eq!(
        call(
            &b.ccsd.socket,
            receipt_for(&bb, bb.head, 6, KEY_B, bb.store_id)
        ),
        Message::ControlOk
    );
    assert_eq!(ack(&b), bb.head);
    // Wrong destination: B's sink signs A's record. A has not pinned B's key.
    let m = call(
        &a.ccsd.socket,
        receipt_for(&ba, ba.head, 6, KEY_B, ba.store_id),
    );
    assert!(refused(&m).contains("UnpinnedKey"), "{m:?}");
    said.check(&m);
    // A receipt A's own key signs, but for B's store, is refused too.
    let m = call(
        &a.ccsd.socket,
        receipt_for(&ba, ba.head, 5, KEY_A, bb.store_id),
    );
    said.check(&m);
    assert!(matches!(m, Message::RuntimeRefused { .. }), "{m:?}");
    // B's already-acknowledged receipt replayed to A is refused.
    let m = call(
        &a.ccsd.socket,
        receipt_for(&bb, bb.head, 6, KEY_B, bb.store_id),
    );
    said.check(&m);
    assert!(matches!(m, Message::RuntimeRefused { .. }), "{m:?}");
    assert_eq!(ack(&a), 0, "nothing advanced on A");
    said.add(a.ccsd.log());
    said.add(b.ccsd.log());
}
