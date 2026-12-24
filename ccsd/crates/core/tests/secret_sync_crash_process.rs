//! Crashes in the middle of `ccsd-ctl secret sync` (ADR 0041 "Exchange",
//! feature `ccsd-secret-sync-between-stores`). Evidence tier: advisory, "local
//! two-process", ONE UID.
//!
//! REAL: two `ccsd` daemons on two store directories with the software-sealed
//! development vault (feature `test-software-seal`), and `ccsd-ctl`. The
//! binaries are built with the test-only feature `test-kill-at-step`: when
//! `CCSD_TEST_KILL_AT` names a step, the process SIGKILLs itself there. The
//! steps are [`ccsd_core::runtime::SYNC_KILL_POINTS`], and [`KILL_TABLE`] maps
//! each one to the test that kills there. Where a test plays a `ccsd-ctl` that
//! dies, it drives the sync wire itself ([`Wire`]) and drops the connection.
//! The test reads the vault counter and the provenance table from the
//! plaintext manifest of `vault.db`, and the audit records from the journal.
//!
//! Each case starts from one done sync of A, B and C at version 1, then the
//! source stores A and B at version 2 and retires C. The sync under test
//! installs two values and retires one path.
//!
//! - `a_kill_before_the_target_commit_record_changes_nothing`
//! - `a_kill_after_the_target_commit_record_rolls_forward`
//! - `a_source_kill_after_its_export_record_changes_nothing_at_the_target`
//! - `a_ctl_that_dies_between_export_and_import_changes_nothing`
//! - `a_target_restart_between_offer_and_import_refuses_the_import`
//! - `target_audit_survives_a_kill_after_the_commit_record`
//! - `the_kill_table_covers_every_sync_kill_point`
//!
//! NOT PROVEN: a power cut (a SIGKILL leaves the page cache), a second UID or
//! host, a real ssh tunnel.

#![cfg(feature = "test-software-seal")]
#![cfg(feature = "test-kill-at-step")]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use ccsd_core::audit::{Action as AuditAction, AuditRecord};
use ccsd_core::codec::{self, Fields};
use ccsd_core::journal::{replay_readonly, Event, VAULT_SYNC_IMPORT};
use ccsd_core::runtime::{secret_name_digest, sync_key_hash, verify_audit_trail, SYNC_KILL_POINTS};
use ccsd_protocol::sync_wire::{
    SyncCommittedWire, SyncEntryWire, SyncExportWire, SyncExportedWire, SyncImportWire,
    SyncOfferRequestWire, SyncOfferWire, SYNC_ENTRY_RETIRE, SYNC_ENTRY_VALUE, SYNC_EXPORT_RUN,
    SYNC_OFFER_NEW,
};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use support::LISTEN_WAIT;

const KILL: &str = "CCSD_TEST_KILL_AT";
const PREFIX: &str = "/env/staging";
const A: &str = "/env/staging/a";
const B: &str = "/env/staging/b";
const C: &str = "/env/staging/c";
const MARKER: &[u8] = b"SYNTH-SYNCCRASH";

/// Every sync kill point and the test that kills there.
const KILL_TABLE: [(&str, &str); 5] = [
    (
        "sync_source_after_export_record",
        "a_source_kill_after_its_export_record_changes_nothing_at_the_target",
    ),
    (
        "sync_target_after_stage",
        "a_kill_before_the_target_commit_record_changes_nothing",
    ),
    (
        "sync_target_before_commit_record",
        "a_kill_before_the_target_commit_record_changes_nothing",
    ),
    (
        "sync_target_after_commit_record",
        "a_kill_after_the_target_commit_record_rolls_forward",
    ),
    (
        "sync_target_before_entry_audit",
        "target_audit_survives_a_kill_after_the_commit_record",
    ),
];

/// The kill points before the target's commit record is durable.
const BEFORE_COMMIT: [&str; 2] = [
    "sync_target_after_stage",
    "sync_target_before_commit_record",
];

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn value(tag: &str) -> Vec<u8> {
    let mut v = MARKER.to_vec();
    v.extend_from_slice(format!("-{tag}-7c1e").as_bytes());
    v
}

fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("ssc-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

/// One `ccsd` on the store `dir/s`, listening on `dir/core.sock`.
struct Ccsd {
    dir: PathBuf,
    socket: PathBuf,
    store_id: Option<String>,
    child: Option<Child>,
}

impl Ccsd {
    fn new(dir: &Path) -> Ccsd {
        Ccsd {
            dir: dir.to_path_buf(),
            socket: dir.join("core.sock"),
            store_id: None,
            child: None,
        }
    }

    fn store(&self) -> PathBuf {
        self.dir.join("s")
    }

    fn sock(&self) -> &str {
        self.socket.to_str().unwrap()
    }

    /// Starts the daemon, creating the store on the first start. `admin`
    /// names this UID an administrator.
    fn start(&mut self, admin: bool) {
        self.start_with(admin, None);
    }

    /// As [`Ccsd::start`], with `CCSD_TEST_KILL_AT` set to `kill_at`.
    fn start_with(&mut self, admin: bool, kill_at: Option<&str>) {
        let _ = std::fs::remove_file(&self.socket);
        let uid = me().to_string();
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(&self.socket)
            .args(["--allow-uid", &uid, "--responder", &uid])
            .args(["--test-software-seal", "--store"])
            .arg(self.store());
        match &self.store_id {
            Some(id) => cmd.args(["--store-id", id]),
            None => cmd.arg("--create-store"),
        };
        if admin {
            cmd.args(["--admin", &uid]);
        }
        cmd.env_clear();
        if let Some(k) = kill_at {
            cmd.env(KILL, k);
        }
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start ccsd");
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        std::thread::spawn(move || {
            let mut said = String::new();
            let mut line = String::new();
            let mut id = None;
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                said.push_str(&line);
                if line.contains("created store") {
                    id = line.trim().rsplit(' ').next().map(str::to_string);
                }
                if line.contains("listening on") {
                    let _ = tx.send(Ok(id.clone()));
                }
                line.clear();
            }
            let _ = tx.send(Err(said));
        });
        match rx.recv_timeout(LISTEN_WAIT) {
            Ok(Ok(id)) => {
                if self.store_id.is_none() {
                    self.store_id = Some(id.expect("a created store line"));
                }
                self.child = Some(child);
                // An unclean earlier life leaves the store to reconcile.
                let _ = call(&self.socket, Message::ConfirmReconcile);
            }
            Ok(Err(said)) => panic!("ccsd did not start: {said}"),
            Err(_) => {
                let _ = child.kill();
                panic!("ccsd did not listen in time");
            }
        }
    }

    /// Stops the daemon with SIGTERM and waits for it.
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
}

impl Ccsd {
    /// Waits until the daemon killed itself at its kill point.
    fn wait_dead(&mut self) {
        let mut child = self.child.take().expect("running");
        let deadline = Instant::now() + LISTEN_WAIT;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                use std::os::unix::process::ExitStatusExt;
                assert_eq!(status.signal(), Some(libc::SIGKILL), "{status}");
                return;
            }
            assert!(
                Instant::now() < deadline,
                "ccsd did not die at its kill point"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn store_id_bytes(&self) -> [u8; 16] {
        let h = self.store_id.as_ref().unwrap();
        let mut out = [0u8; 16];
        for (i, o) in out.iter_mut().enumerate() {
            *o = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).unwrap();
        }
        out
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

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

/// Runs `ccsd-ctl` with `input` on standard input. Neither output may hold a
/// value.
fn ctl(args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
        .args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run ccsd-ctl");
    let mut stdin = child.stdin.take().unwrap();
    let _ = stdin.write_all(input);
    drop(stdin);
    let o = child.wait_with_output().expect("ccsd-ctl ends");
    for out in [&o.stdout, &o.stderr] {
        assert!(
            !out.windows(MARKER.len()).any(|w| w == MARKER),
            "an output holds a value (not shown)"
        );
    }
    o
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn store_secret(c: &Ccsd, path: &str, v: &[u8]) {
    let uid = me().to_string();
    let mut input = v.to_vec();
    input.push(b'\n');
    let o = ctl(
        &[
            "--socket",
            c.sock(),
            "secret",
            "store",
            "--path",
            path,
            "--owner-uid",
            &uid,
        ],
        &input,
    );
    assert!(o.status.success(), "secret store: {}", text(&o.stderr));
}

fn retire(c: &Ccsd, path: &str) -> Output {
    ctl(
        &["--socket", c.sock(), "secret", "retire", "--path", path],
        b"",
    )
}

/// A Development policy that lets this UID release each of `paths`.
fn apply_policy(c: &Ccsd, paths: &[&str]) {
    let file = c.dir.join("policy.json");
    let list: Vec<String> = paths.iter().map(|p| format!("\"{p}\"")).collect();
    std::fs::write(
        &file,
        format!(
            r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[
{{"id":"rel","kind":"allow","actions":["release"],"uids":[{}],"paths":[{}],
"tiers":[0],"delivery_modes":["socket-release"]}}]}}"#,
            c.store_id.as_ref().unwrap(),
            me(),
            list.join(",")
        ),
    )
    .unwrap();
    let o = ctl(
        &[
            "--socket",
            c.sock(),
            "policy",
            "apply",
            file.to_str().unwrap(),
        ],
        b"",
    );
    assert!(o.status.success(), "policy apply: {}", text(&o.stderr));
}

/// What `SecretRelease` of `path` answers: the value, or the refusal reason.
fn release(c: &Ccsd, path: &str) -> Result<Vec<u8>, String> {
    match call(&c.socket, Message::SecretRelease { path: path.into() }) {
        Message::SecretReleased { secret, .. } => Ok(secret.expose().to_vec()),
        Message::RuntimeRefused { reason, .. } => Err(reason),
        other => Err(format!("message type {}", other.message_type())),
    }
}

fn assert_released(c: &Ccsd, path: &str, want: &[u8]) {
    match release(c, path) {
        Ok(v) => assert!(v == want, "{path}: the bytes differ (not shown)"),
        Err(e) => panic!("{path}: not released: {e}"),
    }
}

fn assert_unknown(c: &Ccsd, path: &str) {
    assert_eq!(
        release(c, path).map(|_| ()),
        Err("unknown secret".into()),
        "{path}"
    );
}

/// One provenance row of the manifest: path, source store, source
/// incarnation, source version, state (1 active, 2 retired), synced
/// incarnation, changed at.
type Prov = (String, [u8; 16], u64, u64, u64, u64, u64);

/// One vault entry of the manifest: path, version, state (1 active, 2
/// retired) and whether its ciphertext is gone.
type Ent = (String, u64, u64, bool);

/// The vault counter and the provenance table from the plaintext manifest of
/// `store/vault.db`. No value is in the manifest.
fn manifest(store: &Path) -> (u64, Vec<Prov>) {
    let (counter, rows, _) = manifest_full(store);
    (counter, rows)
}

/// As [`manifest`], with the entries.
fn manifest_full(store: &Path) -> (u64, Vec<Prov>, Vec<Ent>) {
    let bytes = std::fs::read(store.join(ccsd_core::vault::VAULT_FILE)).unwrap();
    let len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    let value = codec::decode_canonical(&bytes[12..12 + len], bytes.len()).unwrap();
    let mut f = Fields::new(&value).unwrap();
    let _format = f.u64().unwrap();
    let _store: [u8; 16] = f.fixed().unwrap();
    let _incarnation = f.u64().unwrap();
    let counter = f.u64().unwrap();
    let _kek_epoch = f.u64().unwrap();
    let mut list = f.array(4096).unwrap();
    let mut entries = Vec::new();
    while list.remaining() > 0 {
        let mut e = Fields::new(list.next_value().unwrap()).unwrap();
        let _id: [u8; 16] = e.fixed().unwrap();
        let path = e.text(4096).unwrap().to_string();
        let version = e.u64().unwrap();
        let _tier = e.u64().unwrap();
        let _owner = e.u64().unwrap();
        let _provider = e.text(4096).unwrap();
        let state = e.u64().unwrap();
        let _created = e.u64().unwrap();
        let _dek = e.blob(1 << 20).unwrap();
        let _nonce = e.blob(1 << 20).unwrap();
        let gone = e.blob(1 << 20).unwrap().is_empty();
        entries.push((path, version, state, gone));
    }
    let mut rows = Vec::new();
    if f.peek().is_some() {
        let _anchor = f.next_value().unwrap();
    }
    if f.peek().is_some() {
        let mut list = f.array(4096).unwrap();
        while list.remaining() > 0 {
            let mut r = Fields::new(list.next_value().unwrap()).unwrap();
            rows.push((
                r.text(4096).unwrap().to_string(),
                r.fixed().unwrap(),
                r.u64().unwrap(),
                r.u64().unwrap(),
                r.u64().unwrap(),
                r.u64().unwrap(),
                r.u64().unwrap(),
            ));
        }
    }
    (counter, rows, entries)
}

fn sync(src: &Ccsd, dst: &Ccsd, extra: &[&str]) -> Output {
    let uid = me().to_string();
    let mut args = vec![
        "secret",
        "sync",
        "--from-socket",
        src.sock(),
        "--to-socket",
        dst.sock(),
        "--prefix",
        PREFIX,
        "--owner-uid",
        &uid,
    ];
    args.extend_from_slice(extra);
    ctl(&args, b"")
}

/// A two-store set: A, B and C synced at version 1, then A and B stored at
/// version 2 and C retired at the source.
struct Pair {
    _dirs: (tempfile::TempDir, tempfile::TempDir),
    src: Ccsd,
    dst: Ccsd,
    /// The target's counter and provenance after the first sync.
    old: (u64, Vec<Prov>),
}

impl Pair {
    fn ready(tag: &str) -> Pair {
        let ds = private_dir(&format!("{tag}-src"));
        let dt = private_dir(&format!("{tag}-dst"));
        let mut src = Ccsd::new(ds.path());
        let mut dst = Ccsd::new(dt.path());
        src.start(true);
        dst.start(true);
        assert_eq!(call(&dst.socket, Message::VaultInit), Message::ControlOk);
        apply_policy(&dst, &[A, B, C]);
        for p in [A, B, C] {
            store_secret(&src, p, &value(&format!("{p}-1")));
        }
        let o = sync(&src, &dst, &[]);
        assert!(o.status.success(), "first sync: {}", text(&o.stderr));
        assert!(text(&o.stdout).contains("3 installed, 0 retired"));
        store_secret(&src, A, &value(&format!("{A}-2")));
        store_secret(&src, B, &value(&format!("{B}-2")));
        let o = retire(&src, C);
        assert!(o.status.success(), "source retire: {}", text(&o.stderr));
        let old = manifest(&dst.store());
        assert_eq!(old.1.len(), 3);
        let p = Pair {
            _dirs: (ds, dt),
            src,
            dst,
            old,
        };
        p.assert_old();
        p
    }

    /// Every path at its old value and its old provenance.
    fn assert_old(&self) {
        for p in [A, B, C] {
            assert_released(&self.dst, p, &value(&format!("{p}-1")));
        }
        assert_eq!(manifest(&self.dst.store()), self.old, "the target changed");
    }

    /// Every path at its new value and its new provenance.
    fn assert_new(&self) {
        assert_released(&self.dst, A, &value(&format!("{A}-2")));
        assert_released(&self.dst, B, &value(&format!("{B}-2")));
        assert_unknown(&self.dst, C);
        let (counter, rows) = manifest(&self.dst.store());
        assert_eq!(counter, self.old.0 + 1, "one commit");
        let src = self.src.store_id_bytes();
        let state: BTreeMap<&str, (u64, u64, u64)> = rows
            .iter()
            .map(|r| {
                assert_eq!(r.1, src);
                (r.0.as_str(), (r.3, r.4, r.6))
            })
            .collect();
        assert_eq!(
            state,
            BTreeMap::from([
                (A, (2, 1, counter)),
                (B, (2, 1, counter)),
                (C, (1, 2, counter)),
            ])
        );
        // `--check` agrees: every path is the same.
        let o = sync(&self.src, &self.dst, &["--check"]);
        assert_eq!(o.status.code(), Some(0), "check: {}", text(&o.stdout));
        assert_eq!(
            text(&o.stdout),
            format!("{A} same\n{B} same\n{C} same\n"),
            "check"
        );
    }

    /// Restarts the target with `kill_at` armed.
    fn arm_target(&mut self, kill_at: &str) {
        self.dst.stop();
        self.dst.start_with(true, Some(kill_at));
    }
}

/// The sync wire, driven by hand: what `ccsd-ctl secret sync` sends.
struct Wire {
    stream: UnixStream,
}

impl Wire {
    fn open(c: &Ccsd) -> Wire {
        let stream = UnixStream::connect(&c.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(300)))
            .unwrap();
        Wire { stream }
    }

    fn send(&mut self, message: Message) -> std::io::Result<()> {
        write_frame(
            &mut self.stream,
            &Frame {
                request_id: [5; 16],
                message,
            },
        )
        .map_err(|e| std::io::Error::other(format!("{e:?}")))
    }

    fn recv(&mut self) -> Result<Message, String> {
        read_frame(&mut self.stream)
            .map(|f| f.message)
            .map_err(|e| format!("{e:?}"))
    }

    fn call(&mut self, message: Message) -> Result<Message, String> {
        self.send(message).map_err(|e| e.to_string())?;
        self.recv()
    }
}

fn reason(m: Message) -> String {
    match m {
        Message::RuntimeRefused { reason, .. } => reason,
        other => format!("message type {}", other.message_type()),
    }
}

fn offer(dst: &Ccsd) -> SyncOfferWire {
    match Wire::open(dst).call(Message::SyncOfferRequest {
        request: SyncOfferRequestWire {
            prefix: PREFIX.into(),
            mode: SYNC_OFFER_NEW,
            key_hash: [0; 32],
        },
    }) {
        Ok(Message::SyncOffer { offer }) => offer,
        other => panic!("no offer: {:?}", other.map(reason)),
    }
}

/// The source's export of `offer`. `Err` when the connection ends first.
fn export(
    src: &Ccsd,
    offer: &SyncOfferWire,
) -> Result<(SyncExportedWire, Vec<SyncEntryWire>), String> {
    let mut w = Wire::open(src);
    let header = w.call(Message::SyncExport {
        export: SyncExportWire {
            offer: offer.clone(),
            prefix: PREFIX.into(),
            revive: Vec::new(),
            mode: SYNC_EXPORT_RUN,
            bundle: Vec::new(),
        },
    })?;
    let exported = match header {
        Message::SyncExported { exported } => exported,
        other => return Err(reason(other)),
    };
    let mut entries = Vec::new();
    for _ in 0..exported.count {
        match w.recv()? {
            Message::SyncEntry { entry } => entries.push(entry),
            other => return Err(reason(other)),
        }
    }
    Ok((exported, entries))
}

fn import_begin(
    w: &mut Wire,
    key_hash: [u8; 32],
    exported: &SyncExportedWire,
    count: usize,
) -> Result<(), String> {
    match w.call(Message::SyncImport {
        import: SyncImportWire {
            key_hash,
            source_store_id: exported.store_id,
            source_incarnation: exported.incarnation,
            sender_public: exported.sender_public.clone(),
            owner_uid: me(),
            adopt: false,
            accept_source_incarnation: 0,
            revive: Vec::new(),
            count: count as u64,
        },
    })? {
        Message::ControlOk => Ok(()),
        other => Err(reason(other)),
    }
}

/// Imports and commits the whole export on one connection, as `ccsd-ctl`.
fn import(
    dst: &Ccsd,
    key_hash: [u8; 32],
    exported: &SyncExportedWire,
    entries: Vec<SyncEntryWire>,
) -> Result<SyncCommittedWire, String> {
    let mut w = Wire::open(dst);
    import_begin(&mut w, key_hash, exported, entries.len())?;
    for entry in entries {
        match w.call(Message::SyncEntry { entry })? {
            Message::ControlOk => {}
            other => return Err(reason(other)),
        }
    }
    match w.call(Message::SyncCommit { key_hash })? {
        Message::SyncCommitted { committed } => Ok(committed),
        other => Err(reason(other)),
    }
}

/// A `ccsd-ctl secret sync` the target's kill point cuts off.
fn sync_cut_off(p: &mut Pair) {
    let o = sync(&p.src, &p.dst, &[]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o.stdout));
    assert!(o.stdout.is_empty(), "{}", text(&o.stdout));
    p.dst.wait_dead();
    p.dst.start(true);
}

fn rerun(p: &Pair, want: &str) {
    let o = sync(&p.src, &p.dst, &[]);
    assert!(o.status.success(), "re-run: {}", text(&o.stderr));
    assert!(text(&o.stdout).contains(want), "{}", text(&o.stdout));
}

/// What the target's journal holds of sync imports: each commit record's owed
/// count, and the per-path records after it as (name digest, source version,
/// kind) with how often each was written.
type Commits = Vec<(u64, BTreeMap<([u8; 32], u64, u8), usize>)>;

fn target_audit(store: &Path) -> Commits {
    let mut out: Commits = Vec::new();
    replay_readonly(&store.join("journal.log"), |event, a| {
        let Some(a) = a else { return Ok(()) };
        let r = AuditRecord::decode(&a.bytes).unwrap();
        match event {
            Event::VaultCommit { kind, .. } if *kind == VAULT_SYNC_IMPORT => {
                assert_eq!(r.action, AuditAction::SyncImport as u8);
                let owed = u64::from_be_bytes(r.session_id[..8].try_into().unwrap());
                out.push((owed, BTreeMap::new()));
            }
            Event::AuditOnly { .. } if r.action == AuditAction::SyncEntry as u8 => {
                let version = u64::from_be_bytes(r.session_id[..8].try_into().unwrap());
                let last = out.last_mut().expect("an entry record after a commit");
                *last
                    .1
                    .entry((r.detail, version, r.session_id[8]))
                    .or_default() += 1;
            }
            _ => {}
        }
        Ok(())
    })
    .unwrap();
    out
}

fn expected(rows: &[(&str, u64, u8)]) -> BTreeMap<([u8; 32], u64, u8), usize> {
    rows.iter()
        .map(|(p, v, k)| ((secret_name_digest(p), *v, *k), 1))
        .collect()
}

/// One signed commit record and one per installed or retired path, for both
/// imports, and the whole trail verifies.
fn assert_target_audit(p: &mut Pair) {
    p.dst.stop();
    let store = p.dst.store();
    verify_audit_trail(&store.join("journal.log")).expect("the signed trail verifies");
    let commits = target_audit(&store);
    let first = expected(&[
        (A, 1, SYNC_ENTRY_VALUE),
        (B, 1, SYNC_ENTRY_VALUE),
        (C, 1, SYNC_ENTRY_VALUE),
    ]);
    let second = expected(&[
        (A, 2, SYNC_ENTRY_VALUE),
        (B, 2, SYNC_ENTRY_VALUE),
        (C, 1, SYNC_ENTRY_RETIRE),
    ]);
    assert_eq!(commits, vec![(3, first), (3, second)]);
    p.dst.start(true);
}

#[test]
fn a_kill_before_the_target_commit_record_changes_nothing() {
    for point in BEFORE_COMMIT {
        let mut p = Pair::ready(&point[12..]);
        p.arm_target(point);
        sync_cut_off(&mut p);
        p.assert_old();
        assert!(
            !p.dst
                .store()
                .join(ccsd_core::vault::VAULT_NEW_FILE)
                .exists(),
            "{point}: a leftover new vault file"
        );
        // `--check` still sees the old provenance: behind.
        let o = sync(&p.src, &p.dst, &["--check"]);
        assert_eq!(o.status.code(), Some(1), "{point}");
        assert_eq!(
            text(&o.stdout),
            format!("{A} behind\n{B} behind\n{C} retired-at-source\n"),
            "{point}"
        );
        rerun(&p, "2 installed, 1 retired");
        p.assert_new();
    }
}

#[test]
fn a_kill_after_the_target_commit_record_rolls_forward() {
    let mut p = Pair::ready("forward");
    p.arm_target("sync_target_after_commit_record");
    sync_cut_off(&mut p);
    p.assert_new();
    // Nothing is left to do.
    rerun(&p, "0 installed, 0 retired");
    p.assert_new();
}

#[test]
fn a_source_kill_after_its_export_record_changes_nothing_at_the_target() {
    let mut p = Pair::ready("source");
    p.src.stop();
    p.src
        .start_with(true, Some("sync_source_after_export_record"));
    let first = offer(&p.dst);
    let cut = export(&p.src, &first);
    assert!(cut.is_err(), "the source answered a frame");
    p.src.wait_dead();
    p.assert_old();

    p.src.start(true);
    let second = offer(&p.dst);
    assert_ne!(second.public_key, first.public_key, "a new one-time key");
    let (exported, entries) = export(&p.src, &second).expect("export");
    // The first offer was replaced by the second.
    let mut w = Wire::open(&p.dst);
    assert_eq!(
        import_begin(
            &mut w,
            sync_key_hash(&first.public_key),
            &exported,
            entries.len()
        ),
        Err("sync offer expired".into())
    );
    drop(w);
    let done = import(
        &p.dst,
        sync_key_hash(&second.public_key),
        &exported,
        entries,
    )
    .expect("the re-run commits");
    assert_eq!((done.installed, done.retired), (2, 1));
    p.assert_new();
}

#[test]
fn a_ctl_that_dies_between_export_and_import_changes_nothing() {
    let mut p = Pair::ready("ctl");
    // Dies with every frame read and nothing sent to the target.
    let o = offer(&p.dst);
    let (exported, entries) = export(&p.src, &o).expect("export");
    assert_eq!(entries.len(), 3);
    drop(entries);
    p.assert_old();
    // Dies in the middle of the import: one entry staged, no commit.
    let o = offer(&p.dst);
    let (exported2, entries) = export(&p.src, &o).expect("export");
    {
        let mut w = Wire::open(&p.dst);
        import_begin(
            &mut w,
            sync_key_hash(&o.public_key),
            &exported2,
            entries.len(),
        )
        .unwrap();
        let first = entries.into_iter().next().unwrap();
        assert_eq!(
            w.call(Message::SyncEntry { entry: first }),
            Ok(Message::ControlOk)
        );
    }
    let _ = exported;
    p.assert_old();
    rerun(&p, "2 installed, 1 retired");
    p.assert_new();
    assert_target_audit(&mut p);
}

#[test]
fn a_target_restart_between_offer_and_import_refuses_the_import() {
    let mut p = Pair::ready("restart");
    let o = offer(&p.dst);
    let (exported, entries) = export(&p.src, &o).expect("export");
    p.dst.stop();
    p.dst.start(true);
    assert_eq!(
        import(&p.dst, sync_key_hash(&o.public_key), &exported, entries),
        Err("sync offer expired".into())
    );
    p.assert_old();
    rerun(&p, "2 installed, 1 retired");
    p.assert_new();
}

#[test]
fn target_audit_survives_a_kill_after_the_commit_record() {
    // A sync with no crash.
    let mut p = Pair::ready("audit-ok");
    rerun(&p, "2 installed, 1 retired");
    assert_target_audit(&mut p);
    // Killed right after the commit record, before the file is installed, and
    // after it, before any per-path record: the start writes what is owed.
    for point in [
        "sync_target_after_commit_record",
        "sync_target_before_entry_audit",
    ] {
        let mut p = Pair::ready(&point[12..]);
        p.arm_target(point);
        sync_cut_off(&mut p);
        p.assert_new();
        assert_target_audit(&mut p);
        // A second restart owes nothing more.
        p.dst.stop();
        p.dst.start(true);
        assert_target_audit(&mut p);
    }
}

#[test]
fn the_kill_table_covers_every_sync_kill_point() {
    let table: BTreeSet<&str> = KILL_TABLE.iter().map(|k| k.0).collect();
    let compiled: BTreeSet<&str> = SYNC_KILL_POINTS.iter().copied().collect();
    assert_eq!(table, compiled);
    assert_eq!(table.len(), KILL_TABLE.len(), "a point is listed twice");
    // Each named test exists in this file.
    let me = include_str!("secret_sync_crash_process.rs");
    for (_, test) in KILL_TABLE {
        assert!(me.contains(&format!("fn {test}(")), "{test}");
    }
    for point in BEFORE_COMMIT {
        assert!(table.contains(point));
    }
}
