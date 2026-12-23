//! `ccsd-ctl secret sync` and `secret retire` between two stores, against the
//! shipped `ccsd` and `ccsd-ctl` binaries (ADR 0041, feature
//! `ccsd-secret-sync-between-stores`). Development mode, the software seal.
//!
//! Each store is its own 0700 temporary directory served by its own `ccsd`
//! process. The commands are child processes with an empty environment. Every
//! value is random and starts with [`MARKER`]: each `ccsd-ctl` output is
//! scanned for it, and no failure message shows a value.
//!
//! What a test reads beside the wire: the plaintext manifest of `vault.db`
//! (store ID, incarnation, counter, entry states and the provenance table),
//! and the journal's audit records through `journal::replay_readonly`.
//!
//! Lower caps: the capacity tests start a daemon with the test-only
//! environment knobs of feature `test-sync-knobs`. They stand in for the real
//! caps (vault `MAX_ENTRIES` 4096, 1024 entries and 32 MiB per run), which
//! `secret_sync_tests::the_target_refuses_an_import_past_the_vault_cap` and
//! `secret_sync_tests::the_source_refuses_a_set_over_the_entry_cap_before_any_frame`
//! cover at the shipped constants.
//!
//! Honest scope: ONE UID, one host. The "ssh-forwarded" target socket is a
//! local Unix socket, and a relay in this process stands in for the tunnel
//! where a test reads the bytes on the wire. A restore runs `ccsd-ctl restore`
//! with `--development-reset --development-unfenced` and no checkpoint store.
//! A fenced source is covered in `secret_sync_tests`
//! (`a_fenced_source_refuses_an_export`), because a fenced daemon needs the
//! fencing roster and seal service of `ctl_restore_fencing_process.rs`.
//!
//! Tier 1 `ccsd-password-hash` entries (ADR 0041, amended 15 December 2026)
//! are covered in the child module `hash_entries`, in
//! `secret_sync_process/hash_entries.rs`.
//!
//! Waits: every wait polls a condition with a bound (`support::LISTEN_WAIT`
//! for a daemon start). No test sleeps for a set time to let a step finish.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED};
use ccsd_core::runtime::{secret_name_digest, sync_key_hash};
use ccsd_protocol::sync_wire::{
    SyncEntryWire, SyncExportWire, SyncImportWire, SyncOfferRequestWire, SyncOfferWire,
    SYNC_EXPORT_LIST, SYNC_EXPORT_RUN, SYNC_OFFER_NEW,
};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use sha2::{Digest, Sha256};
use support::LISTEN_WAIT;

/// Every planted value starts with this.
const MARKER: &[u8] = b"SYNTHVAL";
const PREFIX: &str = "/x/staging";
/// A UID that is not this test's UID, and never a real login.
const OTHER: u32 = 4242;

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn mkdir_private(p: &Path) {
    std::fs::create_dir_all(p).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// A fresh random value: [`MARKER`], a tag and 16 random bytes in hex.
fn value(tag: &str) -> Vec<u8> {
    let mut r = [0u8; 16];
    getrandom::fill(&mut r).unwrap();
    format!("SYNTHVAL-{tag}-{}", hex(&r)).into_bytes()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

fn holds_marker(bytes: &[u8]) -> bool {
    contains(bytes, MARKER)
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

// ---- the ccsd processes -------------------------------------------------------

/// One store and the `ccsd` that serves it. The daemon's output of every run
/// is kept in `log`.
struct Node {
    dir: tempfile::TempDir,
    store: PathBuf,
    socket: PathBuf,
    id: String,
    env: Vec<(String, String)>,
    log: Arc<Mutex<Vec<u8>>>,
    child: Option<Child>,
}

fn collect(mut from: impl Read + Send + 'static, into: Arc<Mutex<Vec<u8>>>) {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match from.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => into.lock().unwrap().extend_from_slice(&chunk[..n]),
            }
        }
    });
}

/// A Development policy that lets this UID release every path under `/x` and
/// `/y` through the socket, and the Argon2id hash of a Tier 1 password under
/// `/x` (ADR 0012), which `hash_entries` reads.
fn policy_json(store_id: &str, epoch: u64) -> String {
    format!(
        r#"{{"store_id":"{store_id}","policy_epoch":{epoch},"roster_epoch":1,"rules":[
{{"id":"sync-release","kind":"allow","actions":["release"],"uids":[{0}],"paths":["/x/**","/y/**"],
"tiers":[0],"delivery_modes":["socket-release"]}},
{{"id":"sync-hash","kind":"allow","actions":["release"],"uids":[{0}],"paths":["/x/**"],
"tiers":[1],"delivery_modes":["argon2id-hash"]}}]}}"#,
        me()
    )
}

impl Node {
    /// A new store with a policy and a vault, served.
    fn new() -> Node {
        Node::with_env(&[])
    }

    fn with_env(env: &[(&str, &str)]) -> Node {
        let dir = private_dir();
        let store = dir.path().join("s");
        let socket = dir.path().join("core.sock");
        let mut n = Node {
            store,
            socket,
            id: String::new(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            log: Arc::default(),
            child: None,
            dir,
        };
        n.start();
        n.apply_policy(1);
        assert_eq!(call(&n.socket, Message::VaultInit), Message::ControlOk);
        n
    }

    /// Starts `ccsd`: on a new store when `id` is empty, else on that store.
    fn start(&mut self) {
        assert!(self.child.is_none(), "already running");
        let from = self.log.lock().unwrap().len();
        let me = me().to_string();
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(&self.socket)
            .args(["--allow-uid", &me, "--admin", &me, "--responder", &me])
            .args(["--test-software-seal", "--store"])
            .arg(&self.store);
        if self.id.is_empty() {
            cmd.arg("--create-store");
        } else {
            cmd.args(["--store-id", &self.id]);
        }
        let mut child = cmd
            .env_clear()
            .envs(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start ccsd");
        collect(child.stdout.take().unwrap(), Arc::clone(&self.log));
        collect(child.stderr.take().unwrap(), Arc::clone(&self.log));
        let deadline = Instant::now() + LISTEN_WAIT;
        loop {
            let out = text(&self.log.lock().unwrap()[from..]);
            if out.contains("listening on") {
                if self.id.is_empty() {
                    let line = out
                        .lines()
                        .find(|l| l.contains("created store"))
                        .expect("a created store line");
                    self.id = line.rsplit(' ').next().unwrap().to_string();
                }
                break;
            }
            if let Some(st) = child.try_wait().unwrap() {
                panic!("ccsd exited {st} before it listened: {out}");
            }
            assert!(Instant::now() < deadline, "ccsd did not start: {out}");
            std::thread::sleep(Duration::from_millis(20));
        }
        self.child = Some(child);
    }

    /// SIGTERM, and waits for the exit.
    fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + LISTEN_WAIT;
        while child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "ccsd did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// SIGKILL: no clean-shutdown marker, as in a power loss.
    fn power_loss(&mut self) {
        let mut child = self.child.take().expect("running");
        child.kill().unwrap();
        child.wait().unwrap();
        let _ = std::fs::remove_file(&self.socket);
    }

    fn restart(&mut self) {
        self.stop();
        self.start();
    }

    fn sock(&self) -> &str {
        self.socket.to_str().unwrap()
    }

    fn apply_policy(&self, epoch: u64) {
        let file = self.dir.path().join("policy.json");
        std::fs::write(&file, policy_json(&self.id, epoch)).unwrap();
        let o = ctl(
            &[
                "--socket",
                self.sock(),
                "policy",
                "apply",
                file.to_str().unwrap(),
            ],
            b"",
        );
        assert!(o.status.success(), "policy apply: {}", text(&o.stderr));
    }

    /// The daemon output so far. Read it only after the values in it were
    /// checked, or to scan it.
    fn log(&self) -> Vec<u8> {
        self.log.lock().unwrap().clone()
    }

    fn manifest(&self) -> Manifest {
        Manifest::read(&self.store.join("vault.db"))
    }

    fn counter(&self) -> u64 {
        self.manifest().counter
    }

    fn records(&self) -> Vec<AuditRecord> {
        records(&self.store)
    }

    /// `secret store` of `v` for `owner`.
    fn store_secret(&self, path: &str, v: &[u8], owner: u32) {
        let o = self.try_store(path, v, owner);
        assert!(
            o.status.success(),
            "secret store {path}: {}",
            text(&o.stderr)
        );
    }

    fn try_store(&self, path: &str, v: &[u8], owner: u32) -> Output {
        let owner = owner.to_string();
        ctl(
            &[
                "--socket",
                self.sock(),
                "secret",
                "store",
                "--path",
                path,
                "--owner-uid",
                &owner,
            ],
            v,
        )
    }

    fn retire(&self, path: &str) {
        let o = ctl(
            &["--socket", self.sock(), "secret", "retire", "--path", path],
            b"",
        );
        assert!(
            o.status.success(),
            "secret retire {path}: {}",
            text(&o.stderr)
        );
        assert!(text(&o.stdout).starts_with(&format!("retired {path} version ")));
    }

    /// `SecretRelease` of `path` as this UID: the value, or the refusal reason.
    fn release(&self, path: &str) -> Result<Vec<u8>, String> {
        match call(&self.socket, Message::SecretRelease { path: path.into() }) {
            Message::SecretReleased { secret, .. } => Ok(secret.expose().to_vec()),
            Message::RuntimeRefused { reason, .. } => Err(reason),
            other => Err(format!("message type {}", other.message_type())),
        }
    }

    fn assert_released(&self, path: &str, want: &[u8]) {
        match self.release(path) {
            Ok(got) => {
                assert_eq!(got.len(), want.len(), "{path}: the released length differs");
                assert!(got == want, "{path}: the released bytes differ (not shown)");
            }
            Err(e) => panic!("{path} not released: {e}"),
        }
    }

    fn assert_unknown(&self, path: &str) {
        match self.release(path) {
            Ok(_) => panic!("{path} was released (value not shown)"),
            Err(e) => assert_eq!(e, "unknown secret", "{path}"),
        }
    }

    /// A store-wide denial, as a responder.
    fn deny_store(&self) {
        let m = call(
            &self.socket,
            Message::SessionDeny {
                scope_kind: 4,
                scope_id: vec![0; 16],
            },
        );
        assert_eq!(m, Message::ControlOk);
    }

    /// `ccsd-ctl reconcile confirm`, as after a power loss or a restore.
    fn confirm_reconcile(&self) {
        let o = ctl(&["--socket", self.sock(), "reconcile", "confirm"], b"");
        let e = text(&o.stderr);
        assert!(
            o.status.success() || e.contains("no reconcile is pending"),
            "reconcile confirm: {e}"
        );
    }

    /// A backup of the committed vault: a copy of the vault file, which is
    /// all a backup is (`freshness_restore_process.rs`).
    fn backup(&self, name: &str) -> PathBuf {
        let to = self.dir.path().join(name);
        std::fs::copy(self.store.join("vault.db"), &to).unwrap();
        to
    }

    /// `ccsd-ctl restore` of `backup` into a new store directory with this
    /// store's ID and KEK, served by a new daemon, reconciled and with its
    /// policy applied again.
    fn restored(&self, backup: &Path) -> Node {
        let dir = private_dir();
        let store = dir.path().join("s");
        mkdir_private(&store);
        mkdir_private(&store.join("kek"));
        std::fs::copy(
            self.store.join("kek/software.kek"),
            store.join("kek/software.kek"),
        )
        .unwrap();
        let o = ctl(
            &[
                "restore",
                "--backup",
                backup.to_str().unwrap(),
                "--store",
                store.to_str().unwrap(),
                "--store-id",
                &self.id,
                "--checkpoint-socket",
                dir.path().join("no-checkpoint.sock").to_str().unwrap(),
                "--checkpoint-key",
                &"11".repeat(32),
                "--development-reset",
                "--development-unfenced",
            ],
            b"",
        );
        assert!(
            o.status.success(),
            "restore: {}{}",
            text(&o.stdout),
            text(&o.stderr)
        );
        assert!(text(&o.stdout).contains("restored incarnation"));
        let mut n = Node {
            socket: dir.path().join("core.sock"),
            store,
            id: self.id.clone(),
            env: self.env.clone(),
            log: Arc::default(),
            child: None,
            dir,
        };
        n.start();
        n.confirm_reconcile();
        n.apply_policy(2);
        n
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// One request frame from this process, whose UID is the peer core sees.
fn call(socket: &Path, message: Message) -> Message {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    write_frame(
        &mut s,
        &Frame {
            request_id: [7; 16],
            message,
        },
    )
    .unwrap();
    read_frame(&mut s).unwrap().message
}

fn records(store: &Path) -> Vec<AuditRecord> {
    let mut out = Vec::new();
    ccsd_core::journal::replay_readonly(&store.join("journal.log"), |_, a| {
        if let Some(sa) = a {
            out.push(AuditRecord::decode(&sa.bytes).unwrap());
        }
        Ok(())
    })
    .unwrap();
    out
}

fn count(recs: &[AuditRecord], action: AuditAction) -> usize {
    recs.iter().filter(|r| r.action == action as u8).count()
}

/// Runs `ccsd-ctl` with `input` on its standard input, and asserts that
/// neither of its outputs holds a value.
fn ctl<A: AsRef<OsStr>>(args: &[A], input: &[u8]) -> Output {
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run ccsd-ctl");
    let mut stdin = child.stdin.take().unwrap();
    if let Err(e) = stdin.write_all(input) {
        assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
    }
    drop(stdin);
    let o = child.wait_with_output().expect("ccsd-ctl ends");
    assert!(!holds_marker(&o.stdout), "stdout holds a value");
    assert!(!holds_marker(&o.stderr), "stderr holds a value");
    o
}

fn sync_args(src: &str, dst: &str, prefix: &str, extra: &[&str]) -> Vec<String> {
    let mut a: Vec<String> = [
        "secret",
        "sync",
        "--from-socket",
        src,
        "--to-socket",
        dst,
        "--prefix",
        prefix,
        "--owner-uid",
    ]
    .map(String::from)
    .to_vec();
    a.push(me().to_string());
    a.extend(extra.iter().map(|s| s.to_string()));
    a
}

/// `secret sync` from `src` to `dst` under [`PREFIX`]. No standard input.
fn sync(src: &Node, dst: &Node, extra: &[&str]) -> Output {
    ctl(&sync_args(src.sock(), dst.sock(), PREFIX, extra), b"")
}

fn synced(src: &Node, dst: &Node, extra: &[&str]) -> String {
    let o = sync(src, dst, extra);
    assert!(
        o.status.success(),
        "secret sync: {}{}",
        text(&o.stdout),
        text(&o.stderr)
    );
    text(&o.stdout)
}

/// A refused sync: exit 1, nothing on standard output, the reason named.
fn refused(o: &Output, reason: &str) -> String {
    let e = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{}{e}", text(&o.stdout));
    assert!(o.stdout.is_empty(), "{}", text(&o.stdout));
    assert!(e.contains(reason), "no {reason:?} in {e}");
    e
}

/// `--check`: (exit code, path -> state).
fn check(src: &Node, dst: &Node) -> (i32, BTreeMap<String, String>) {
    let o = sync(src, dst, &["--check"]);
    let out = text(&o.stdout);
    let mut states = BTreeMap::new();
    for line in out.lines() {
        let words: Vec<&str> = line.split(' ').collect();
        assert_eq!(words.len(), 2, "a check line is PATH STATE: {line:?}");
        assert!(
            [
                "same",
                "behind",
                "ahead-of-source",
                "absent-at-source",
                "retired-at-source",
                "local-no-provenance"
            ]
            .contains(&words[1]),
            "{line}"
        );
        assert!(states
            .insert(words[0].to_string(), words[1].to_string())
            .is_none());
    }
    (o.status.code().unwrap(), states)
}

// ---- the vault manifest -------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct EntryRow {
    path: String,
    version: u64,
    tier: u64,
    owner: u64,
    provider: String,
    /// 1 active, 2 retired, 3 candidate.
    state: u64,
    wrapped_len: usize,
    ciphertext_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Prov {
    source_store: Vec<u8>,
    source_incarnation: u64,
    source_version: u64,
    retired: bool,
    synced_incarnation: u64,
}

/// The plaintext manifest of a vault file: `[FORMAT, store_id, incarnation,
/// counter, kek_epoch, entries, team anchor?, provenance?]`.
#[derive(Debug, Clone, PartialEq)]
struct Manifest {
    store_id: Vec<u8>,
    incarnation: u64,
    counter: u64,
    entries: Vec<EntryRow>,
    provenance: BTreeMap<String, Prov>,
}

fn uint(v: &ciborium::Value) -> u64 {
    u64::try_from(v.as_integer().expect("an integer")).unwrap()
}

fn txt(v: &ciborium::Value) -> String {
    v.as_text().expect("text").to_string()
}

fn blob(v: &ciborium::Value) -> Vec<u8> {
    v.as_bytes().expect("bytes").clone()
}

impl Manifest {
    fn read(file: &Path) -> Manifest {
        let bytes = std::fs::read(file).unwrap();
        let len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let value: ciborium::Value = ciborium::de::from_reader(&bytes[12..12 + len]).unwrap();
        let f = value.as_array().expect("a manifest array");
        let entries = f[5]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                let e = e.as_array().unwrap();
                EntryRow {
                    path: txt(&e[1]),
                    version: uint(&e[2]),
                    tier: uint(&e[3]),
                    owner: uint(&e[4]),
                    provider: txt(&e[5]),
                    state: uint(&e[6]),
                    wrapped_len: blob(&e[8]).len(),
                    ciphertext_len: blob(&e[10]).len(),
                }
            })
            .collect();
        let provenance = f
            .get(7)
            .map(|p| {
                p.as_array()
                    .unwrap()
                    .iter()
                    .map(|r| {
                        let r = r.as_array().unwrap();
                        (
                            txt(&r[0]),
                            Prov {
                                source_store: blob(&r[1]),
                                source_incarnation: uint(&r[2]),
                                source_version: uint(&r[3]),
                                retired: uint(&r[4]) == 2,
                                synced_incarnation: uint(&r[5]),
                            },
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        Manifest {
            store_id: blob(&f[1]),
            incarnation: uint(&f[2]),
            counter: uint(&f[3]),
            entries,
            provenance,
        }
    }

    fn of(&self, path: &str) -> Vec<&EntryRow> {
        self.entries.iter().filter(|e| e.path == path).collect()
    }

    fn active(&self, path: &str) -> Vec<&EntryRow> {
        self.of(path).into_iter().filter(|e| e.state == 1).collect()
    }
}

// ---- a relay that records the bytes on a socket --------------------------------

/// Stands in for the ssh tunnel: listens at `path`, forwards each connection
/// to the real socket, and keeps what went each way.
struct Relay {
    path: PathBuf,
    /// Per connection: (client to core, core to client).
    conns: Arc<Mutex<Vec<(Bytes, Bytes)>>>,
    /// Per connection: what the hook returned before the first bytes from
    /// core were passed on.
    snapshots: Arc<Mutex<Vec<Vec<[u8; 32]>>>>,
}

type Bytes = Arc<Mutex<Vec<u8>>>;
type Hook = Arc<dyn Fn() -> Vec<[u8; 32]> + Send + Sync>;

impl Relay {
    fn new(to: &Path, at: &Path, hook: Option<Hook>) -> Relay {
        let listener = UnixListener::bind(at).unwrap();
        let conns: Arc<Mutex<Vec<_>>> = Arc::default();
        let snapshots: Arc<Mutex<Vec<Vec<[u8; 32]>>>> = Arc::default();
        let (c, s, to) = (Arc::clone(&conns), Arc::clone(&snapshots), to.to_path_buf());
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else { return };
                let Ok(core) = UnixStream::connect(&to) else {
                    return;
                };
                let up: Arc<Mutex<Vec<u8>>> = Arc::default();
                let down: Arc<Mutex<Vec<u8>>> = Arc::default();
                c.lock().unwrap().push((Arc::clone(&up), Arc::clone(&down)));
                let slot = {
                    let mut g = s.lock().unwrap();
                    g.push(Vec::new());
                    g.len() - 1
                };
                pump(
                    client.try_clone().unwrap(),
                    core.try_clone().unwrap(),
                    up,
                    None,
                );
                let first = hook.clone().map(|h| {
                    let s = Arc::clone(&s);
                    Box::new(move || s.lock().unwrap()[slot] = h()) as Box<dyn FnOnce() + Send>
                });
                pump(core, client, down, first);
            }
        });
        Relay {
            path: at.to_path_buf(),
            conns,
            snapshots,
        }
    }

    fn sock(&self) -> &str {
        self.path.to_str().unwrap()
    }

    fn connections(&self) -> usize {
        self.conns.lock().unwrap().len()
    }

    /// Everything that crossed, both ways, all connections.
    fn all_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (u, d) in self.conns.lock().unwrap().iter() {
            out.extend_from_slice(&u.lock().unwrap());
            out.extend_from_slice(&d.lock().unwrap());
        }
        out
    }

    /// The frames core sent on connection `i`.
    fn frames_down(&self, i: usize) -> Vec<Message> {
        let bytes = self.conns.lock().unwrap()[i].1.lock().unwrap().clone();
        let mut r = std::io::Cursor::new(bytes);
        let mut out = Vec::new();
        while let Ok(f) = read_frame(&mut r) {
            out.push(f.message);
        }
        out
    }
}

fn pump(
    mut from: UnixStream,
    mut to: UnixStream,
    keep: Arc<Mutex<Vec<u8>>>,
    mut first: Option<Box<dyn FnOnce() + Send>>,
) {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 65536];
        loop {
            match from.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Some(f) = first.take() {
                        f();
                    }
                    keep.lock().unwrap().extend_from_slice(&chunk[..n]);
                    if to.write_all(&chunk[..n]).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = to.shutdown(std::net::Shutdown::Write);
    });
}

// ---- the tests ---------------------------------------------------------------

/// S7, C5: three values under the prefix reach an empty target and are
/// released byte for byte to the `--owner-uid`.
#[test]
fn happy_path_copies_three_values_byte_for_byte() {
    let (src, dst) = (Node::new(), Node::new());
    let paths = ["/x/staging/a", "/x/staging/b", "/x/staging/deep/c"];
    let values: Vec<Vec<u8>> = paths.iter().map(|p| value(p)).collect();
    for (p, v) in paths.iter().zip(&values) {
        src.store_secret(p, v, me());
    }
    assert!(dst.manifest().entries.is_empty());
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("3 installed, 0 retired"), "{out}");
    let m = dst.manifest();
    for (p, v) in paths.iter().zip(&values) {
        dst.assert_released(p, v);
        let rows = m.active(p);
        assert_eq!(rows.len(), 1, "{p}");
        assert_eq!(
            rows[0].owner,
            u64::from(me()),
            "{p}: the owner is --owner-uid"
        );
        assert_eq!(
            (rows[0].tier, rows[0].provider.as_str()),
            (0, "ccsd-static-release")
        );
        let prov = &m.provenance[*p];
        assert_eq!(prov.source_store, unhex(&src.id));
        assert_eq!((prov.source_incarnation, prov.source_version), (1, 1));
        assert!(!prov.retired);
    }
}

/// C10: another prefix, a Tier 1 `melt-pg` entry under the prefix and a
/// Tier 0 entry of another provider stay at the source.
#[test]
fn entries_outside_the_set_are_not_copied() {
    let (src, dst) = (Node::new(), Node::new());
    let inside = value("inside");
    src.store_secret("/x/staging/in", &inside, me());
    src.store_secret("/y/other/k", &value("other-prefix"), me());
    let me_s = me().to_string();
    for (path, tier, provider) in [
        ("/x/staging/pg", "1", "melt-pg"),
        ("/x/staging/prov", "0", "other-provider"),
    ] {
        let o = ctl(
            &[
                "--socket",
                src.sock(),
                "vault",
                "import",
                "--path",
                path,
                "--owner-uid",
                &me_s,
                "--tier",
                tier,
                "--provider",
                provider,
            ],
            &value(path),
        );
        assert!(
            o.status.success(),
            "vault import {path}: {}",
            text(&o.stderr)
        );
    }
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("1 installed"), "{out}");
    dst.assert_released("/x/staging/in", &inside);
    let m = dst.manifest();
    for p in ["/y/other/k", "/x/staging/pg", "/x/staging/prov"] {
        assert!(m.of(p).is_empty(), "{p} reached the target");
        assert!(!m.provenance.contains_key(p), "{p}");
    }
    assert_eq!(m.entries.len(), 1);
}

/// A new value at the source replaces the target's: the earlier target
/// version is Retired with no wrapped key.
#[test]
fn a_changed_value_replaces_the_target_version() {
    let (src, dst) = (Node::new(), Node::new());
    let p = "/x/staging/a";
    src.store_secret(p, &value("v1"), me());
    synced(&src, &dst, &[]);
    let v2 = value("v2");
    src.store_secret(p, &v2, me());
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("1 installed"), "{out}");
    dst.assert_released(p, &v2);
    let m = dst.manifest();
    let rows = m.of(p);
    assert_eq!(rows.len(), 2);
    let old = rows.iter().find(|r| r.version == 1).unwrap();
    assert_eq!(old.state, 2, "the earlier version is Retired");
    assert_eq!(
        (old.wrapped_len, old.ciphertext_len),
        (0, 0),
        "crypto-erased"
    );
    assert_eq!(m.active(p).len(), 1);
    assert_eq!(m.provenance[p].source_version, 2);
}

/// A second sync with nothing to change writes no vault commit, and
/// `--check` prints `same` for every path and exits 0.
#[test]
fn a_sync_with_nothing_to_change_writes_nothing() {
    let (src, dst) = (Node::new(), Node::new());
    for p in ["/x/staging/a", "/x/staging/b"] {
        src.store_secret(p, &value(p), me());
    }
    synced(&src, &dst, &[]);
    let before = dst.manifest();
    let imports = count(&dst.records(), AuditAction::SyncImport);
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("0 installed, 0 retired"), "{out}");
    assert_eq!(dst.manifest(), before, "no vault commit at the target");
    assert_eq!(count(&dst.records(), AuditAction::SyncImport), imports);
    let (code, states) = check(&src, &dst);
    assert_eq!(code, 0);
    assert_eq!(states.len(), 2);
    assert!(states.values().all(|s| s == "same"), "{states:?}");
}

/// C11: a retire at the source reaches the target as an explicit retire row.
#[test]
fn a_retire_at_the_source_retires_the_path_at_the_target() {
    let (src, dst) = (Node::new(), Node::new());
    let (a, b) = ("/x/staging/a", "/x/staging/b");
    let vb = value("b");
    src.store_secret(a, &value("a"), me());
    src.store_secret(b, &vb, me());
    synced(&src, &dst, &[]);
    src.retire(a);
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("0 installed, 1 retired"), "{out}");
    dst.assert_unknown(a);
    dst.assert_released(b, &vb);
    let m = dst.manifest();
    assert!(m.active(a).is_empty());
    assert!(m.provenance[a].retired);
}

/// R2, S14: a path the target holds from an earlier sync and the source no
/// longer lists stays active, and `--check` reports it `absent-at-source`.
/// The source stops listing it by a restore from a backup older than it.
#[test]
fn a_path_the_source_no_longer_lists_is_not_erased() {
    let (src, dst) = (Node::new(), Node::new());
    let (kept, gone) = ("/x/staging/kept", "/x/staging/gone");
    let vk = value("kept");
    src.store_secret(kept, &vk, me());
    let backup = src.backup("before-gone.vault");
    let vg = value("gone");
    src.store_secret(gone, &vg, me());
    synced(&src, &dst, &[]);
    let src2 = src.restored(&backup);
    let inc = src2.manifest().incarnation.to_string();
    synced(&src2, &dst, &["--accept-source-incarnation", &inc]);
    dst.assert_released(gone, &vg);
    dst.assert_released(kept, &vk);
    assert!(!dst.manifest().provenance[gone].retired);
    let (code, states) = check(&src2, &dst);
    assert_eq!(code, 1);
    assert_eq!(states[gone], "absent-at-source");
    assert_eq!(states[kept], "same");
}

/// A rebuilt target, a new store ID with an empty vault, gets the whole set
/// back from one sync with nothing on standard input.
#[test]
fn a_rebuilt_target_gets_the_set_back_in_one_sync() {
    let src = Node::new();
    let paths = ["/x/staging/a", "/x/staging/b"];
    let values: Vec<Vec<u8>> = paths.iter().map(|p| value(p)).collect();
    for (p, v) in paths.iter().zip(&values) {
        src.store_secret(p, v, me());
    }
    let mut old = Node::new();
    synced(&src, &old, &[]);
    let old_id = old.id.clone();
    old.stop();
    std::fs::remove_dir_all(&old.store).unwrap();
    drop(old);
    let dst = Node::new();
    assert_ne!(dst.id, old_id, "a new store ID");
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("2 installed"), "{out}");
    for (p, v) in paths.iter().zip(&values) {
        dst.assert_released(p, v);
    }
}

/// R1: after a restore of the target, a synced path is held until one sync at
/// the new incarnation. A local path is released throughout.
#[test]
fn a_restored_target_holds_synced_entries_until_one_sync() {
    let (src, dst) = (Node::new(), Node::new());
    let (a, local) = ("/x/staging/a", "/x/staging/local");
    let (va, vl) = (value("a"), value("local"));
    src.store_secret(a, &va, me());
    dst.store_secret(local, &vl, me());
    synced(&src, &dst, &[]);
    dst.assert_released(a, &va);
    let backup = dst.backup("target.vault");
    let dst2 = dst.restored(&backup);
    let inc = dst2.manifest().incarnation;
    assert!(inc > dst.manifest().incarnation);
    dst2.assert_unknown(a);
    dst2.assert_released(local, &vl);
    let (code, states) = check(&src, &dst2);
    assert_eq!((code, states[a].as_str()), (1, "behind"));
    let before = dst2.counter();
    synced(&src, &dst2, &[]);
    assert_eq!(dst2.counter(), before + 1, "the confirm is one commit");
    dst2.assert_released(a, &va);
    dst2.assert_released(local, &vl);
    assert_eq!(dst2.manifest().provenance[a].synced_incarnation, inc);
}

/// A target restored from a backup taken before a retire cannot release the
/// retired value: it is held, and the next sync retires it.
#[test]
fn a_restored_target_cannot_bring_back_a_retired_value() {
    let (src, dst) = (Node::new(), Node::new());
    let a = "/x/staging/a";
    src.store_secret(a, &value("a"), me());
    synced(&src, &dst, &[]);
    let backup = dst.backup("target.vault");
    src.retire(a);
    synced(&src, &dst, &[]);
    dst.assert_unknown(a);
    let dst2 = dst.restored(&backup);
    // The backup holds the value active: the hold refuses it.
    assert_eq!(dst2.manifest().active(a).len(), 1);
    dst2.assert_unknown(a);
    let out = synced(&src, &dst2, &[]);
    assert!(out.contains("1 retired"), "{out}");
    dst2.assert_unknown(a);
    let m = dst2.manifest();
    assert!(m.active(a).is_empty(), "Retired at the target");
    assert!(m.provenance[a].retired);
}

/// A restored source has a higher incarnation. A sync is refused by name
/// until `--accept-source-incarnation` names exactly that incarnation.
#[test]
fn a_restored_source_needs_accept_source_incarnation() {
    let (src, dst) = (Node::new(), Node::new());
    let a = "/x/staging/a";
    let va = value("a");
    src.store_secret(a, &va, me());
    let backup = src.backup("source.vault");
    synced(&src, &dst, &[]);
    let src2 = src.restored(&backup);
    let inc = src2.manifest().incarnation;
    assert_eq!(inc, 2);
    let before = dst.manifest();
    let e = refused(&sync(&src2, &dst, &[]), "source incarnation not accepted");
    assert!(e.contains("holds source incarnation 1"), "{e}");
    assert!(e.contains("offers source incarnation 2"), "{e}");
    assert_eq!(dst.manifest(), before, "nothing changed at the target");
    refused(
        &sync(&src2, &dst, &["--accept-source-incarnation", "3"]),
        "source incarnation not accepted",
    );
    assert_eq!(dst.manifest(), before);
    synced(&src2, &dst, &["--accept-source-incarnation", "2"]);
    dst.assert_released(a, &va);
    assert_eq!(dst.manifest().provenance[a].source_incarnation, 2);
}

/// R3: after an accepted older-backup source, a path whose target version is
/// newer keeps its value and shows `ahead-of-source`, and a path retired at
/// the target stays retired.
#[test]
fn an_older_source_backup_keeps_newer_target_versions() {
    let (src, dst) = (Node::new(), Node::new());
    let (a, b) = ("/x/staging/a", "/x/staging/b");
    src.store_secret(a, &value("a1"), me());
    src.store_secret(b, &value("b1"), me());
    let backup = src.backup("source.vault");
    let a2 = value("a2");
    src.store_secret(a, &a2, me());
    synced(&src, &dst, &[]);
    dst.retire(b);
    let src2 = src.restored(&backup);
    synced(&src2, &dst, &["--accept-source-incarnation", "2"]);
    dst.assert_released(a, &a2);
    dst.assert_unknown(b);
    let m = dst.manifest();
    assert_eq!(m.provenance[a].source_version, 2);
    assert!(m.provenance[b].retired);
    assert!(m.active(b).is_empty());
    let (code, states) = check(&src2, &dst);
    assert_eq!(code, 1);
    assert_eq!(states[a], "ahead-of-source");
}

/// R12, S5: once the target accepted incarnation N+1, a source at N is
/// refused, with and without `--accept-source-incarnation N`.
#[test]
fn a_lower_source_incarnation_is_always_refused() {
    let (src, dst) = (Node::new(), Node::new());
    let a = "/x/staging/a";
    src.store_secret(a, &value("a1"), me());
    let backup = src.backup("source.vault");
    synced(&src, &dst, &[]);
    let src2 = src.restored(&backup);
    let a2 = value("a2");
    src2.store_secret(a, &a2, me());
    synced(&src2, &dst, &["--accept-source-incarnation", "2"]);
    dst.assert_released(a, &a2);
    // The old writer, never fenced here, has a newer version than it sent.
    src.store_secret(a, &value("a-old-writer"), me());
    let before = dst.manifest();
    refused(&sync(&src, &dst, &[]), "source incarnation lower");
    refused(
        &sync(&src, &dst, &["--accept-source-incarnation", "1"]),
        "source incarnation lower",
    );
    assert_eq!(dst.manifest(), before);
    dst.assert_released(a, &a2);
}

/// S6: a path retired at the target stays retired after a plain sync and
/// comes back with `--revive`.
#[test]
fn revive_brings_back_a_retired_path() {
    let (src, dst) = (Node::new(), Node::new());
    let a = "/x/staging/a";
    src.store_secret(a, &value("a1"), me());
    synced(&src, &dst, &[]);
    dst.retire(a);
    let a2 = value("a2");
    src.store_secret(a, &a2, me());
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("0 installed"), "{out}");
    dst.assert_unknown(a);
    let out = synced(&src, &dst, &["--revive", a]);
    assert!(out.contains("1 installed"), "{out}");
    dst.assert_released(a, &a2);
    assert!(!dst.manifest().provenance[a].retired);
}

/// One source per path: another store's sync of a synced path is refused by
/// name and changes nothing.
#[test]
fn another_source_cannot_write_a_synced_path() {
    let (src, other, dst) = (Node::new(), Node::new(), Node::new());
    let a = "/x/staging/a";
    let va = value("a");
    src.store_secret(a, &va, me());
    other.store_secret(a, &value("other"), me());
    other.store_secret("/x/staging/new", &value("new"), me());
    synced(&src, &dst, &[]);
    let before = dst.manifest();
    refused(&sync(&other, &dst, &[]), "other source owns path");
    assert_eq!(dst.manifest(), before);
    dst.assert_released(a, &va);
    dst.assert_unknown("/x/staging/new");
}

/// R8: a local target path with the same owner needs `--adopt`, then takes
/// the source value and gains provenance.
#[test]
fn adopt_takes_a_local_path_with_the_same_owner() {
    let (src, dst) = (Node::new(), Node::new());
    let a = "/x/staging/a";
    let va = value("a");
    src.store_secret(a, &va, me());
    let local = value("placeholder");
    dst.store_secret(a, &local, me());
    let before = dst.manifest();
    refused(&sync(&src, &dst, &[]), "local path needs --adopt");
    assert_eq!(dst.manifest(), before);
    dst.assert_released(a, &local);
    synced(&src, &dst, &["--adopt"]);
    dst.assert_released(a, &va);
    let m = dst.manifest();
    assert_eq!(m.provenance[a].source_store, unhex(&src.id));
    assert_eq!(m.active(a).len(), 1);
}

/// S11, C12: with `--adopt`, a local path of another owner is refused by
/// name, and nothing of the set is written.
#[test]
fn adopt_refuses_a_local_path_of_another_owner() {
    let (src, dst) = (Node::new(), Node::new());
    let (a, b) = ("/x/staging/a", "/x/staging/b");
    src.store_secret(a, &value("a"), me());
    src.store_secret(b, &value("b"), me());
    dst.store_secret(a, &value("theirs"), OTHER);
    let before = dst.manifest();
    refused(&sync(&src, &dst, &["--adopt"]), "owner mismatch");
    assert_eq!(dst.manifest(), before, "nothing in the set is written");
    assert!(dst.manifest().of(b).is_empty());
    assert_eq!(dst.manifest().active(a)[0].owner, u64::from(OTHER));
}

/// C4: `secret store` on a synced path is refused by name, and the synced
/// value is still released.
#[test]
fn secret_store_refuses_a_synced_path() {
    let (src, dst) = (Node::new(), Node::new());
    let a = "/x/staging/a";
    let va = value("a");
    src.store_secret(a, &va, me());
    synced(&src, &dst, &[]);
    let before = dst.manifest();
    let o = dst.try_store(a, &value("local"), me());
    let e = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{e}");
    assert!(e.contains("synced path refused for local store"), "{e}");
    assert_eq!(dst.manifest(), before);
    dst.assert_released(a, &va);
}

/// S10: the prefix matches whole segments.
#[test]
fn the_prefix_matches_whole_segments() {
    let (src, dst) = (Node::new(), Node::new());
    let k = value("k");
    src.store_secret("/x/staging/k", &k, me());
    src.store_secret("/x/staging-old/k", &value("old"), me());
    src.store_secret("/x/stagingk", &value("stagingk"), me());
    let out = synced(&src, &dst, &[]);
    assert!(out.contains("1 installed"), "{out}");
    dst.assert_released("/x/staging/k", &k);
    dst.assert_unknown("/x/staging-old/k");
    dst.assert_unknown("/x/stagingk");
    assert_eq!(dst.manifest().entries.len(), 1);
}

/// Reserved and invalid prefixes are refused by name at `ccsd-ctl` with
/// nothing sent, and again at each core for a hand-built frame.
#[test]
fn reserved_and_invalid_prefixes_are_refused_by_name() {
    let (src, dst) = (Node::new(), Node::new());
    src.store_secret("/x/staging/a", &value("a"), me());
    let relays = private_dir();
    let rs = Relay::new(&src.socket, &relays.path().join("s.sock"), None);
    let rd = Relay::new(&dst.socket, &relays.path().join("d.sock"), None);
    let cases = [
        ("/ccsd", "reserved prefix"),
        ("/ccsd/signing-keys", "reserved prefix"),
        ("/melt/db", "reserved prefix"),
        ("/melt/db/app", "reserved prefix"),
        ("/", "invalid prefix"),
        ("/x/*", "invalid prefix"),
        ("x/staging", "invalid prefix"),
        ("/x//staging", "invalid prefix"),
    ];
    for (prefix, reason) in cases {
        let o = ctl(&sync_args(rs.sock(), rd.sock(), prefix, &[]), b"");
        let e = text(&o.stderr);
        assert_eq!(o.status.code(), Some(2), "{prefix}: {e}");
        assert!(e.contains(reason), "{prefix}: no {reason:?} in {e}");
        let o = ctl(&sync_args(rs.sock(), rd.sock(), prefix, &["--check"]), b"");
        assert_eq!(o.status.code(), Some(2), "{prefix} --check");
    }
    assert_eq!((rs.connections(), rd.connections()), (0, 0), "nothing sent");
    let before = (src.counter(), dst.counter());
    for (prefix, reason) in cases {
        let m = call(
            &src.socket,
            Message::SyncExport {
                export: SyncExportWire {
                    offer: SyncOfferWire {
                        store_id: [0; 16],
                        incarnation: 0,
                        public_key: Vec::new(),
                        expires_at: 0,
                        rows: Vec::new(),
                    },
                    prefix: prefix.into(),
                    revive: Vec::new(),
                    mode: SYNC_EXPORT_LIST,
                    bundle: Vec::new(),
                },
            },
        );
        match m {
            Message::RuntimeRefused { reason: r, .. } => assert_eq!(r, reason, "{prefix}"),
            other => panic!("source took {prefix}: type {}", other.message_type()),
        }
        let m = call(
            &dst.socket,
            Message::SyncOfferRequest {
                request: SyncOfferRequestWire {
                    prefix: prefix.into(),
                    mode: SYNC_OFFER_NEW,
                    key_hash: [0; 32],
                },
            },
        );
        match m {
            Message::RuntimeRefused { reason: r, .. } => assert_eq!(r, reason, "{prefix}"),
            other => panic!("target took {prefix}: type {}", other.message_type()),
        }
    }
    assert_eq!((src.counter(), dst.counter()), before);
}

/// `--request-out` and `--bundle` belong to a team-mode source. On a
/// development-mode source either is a usage error and the target hears
/// nothing.
#[test]
fn request_out_and_bundle_on_a_development_source_are_usage_errors() {
    let (src, dst) = (Node::new(), Node::new());
    src.store_secret("/x/staging/a", &value("a"), me());
    let relays = private_dir();
    let rd = Relay::new(&dst.socket, &relays.path().join("d.sock"), None);
    let out = relays.path().join("requests");
    mkdir_private(&out);
    let bundle = relays.path().join("bundle.cbor");
    std::fs::write(&bundle, b"not a bundle").unwrap();
    for extra in [
        ["--request-out", out.to_str().unwrap()],
        ["--bundle", bundle.to_str().unwrap()],
    ] {
        let o = ctl(&sync_args(src.sock(), rd.sock(), PREFIX, &extra), b"");
        let e = text(&o.stderr);
        assert_eq!(o.status.code(), Some(2), "{extra:?}: {e}");
        assert!(e.contains("development mode"), "{e}");
    }
    assert_eq!(rd.connections(), 0, "nothing sent to the target");
    assert!(std::fs::read_dir(&out).unwrap().next().is_none());
    assert!(dst.manifest().entries.is_empty());
}

/// R11: two syncs started together both exit, each path is Active once, the
/// counter rose by at most one commit per command, and `--check` then
/// exits 0.
#[test]
fn racing_syncs_leave_each_path_active_once() {
    let (src, dst) = (Node::new(), Node::new());
    let paths = ["/x/staging/a", "/x/staging/b", "/x/staging/c"];
    for p in paths {
        src.store_secret(p, &value(p), me());
    }
    let before = dst.counter();
    let spawn = || {
        Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
            .args(sync_args(src.sock(), dst.sock(), PREFIX, &[]))
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (one, two) = (spawn(), spawn());
    let outs = [
        one.wait_with_output().unwrap(),
        two.wait_with_output().unwrap(),
    ];
    let mut ok = 0;
    for o in &outs {
        assert!(!holds_marker(&o.stdout) && !holds_marker(&o.stderr));
        let e = text(&o.stderr);
        match o.status.code() {
            Some(0) => ok += 1,
            Some(1) => assert!(
                e.contains("sync offer expired") || e.contains("target changed since offer"),
                "{e}"
            ),
            other => panic!("exit {other:?}: {e}"),
        }
    }
    assert!(ok >= 1, "one of the two syncs finished");
    let m = dst.manifest();
    for p in paths {
        assert_eq!(m.active(p).len(), 1, "{p} Active once");
        assert_eq!(m.of(p).len(), 1, "{p} written once");
    }
    assert!(m.counter <= before + 2 && m.counter > before);
    let (code, states) = check(&src, &dst);
    assert_eq!(code, 0, "{states:?}");
}

/// Offer, export and import driven frame by frame, as `ccsd-ctl` sends them.
/// Returns the import reply to `SyncCommit`.
struct Run {
    offer: SyncOfferWire,
    exported: ccsd_protocol::sync_wire::SyncExportedWire,
    entries: Vec<SyncEntryWire>,
}

fn offer_and_export(src: &Node, dst: &Node) -> Run {
    let offer = match call(
        &dst.socket,
        Message::SyncOfferRequest {
            request: SyncOfferRequestWire {
                prefix: PREFIX.into(),
                mode: SYNC_OFFER_NEW,
                key_hash: [0; 32],
            },
        },
    ) {
        Message::SyncOffer { offer } => offer,
        other => panic!("no offer: type {}", other.message_type()),
    };
    let mut s = UnixStream::connect(&src.socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    write_frame(
        &mut s,
        &Frame {
            request_id: [9; 16],
            message: Message::SyncExport {
                export: SyncExportWire {
                    offer: offer.clone(),
                    prefix: PREFIX.into(),
                    revive: Vec::new(),
                    mode: SYNC_EXPORT_RUN,
                    bundle: Vec::new(),
                },
            },
        },
    )
    .unwrap();
    let exported = match read_frame(&mut s).unwrap().message {
        Message::SyncExported { exported } => exported,
        other => panic!("no export: type {}", other.message_type()),
    };
    let entries = (0..exported.count)
        .map(|_| match read_frame(&mut s).unwrap().message {
            Message::SyncEntry { entry } => entry,
            other => panic!("no entry: type {}", other.message_type()),
        })
        .collect();
    Run {
        offer,
        exported,
        entries,
    }
}

fn import(dst: &Node, run: Run) -> Message {
    let key_hash = sync_key_hash(&run.offer.public_key);
    let mut s = UnixStream::connect(&dst.socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    let mut send = |message: Message| {
        write_frame(
            &mut s,
            &Frame {
                request_id: [10; 16],
                message,
            },
        )
        .unwrap();
        read_frame(&mut s).unwrap().message
    };
    let begin = send(Message::SyncImport {
        import: SyncImportWire {
            key_hash,
            source_store_id: run.exported.store_id,
            source_incarnation: run.exported.incarnation,
            sender_public: run.exported.sender_public.clone(),
            owner_uid: me(),
            adopt: false,
            accept_source_incarnation: 0,
            revive: Vec::new(),
            count: run.entries.len() as u64,
        },
    });
    if begin != Message::ControlOk {
        return begin;
    }
    for entry in run.entries {
        let r = send(Message::SyncEntry { entry });
        if r != Message::ControlOk {
            return r;
        }
    }
    send(Message::SyncCommit { key_hash })
}

/// R14: a local `secret store` at the target on a path of the set between the
/// offer and the commit makes the commit refuse by name, with nothing of the
/// import written.
#[test]
fn a_local_store_between_offer_and_commit_refuses_the_commit() {
    let (src, dst) = (Node::new(), Node::new());
    let (a, b) = ("/x/staging/a", "/x/staging/b");
    src.store_secret(a, &value("a"), me());
    src.store_secret(b, &value("b"), me());
    let run = offer_and_export(&src, &dst);
    assert_eq!(run.entries.len(), 2);
    let local = value("local");
    dst.store_secret(a, &local, me());
    let after_local = dst.manifest();
    match import(&dst, run) {
        Message::RuntimeRefused { reason, .. } => assert_eq!(reason, "target changed since offer"),
        other => panic!("committed: type {}", other.message_type()),
    }
    assert_eq!(dst.manifest(), after_local, "nothing of the import written");
    dst.assert_released(a, &local);
    dst.assert_unknown(b);
    assert!(dst.manifest().provenance.is_empty());
}

/// The target refuses an import that would take its vault past the entry
/// cap, whole and before any write. `CCSD_TEST_SYNC_VAULT_CAP` stands in for
/// `MAX_ENTRIES` (4096); `secret_sync_tests` covers the real constant.
#[test]
fn the_target_refuses_an_import_past_its_vault_cap() {
    let src = Node::new();
    let dst = Node::with_env(&[("CCSD_TEST_SYNC_VAULT_CAP", "3")]);
    dst.store_secret("/y/local/one", &value("one"), me());
    // A retired entry counts: one value change leaves two entries.
    dst.store_secret("/y/local/one", &value("one-b"), me());
    for p in ["/x/staging/a", "/x/staging/b"] {
        src.store_secret(p, &value(p), me());
    }
    let before = dst.manifest();
    assert_eq!(before.entries.len(), 2);
    refused(&sync(&src, &dst, &[]), "vault full");
    assert_eq!(dst.manifest(), before, "the vault counter is unchanged");
    // One entry fits.
    src.retire("/x/staging/b");
    synced(&src, &dst, &[]);
    assert_eq!(dst.manifest().entries.len(), 3);
}

/// The source refuses a set over its entry cap or its byte cap, before any
/// entry frame leaves it. `CCSD_TEST_SYNC_MAX_ENTRIES` and
/// `CCSD_TEST_SYNC_MAX_BYTES` stand in for 1024 entries and 32 MiB.
#[test]
fn the_source_refuses_a_set_over_its_entry_or_byte_cap() {
    let mut src = Node::with_env(&[("CCSD_TEST_SYNC_MAX_ENTRIES", "2")]);
    let dst = Node::new();
    for p in ["/x/staging/a", "/x/staging/b", "/x/staging/c"] {
        src.store_secret(p, &value(p), me());
    }
    let relays = private_dir();
    let rs = Relay::new(&src.socket, &relays.path().join("s.sock"), None);
    let before = dst.manifest();
    let o = ctl(&sync_args(rs.sock(), dst.sock(), PREFIX, &[]), b"");
    refused(&o, "set over cap");
    let entry_frames = |r: &Relay| {
        (0..r.connections())
            .flat_map(|i| r.frames_down(i))
            .filter(|m| matches!(m, Message::SyncEntry { .. } | Message::SyncExported { .. }))
            .count()
    };
    assert_eq!(entry_frames(&rs), 0, "no frame left the source");
    assert_eq!(dst.manifest(), before);
    assert_eq!(count(&dst.records(), AuditAction::SyncImport), 0);
    // The byte cap: three values of about 50 bytes against 100.
    src.env = vec![("CCSD_TEST_SYNC_MAX_BYTES".into(), "100".into())];
    src.restart();
    let o = ctl(&sync_args(rs.sock(), dst.sock(), PREFIX, &[]), b"");
    refused(&o, "set over cap");
    assert_eq!(entry_frames(&rs), 0, "no frame left the source");
    assert_eq!(dst.manifest(), before);
}

/// R6: a value of exactly 65,536 bytes syncs whole.
#[test]
fn a_65536_byte_value_syncs_byte_for_byte() {
    let (src, dst) = (Node::new(), Node::new());
    let mut long = value("long");
    let seed = long.clone();
    while long.len() < 65_536 {
        long.extend_from_slice(&seed);
    }
    long.truncate(65_536);
    let p = "/x/staging/long";
    src.store_secret(p, &long, me());
    src.assert_released(p, &long);
    synced(&src, &dst, &[]);
    dst.assert_released(p, &long);
}

/// Export is refused when the source is not Normal or holds a store-wide
/// denial; import when the target is in ReconcileRequired or holds one. Each
/// by name, with nothing written. A fenced source is
/// `secret_sync_tests::a_fenced_source_refuses_an_export`.
#[test]
fn store_state_refuses_an_export_and_an_import_by_name() {
    let a = "/x/staging/a";
    // The target: a store-wide denial. The offer is answered; the commit
    // refuses.
    let (src, mut dst) = (Node::new(), Node::new());
    src.store_secret(a, &value("a"), me());
    dst.deny_store();
    let before = dst.manifest();
    refused(&sync(&src, &dst, &[]), "Denied");
    assert_eq!(dst.manifest(), before);
    assert_eq!(
        count(&dst.records(), AuditAction::SyncImport),
        1,
        "the refusal is audited"
    );
    // The target: ReconcileRequired after a power loss.
    dst.power_loss();
    dst.start();
    let before = dst.manifest();
    refused(&sync(&src, &dst, &[]), "ReconcileRequired");
    assert_eq!(dst.manifest(), before);
    assert!(dst.manifest().of(a).is_empty());

    // The source: ReconcileRequired after a power loss, then a denial.
    let (mut src, dst) = (Node::new(), Node::new());
    src.store_secret(a, &value("a"), me());
    src.power_loss();
    src.start();
    let (s0, d0) = (src.manifest(), dst.manifest());
    refused(&sync(&src, &dst, &[]), "ReconcileRequired");
    assert_eq!((src.manifest(), dst.manifest()), (s0.clone(), d0.clone()));
    src.confirm_reconcile();
    src.deny_store();
    refused(&sync(&src, &dst, &[]), "Denied");
    assert_eq!((src.manifest(), dst.manifest()), (s0, d0));
    dst.assert_unknown(a);
    let exports = src
        .records()
        .iter()
        .filter(|r| r.action == AuditAction::SyncExport as u8 && r.outcome != OUTCOME_ALLOWED)
        .count();
    assert_eq!(exports, 2, "each refused export is audited");
}

/// C6: a successful export leaves a record, journaled before the first frame
/// left the source, that binds the target store ID, its incarnation, the
/// recipient key hash and each path's name digest, and holds no value.
#[test]
fn the_source_audit_record_binds_the_target_and_no_value() {
    let (src, dst) = (Node::new(), Node::new());
    let values: Vec<Vec<u8>> = ["/x/staging/a", "/x/staging/b"]
        .iter()
        .map(|p| {
            let v = value(p);
            src.store_secret(p, &v, me());
            v
        })
        .collect();
    let relays = private_dir();
    let store = src.store.clone();
    // Before the source's first reply bytes pass the relay: the details of
    // every allowed export record already in its journal.
    let hook: Hook = Arc::new(move || {
        records(&store)
            .iter()
            .filter(|r| r.action == AuditAction::SyncExport as u8 && r.session_id != [0; 16])
            .map(|r| r.detail)
            .collect()
    });
    let rs = Relay::new(&src.socket, &relays.path().join("s.sock"), Some(hook));
    let rd = Relay::new(&dst.socket, &relays.path().join("d.sock"), None);
    let o = ctl(&sync_args(rs.sock(), rd.sock(), PREFIX, &[]), b"");
    assert!(o.status.success(), "{}", text(&o.stderr));
    // The offer the target made, and the entries the source sent.
    let offer = (0..rd.connections())
        .flat_map(|i| rd.frames_down(i))
        .find_map(|m| match m {
            Message::SyncOffer { offer } if !offer.public_key.is_empty() => Some(offer),
            _ => None,
        })
        .expect("an offer");
    let (export_conn, entries) = (0..rs.connections())
        .find_map(|i| {
            let e: Vec<SyncEntryWire> = rs
                .frames_down(i)
                .into_iter()
                .filter_map(|m| match m {
                    Message::SyncEntry { entry } => Some(entry),
                    _ => None,
                })
                .collect();
            (!e.is_empty()).then_some((i, e))
        })
        .expect("the export connection");
    let mut h = Sha256::new();
    h.update(b"ccsd-secret-sync-export-v1\0");
    h.update(offer.store_id);
    h.update(offer.incarnation.to_be_bytes());
    h.update(sync_key_hash(&offer.public_key));
    for e in &entries {
        h.update(secret_name_digest(&e.path));
        h.update(e.source_version.to_be_bytes());
        h.update([e.kind]);
    }
    let want: [u8; 32] = h.finalize().into();
    let recs = src.records();
    let rec = recs
        .iter()
        .find(|r| r.action == AuditAction::SyncExport as u8 && r.detail == want)
        .expect("an export record binding the target, the key hash and the names");
    assert_eq!(
        rec.session_id.to_vec(),
        unhex(&dst.id),
        "binds the target store ID"
    );
    assert_eq!(offer.incarnation, dst.manifest().incarnation);
    assert_eq!((rec.principal_uid, rec.outcome), (me(), OUTCOME_ALLOWED));
    let seen = rs.snapshots.lock().unwrap()[export_conn].clone();
    assert!(
        seen.contains(&want),
        "the record was journaled before the first frame"
    );
    let journal = std::fs::read(src.store.join("journal.log")).unwrap();
    for v in &values {
        assert!(!contains(&journal, v), "the source journal holds a value");
    }
}

/// S15: after a full sync of planted random values, none is in ccsd-ctl's
/// outputs, either daemon's log, either store's files, or the bytes on
/// either socket. DEFEAT RUN: the same scan finds a value planted in a log.
#[test]
fn no_value_reaches_an_output_a_log_a_store_file_or_a_socket() {
    let (mut src, mut dst) = (Node::new(), Node::new());
    let paths = ["/x/staging/a", "/x/staging/b", "/x/staging/c"];
    let values: Vec<Vec<u8>> = paths.iter().map(|p| value(p)).collect();
    // `secret store` through the socket carries the value in the clear: the
    // relays start after it.
    for (p, v) in paths.iter().zip(&values) {
        src.store_secret(p, v, me());
    }
    let relays = private_dir();
    let rs = Relay::new(&src.socket, &relays.path().join("s.sock"), None);
    let rd = Relay::new(&dst.socket, &relays.path().join("d.sock"), None);
    let o = ctl(&sync_args(rs.sock(), rd.sock(), PREFIX, &[]), b"");
    assert!(o.status.success(), "{}", text(&o.stderr));
    let o2 = ctl(&sync_args(rs.sock(), rd.sock(), PREFIX, &["--check"]), b"");
    assert_eq!(o2.status.code(), Some(0), "{}", text(&o2.stderr));
    let wire = [rs.all_bytes(), rd.all_bytes()];
    assert!(
        wire.iter().all(|w| w.len() > 200),
        "the relays carried the sync"
    );
    for (p, v) in paths.iter().zip(&values) {
        dst.assert_released(p, v);
    }
    src.stop();
    dst.stop();
    let mut hay: Vec<(String, Vec<u8>)> = vec![
        ("ctl stdout".into(), [o.stdout, o2.stdout].concat()),
        ("ctl stderr".into(), [o.stderr, o2.stderr].concat()),
        ("source wire".into(), wire[0].clone()),
        ("target wire".into(), wire[1].clone()),
        ("source log".into(), src.log()),
        ("target log".into(), dst.log()),
    ];
    let mut scanned = Vec::new();
    for n in [&src, &dst] {
        for f in files(&n.store) {
            scanned.push(f.file_name().unwrap().to_string_lossy().into_owned());
            hay.push((f.display().to_string(), std::fs::read(&f).unwrap()));
        }
    }
    for want in ["vault.db", "journal.log"] {
        assert!(
            scanned.iter().filter(|f| *f == want).count() == 2,
            "{want}: {scanned:?}"
        );
    }
    let finds = |hay: &[(String, Vec<u8>)]| -> Vec<String> {
        hay.iter()
            .filter(|(_, b)| values.iter().any(|v| contains(b, v)))
            .map(|(n, _)| n.clone())
            .collect()
    };
    assert_eq!(
        finds(&hay),
        Vec::<String>::new(),
        "a value was found (names only)"
    );
    // DEFEAT RUN: one value written into a copy of the target log is found.
    let mut planted = dst.log();
    planted.extend_from_slice(b"\nleaked: ");
    planted.extend_from_slice(&values[1]);
    let defeat = vec![("planted log".to_string(), planted)];
    assert_eq!(finds(&defeat), vec!["planted log".to_string()]);
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            out.extend(files(&p));
        } else if p.is_file() {
            out.push(p);
        }
    }
    out
}

/// An argument that would carry a value is refused by its name, never its
/// text, with exit 2 and nothing sent.
#[test]
fn value_carrying_arguments_are_refused_by_name() {
    let dir = private_dir();
    let (from, to) = (dir.path().join("s.sock"), dir.path().join("d.sock"));
    for flag in ["--value", "--secret", "--password", "--material"] {
        let forms: [Vec<String>; 4] = [
            vec![flag.into(), "SYNTHVAL-argv".into()],
            vec![format!("{flag}=SYNTHVAL-argv")],
            vec![format!("{flag}-file"), "/nonexistent/SYNTHVAL".into()],
            vec![format!("{flag}-file=SYNTHVAL-file")],
        ];
        for form in forms {
            let extra: Vec<&str> = form.iter().map(String::as_str).collect();
            let o = ctl(
                &sync_args(from.to_str().unwrap(), to.to_str().unwrap(), PREFIX, &extra),
                b"",
            );
            let e = text(&o.stderr);
            assert_eq!(o.status.code(), Some(2), "{flag}: {e}");
            assert!(e.contains(&format!("{flag} is refused")), "{flag}: {e}");
            assert!(o.stdout.is_empty());
        }
    }
}

/// C9: `--check` prints each of its six states for a constructed case, with
/// names only, exits 1 on drift, and writes nothing at either end.
#[test]
fn check_prints_each_state() {
    let (src, dst) = (Node::new(), Node::new());
    let p = |s: &str| format!("{PREFIX}/{s}");
    for s in ["ahead", "same", "behind", "retired"] {
        src.store_secret(&p(s), &value(s), me());
    }
    let backup = src.backup("source.vault");
    src.store_secret(&p("ahead"), &value("ahead-2"), me());
    src.store_secret(&p("absent"), &value("absent"), me());
    synced(&src, &dst, &[]);
    // The source restored from before `ahead` 2 and `absent`: an accepted
    // sync confirms the rest at incarnation 2.
    let src2 = src.restored(&backup);
    synced(&src2, &dst, &["--accept-source-incarnation", "2"]);
    src2.store_secret(&p("behind"), &value("behind-2"), me());
    src2.retire(&p("retired"));
    dst.store_secret(&p("local"), &value("local"), me());
    let (s0, d0) = (src2.manifest(), dst.manifest());
    let o = sync(&src2, &dst, &["--check"]);
    let (code, states) = check(&src2, &dst);
    assert_eq!(code, 1);
    let want: BTreeMap<String, String> = [
        ("absent", "absent-at-source"),
        ("ahead", "ahead-of-source"),
        ("behind", "behind"),
        ("local", "local-no-provenance"),
        ("retired", "retired-at-source"),
        ("same", "same"),
    ]
    .iter()
    .map(|(k, v)| (p(k), v.to_string()))
    .collect();
    assert_eq!(states, want);
    let out = text(&o.stdout);
    assert_eq!(out.lines().count(), 6, "{out}");
    assert!(o.stderr.is_empty(), "{}", text(&o.stderr));
    assert_eq!(
        (src2.manifest(), dst.manifest()),
        (s0, d0),
        "--check writes nothing"
    );
}

/// `--check` exits 0 when every path is `same`, 1 when one is not, and
/// leaves both vault counters and the target provenance as they were.
#[test]
fn check_exit_codes_and_it_writes_nothing() {
    let (src, dst) = (Node::new(), Node::new());
    let a = "/x/staging/a";
    src.store_secret(a, &value("a"), me());
    let (code, states) = check(&src, &dst);
    assert_eq!((code, states[a].as_str()), (1, "behind"));
    synced(&src, &dst, &[]);
    let (s0, d0) = (src.manifest(), dst.manifest());
    let (code, states) = check(&src, &dst);
    assert_eq!((code, states[a].as_str()), (0, "same"));
    assert_eq!((src.manifest(), dst.manifest()), (s0.clone(), d0.clone()));
    src.store_secret(a, &value("a2"), me());
    let s1 = src.manifest();
    let (code, _) = check(&src, &dst);
    assert_eq!(code, 1);
    assert_eq!((src.manifest(), dst.manifest()), (s1, d0));
}

/// `--check` against a target that cannot be reached exits non-zero, names
/// the socket, and prints no state.
#[test]
fn check_against_an_unreachable_target_names_the_socket() {
    let src = Node::new();
    src.store_secret("/x/staging/a", &value("a"), me());
    let gone = src.dir.path().join("no-such-target.sock");
    let o = ctl(
        &sync_args(src.sock(), gone.to_str().unwrap(), PREFIX, &["--check"]),
        b"",
    );
    let e = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{e}");
    assert!(e.contains(gone.to_str().unwrap()), "{e}");
    assert!(o.stdout.is_empty(), "{}", text(&o.stdout));
}

#[path = "secret_sync_process/hash_entries.rs"]
mod hash_entries;
