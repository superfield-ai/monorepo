//! `ccsd-ctl --socket P secret retire --path P` against the shipped `ccsd`
//! (ADR 0041 "`secret retire`", feature `ccsd-secret-sync-between-stores`).
//! Evidence tier: advisory, "local two-process", ONE UID.
//!
//! REAL: the `ccsd` daemon on the software-sealed development vault (feature
//! `test-software-seal`) and `ccsd-ctl` as child processes with an empty
//! environment. The test reads the vault counter and the provenance table from
//! the plaintext manifest of the store's `vault.db`, and never a value.
//!
//! - `retire_marks_the_active_version_retired`: the active version becomes
//!   `Retired`, `SecretRelease` answers `unknown secret`, the vault counter
//!   moves by one, and a restart keeps it so.
//! - `retire_is_refused_by_name_and_changes_nothing`: a non-administrator, a
//!   path with no active static secret (nothing there, and a broker's entry)
//!   and a path under `/ccsd/signing-keys/` are each refused by name, with the
//!   vault counter and the vault file unchanged.
//! - `retire_works_on_a_target_while_the_source_is_stopped`: a synced path is
//!   retired on the target with the source down. Its provenance becomes
//!   retired, and a later sync from the restarted source does not bring it
//!   back.
//!
//! NOT PROVEN: a second UID, a second host or a hardware seal.

#![cfg(feature = "test-software-seal")]

mod support;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use ccsd_core::codec::{self, Fields};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use support::LISTEN_WAIT;

const PREFIX: &str = "/env/staging";
const A: &str = "/env/staging/a";
const B: &str = "/env/staging/b";
const LOCAL: &str = "/env/local";
const BROKER_PATH: &str = "/env/broker";
const SIGNING: &str = "/ccsd/signing-keys/release";
const MARKER: &[u8] = b"SYNTH-RETIRE";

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
        .prefix(&format!("csr-{tag}-"))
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
        let mut child = cmd
            .env_clear()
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

#[test]
fn retire_marks_the_active_version_retired() {
    let d = private_dir("marks");
    let mut c = Ccsd::new(d.path());
    c.start(true);
    apply_policy(&c, &[LOCAL]);
    store_secret(&c, LOCAL, &value("local-1"));
    assert_released(&c, LOCAL, &value("local-1"));
    let (before, _) = manifest(&c.store());

    let o = retire(&c, LOCAL);
    assert!(o.status.success(), "retire: {}", text(&o.stderr));
    assert_eq!(text(&o.stdout), format!("retired {LOCAL} version 1\n"));
    assert_unknown(&c, LOCAL);
    assert_eq!(manifest(&c.store()).0, before + 1, "one vault commit");
    // The version is listed as Retired, not removed.
    let (_, _, entries) = manifest_full(&c.store());
    let mine: Vec<&Ent> = entries.iter().filter(|e| e.0 == LOCAL).collect();
    assert_eq!(mine.len(), 1, "{entries:?}");
    assert_eq!(
        (mine[0].1, mine[0].2, mine[0].3),
        (1, 2, true),
        "Retired and erased"
    );
    // A second retire finds nothing active.
    let o = retire(&c, LOCAL);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).contains("no active static secret"));

    c.stop();
    c.start(true);
    assert_unknown(&c, LOCAL);
    assert_eq!(manifest(&c.store()).0, before + 1);
}

#[test]
fn retire_is_refused_by_name_and_changes_nothing() {
    let d = private_dir("refused");
    let mut c = Ccsd::new(d.path());
    c.start(true);
    apply_policy(&c, &[LOCAL]);
    store_secret(&c, LOCAL, &value("local-1"));
    let uid = me().to_string();
    let o = ctl(
        &[
            "--socket",
            c.sock(),
            "vault",
            "import",
            "--path",
            BROKER_PATH,
            "--owner-uid",
            &uid,
            "--tier",
            "1",
            "--provider",
            "melt-pg",
        ],
        b"SYNTH-RETIRE-broker\n",
    );
    assert!(o.status.success(), "vault import: {}", text(&o.stderr));
    let vault = |c: &Ccsd| std::fs::read(c.store().join(ccsd_core::vault::VAULT_FILE)).unwrap();
    let before = (manifest(&c.store()).0, vault(&c));

    for (path, fault) in [
        ("/env/nothing", "no active static secret"),
        (BROKER_PATH, "no active static secret"),
        (SIGNING, "BadName"),
    ] {
        let o = retire(&c, path);
        let e = text(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{path}: {e}");
        assert!(o.stdout.is_empty(), "{path}");
        assert!(e.contains(fault), "{path}: no {fault:?} in {e}");
        assert_eq!((manifest(&c.store()).0, vault(&c)), before, "{path}");
    }

    // The same store with no --admin for this UID.
    c.stop();
    c.start(false);
    let o = retire(&c, LOCAL);
    let e = text(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{e}");
    assert!(e.contains("is not an administrator"), "{e}");
    assert_eq!((manifest(&c.store()).0, vault(&c)), before);
    assert_released(&c, LOCAL, &value("local-1"));
}

#[test]
fn retire_works_on_a_target_while_the_source_is_stopped() {
    let ds = private_dir("src");
    let dt = private_dir("dst");
    let mut src = Ccsd::new(ds.path());
    let mut dst = Ccsd::new(dt.path());
    src.start(true);
    dst.start(true);
    assert_eq!(call(&dst.socket, Message::VaultInit), Message::ControlOk);
    apply_policy(&dst, &[A, B]);
    store_secret(&src, A, &value("a-1"));
    store_secret(&src, B, &value("b-1"));
    let o = sync(&src, &dst, &[]);
    assert!(o.status.success(), "sync: {}", text(&o.stderr));
    assert_released(&dst, A, &value("a-1"));
    assert_released(&dst, B, &value("b-1"));
    let (_, rows) = manifest(&dst.store());
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r.4 == 1), "{rows:?}");

    // The source is down: a partition. The operator retires at the target.
    src.stop();
    let (counter, _) = manifest(&dst.store());
    let o = retire(&dst, A);
    assert!(o.status.success(), "retire: {}", text(&o.stderr));
    assert_unknown(&dst, A);
    assert_released(&dst, B, &value("b-1"));
    let (after, rows) = manifest(&dst.store());
    assert_eq!(after, counter + 1);
    let a = rows.iter().find(|r| r.0 == A).expect("A keeps provenance");
    assert_eq!(a.4, 2, "A's provenance is retired: {a:?}");
    assert_eq!(a.6, after, "changed at the retire");
    assert_eq!(rows.iter().find(|r| r.0 == B).unwrap().4, 1);

    // The source comes back still holding A active. A sync does not bring A
    // back without --revive.
    src.start(true);
    let o = sync(&src, &dst, &[]);
    assert!(o.status.success(), "re-sync: {}", text(&o.stderr));
    assert!(
        text(&o.stdout).contains("0 installed, 0 retired"),
        "{}",
        text(&o.stdout)
    );
    assert_unknown(&dst, A);
    assert_released(&dst, B, &value("b-1"));
    let (_, again) = manifest(&dst.store());
    assert_eq!(again.iter().find(|r| r.0 == A).unwrap().4, 2);
}
