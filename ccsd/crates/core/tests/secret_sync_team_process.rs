//! `ccsd-ctl secret sync` from a team-mode source (ADR 0041, ADR 0001 action
//! `Export`), with the shipped `ccsd`, `ccsd-ctl` and `ccsd-approver`.
//!
//! A team-mode source exports only under an `Export` bundle signed by its
//! quorum for this exact run: the target store ID, the target incarnation,
//! the recipient key hash of the target's one-time key, and the exact (path,
//! version) list. The run is two invocations: `--request-out DIR` writes the
//! request, the approvers sign it, and `--bundle FILE` exports and imports.
//!
//! Where a refusal can only be reached by a client that is not `ccsd-ctl`
//! (a swapped recipient key, a bundle shown to another target), the test
//! sends the `SyncExport` frame itself, as a hostile client would.
//!
//! Honest scope: approver keys are software keys in files, and the
//! approvers, the operator and both daemons run as one host UID on one host.
//! The target's clock is moved ahead with the test-only
//! `CCSD_TEST_CLOCK_SKEW_FILE` (feature `test-sync-knobs`).

#![cfg(feature = "test-software-seal")]
#![cfg(feature = "test-sync-knobs")]

mod support;

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::approval::{ApprovalRequest, Bundle};
use ccsd_protocol::sync_wire::{SyncExportWire, SyncOfferRequestWire, SyncOfferWire};
use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};

const PREFIX: &str = "/x/staging";
const PATHS: [&str; 3] = ["/x/staging/db", "/x/staging/api", "/x/staging/token"];

fn me() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

fn private_dir() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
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

/// A refusal with exit 1 that names `name` on standard error.
fn refused(o: Output, name: &str) -> String {
    assert_eq!(o.status.code(), Some(1), "{}{}", out(&o), err(&o));
    let e = err(&o);
    assert!(e.contains(name), "expected {name} in {e}");
    e
}

/// The value after `name ` in a `name value` line.
fn field(text: &str, name: &str) -> String {
    text.lines()
        .find_map(|l| l.strip_prefix(&format!("{name} ")))
        .unwrap_or_else(|| panic!("no {name} line in {text}"))
        .to_string()
}

struct Ccsd {
    child: Child,
    socket: PathBuf,
    store: PathBuf,
    stderr: Arc<Mutex<String>>,
}

impl Ccsd {
    /// Starts a daemon on `dir` (created on first start). `skew` names the
    /// file whose seconds this daemon's clock runs ahead.
    fn start(dir: &Path, skew: &Path) -> Ccsd {
        Ccsd::open(dir, skew, None)
    }

    /// Starts a daemon on `dir`: a new store, or the store `id` there.
    fn open(dir: &Path, skew: &Path, id: Option<&str>) -> Ccsd {
        let socket = dir.join("core.sock");
        let store = dir.join("s");
        let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
            .arg("--socket")
            .arg(&socket)
            .args(["--allow-uid", &me().to_string()])
            .args(["--admin", &me().to_string()])
            .args(["--test-software-seal", "--store"])
            .arg(&store)
            .args(match id {
                Some(id) => vec!["--store-id", id],
                None => vec!["--create-store"],
            })
            .env_clear()
            .env("CCSD_TEST_CLOCK_SKEW_FILE", skew)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start ccsd");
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
        if rx.recv_timeout(LISTEN_WAIT).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("ccsd did not start: {}", stderr.lock().unwrap());
        }
        Ccsd {
            child,
            socket,
            store,
            stderr,
        }
    }

    fn store_id(&self) -> String {
        let e = self.stderr.lock().unwrap().clone();
        let line = e
            .lines()
            .find(|l| l.contains("created store"))
            .unwrap_or_else(|| panic!("no created store line: {e}"));
        line.rsplit(' ').next().unwrap().to_string()
    }

    fn sock(&self) -> &str {
        self.socket.to_str().unwrap()
    }

    /// The vault counter, read from the manifest body of `vault.db`.
    fn counter(&self) -> u64 {
        let bytes = std::fs::read(self.store.join("vault.db")).unwrap();
        let len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let body: ciborium::Value = ciborium::from_reader(&bytes[12..12 + len]).unwrap();
        match body {
            ciborium::Value::Array(items) => u64::try_from(items[3].as_integer().unwrap()).unwrap(),
            other => panic!("manifest is not an array: {other:?}"),
        }
    }

    fn stop(mut self) {
        self.halt();
    }

    /// Stops the daemon with SIGTERM and waits for it to exit.
    fn halt(&mut self) {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "ccsd did not stop");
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

fn call(socket: &Path, message: Message) -> Message {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    write_frame(
        &mut s,
        &Frame {
            request_id: [9; 16],
            message,
        },
    )
    .unwrap();
    read_frame(&mut s).unwrap().message
}

fn store_secret(c: &Ccsd, path: &str, value: &[u8]) -> u64 {
    match call(
        &c.socket,
        Message::SecretStore {
            owner_uid: me(),
            path: path.into(),
            secret: SecretBytes::new(value.to_vec()),
        },
    ) {
        Message::VaultVersion { version } => version,
        other => panic!("store of {path} refused: {other:?}"),
    }
}

/// What SecretRelease answers for `path`: the value, or `None` when refused.
fn release(c: &Ccsd, path: &str) -> Option<Vec<u8>> {
    match call(&c.socket, Message::SecretRelease { path: path.into() }) {
        Message::SecretReleased { secret, .. } => Some(secret.expose().to_vec()),
        Message::RuntimeRefused { .. } => None,
        other => panic!("unexpected release reply {other:?}"),
    }
}

fn value(path: &str) -> Vec<u8> {
    format!("SYNTHETIC-team-sync-value-of-{path}").into_bytes()
}

struct Team {
    dir: tempfile::TempDir,
    pubkeys: Vec<(String, String)>,
}

impl Team {
    fn new() -> Team {
        let mut t = Team {
            dir: private_dir(),
            pubkeys: Vec::new(),
        };
        for id in ["alice", "bob", "carol"] {
            let key = t.p(&format!("{id}.key"));
            let o = ok(approver(&["keygen", "--id", id, "--key", &key]));
            let (_, pk) = o.lines().next().unwrap().rsplit_once(':').unwrap();
            t.pubkeys.push((id.to_string(), pk.to_string()));
        }
        t
    }

    fn p(&self, name: &str) -> String {
        self.dir.path().join(name).display().to_string()
    }

    fn dir(&self, name: &str) -> String {
        let d = self.p(name);
        std::fs::create_dir(&d).unwrap();
        d
    }

    fn sign(&self, id: &str, dir: &str, op: &str) {
        let key = self.p(&format!("{id}.key"));
        let sig = self.p(&format!("{op}.{id}.sig"));
        ok(approver(&[
            "sign",
            "--id",
            id,
            "--key",
            &key,
            "--request",
            &format!("{dir}/{op}.request"),
            "--payload",
            &format!("{dir}/{op}.payload"),
            "--out",
            &sig,
            "--yes",
        ]));
    }

    /// The bundle of `signers` over the request `op` in `dir`.
    fn bundle(&self, dir: &str, op: &str, signers: &[&str]) -> String {
        for id in signers {
            self.sign(id, dir, op);
        }
        let file = self.p(&format!("{op}.bundle"));
        let (req, pay) = (format!("{dir}/{op}.request"), format!("{dir}/{op}.payload"));
        let mut args = vec![
            "bundle".to_string(),
            "--request".into(),
            req,
            "--payload".into(),
            pay,
            "--out".into(),
            file.clone(),
        ];
        for id in signers {
            args.push("--sig".into());
            args.push(self.p(&format!("{op}.{id}.sig")));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        ok(approver(&args));
        file
    }

    /// Requests the `kind` change in `file` on `s` and executes it with
    /// `signers`.
    fn approve(&self, s: &str, kind: &str, file: &str, signers: &[&str]) {
        let sent = self.dir(&format!("{kind}-sent"));
        let o = ok(ctl(&[
            "--socket",
            s,
            "team",
            "request",
            kind,
            file,
            "--out-dir",
            &sent,
        ]));
        let op = field(&o, "operation_id");
        let bundle = self.bundle(&sent, &op, signers);
        ok(ctl(&["--socket", s, "team", "execute", &bundle]));
    }

    /// Puts the store behind `c` in team mode: a roster of three, threshold
    /// two, and a team policy that lets this UID release from `prefix`.
    fn enrol(&self, c: &Ccsd, prefix: &str) {
        let (s, sid) = (c.sock(), c.store_id());
        let roster = self.p("roster.bin");
        let mut args = vec![
            "roster".to_string(),
            "--store".into(),
            sid.clone(),
            "--epoch".into(),
            "1".into(),
            "--threshold".into(),
            "2".into(),
            "--out".into(),
            roster.clone(),
        ];
        for (id, pk) in &self.pubkeys {
            args.push("--entry".into());
            args.push(format!("{id}:{pk}"));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        ok(approver(&args));
        self.approve(s, "roster", &roster, &["alice", "bob", "carol"]);
        let policy = self.p("policy.json");
        std::fs::write(
            &policy,
            format!(
                r#"{{"mode":"team","store_id":"{sid}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"r","kind":"allow","actions":["release"],"uids":[{}],"paths":["{prefix}/*"],"tiers":[0],"delivery_modes":["socket-release"]}}]}}"#,
                me()
            ),
        )
        .unwrap();
        self.approve(s, "policy", &policy, &["alice", "bob"]);
    }
}

/// A team-mode source holding the three values under the prefix, and a
/// development-mode target with an empty vault.
struct Fixture {
    _dirs: Vec<tempfile::TempDir>,
    team: Team,
    src: Ccsd,
    dst: Ccsd,
    src_dir: PathBuf,
    src_skew: PathBuf,
    dst_skew: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture::with_target(false)
    }

    /// With `team_target`, the target is in team mode too.
    fn with_target(team_target: bool) -> Fixture {
        let (a, b, k) = (private_dir(), private_dir(), private_dir());
        let (src_skew, dst_skew) = (k.path().join("src.skew"), k.path().join("dst.skew"));
        std::fs::write(&src_skew, "0").unwrap();
        std::fs::write(&dst_skew, "0").unwrap();
        let src = Ccsd::start(a.path(), &src_skew);
        let dst = Ccsd::start(b.path(), &dst_skew);
        let team = Team::new();
        team.enrol(&src, PREFIX);
        if team_target {
            let other = Team::new();
            other.enrol(&dst, PREFIX);
        } else {
            dev_policy(&dst, k.path());
        }
        for c in [&src, &dst] {
            assert_eq!(call(&c.socket, Message::VaultInit), Message::ControlOk);
        }
        for p in PATHS {
            assert_eq!(store_secret(&src, p, &value(p)), 1);
        }
        let src_dir = a.path().to_path_buf();
        Fixture {
            _dirs: vec![a, b, k],
            team,
            src,
            dst,
            src_dir,
            src_skew,
            dst_skew,
        }
    }

    fn restart_src(&mut self) {
        let id = self.src.store_id();
        self.src.halt();
        self.src = Ccsd::open(&self.src_dir, &self.src_skew, Some(&id));
    }

    fn sync(&self, extra: &[&str]) -> Output {
        let owner = me().to_string();
        let mut args = vec![
            "secret",
            "sync",
            "--from-socket",
            self.src.sock(),
            "--to-socket",
            self.dst.sock(),
            "--prefix",
            PREFIX,
            "--owner-uid",
            &owner,
        ];
        args.extend_from_slice(extra);
        ctl(&args)
    }

    /// A `--request-out` run. Returns the operation ID, the request
    /// directory and the printed recipient key hash.
    fn request(&self, name: &str) -> (String, String, String) {
        let dir = self.team.dir(name);
        let o = ok(self.sync(&["--request-out", &dir]));
        (
            field(&o, "operation_id"),
            dir,
            field(&o, "recipient_key_hash"),
        )
    }

    /// A `--request-out` run signed by two of three. Returns the bundle file.
    fn approved_bundle(&self, name: &str) -> String {
        let (op, dir, _) = self.request(name);
        self.team.bundle(&dir, &op, &["alice", "bob"])
    }

    fn assert_target_holds_every_value(&self) {
        for p in PATHS {
            assert_eq!(release(&self.dst, p), Some(value(p)), "{p}");
        }
    }

    fn assert_target_holds_nothing(&self) {
        for p in PATHS {
            assert_eq!(release(&self.dst, p), None, "{p}");
        }
    }

    /// The target's live offer named by the bundle's recipient key hash.
    fn live_offer(&self, bundle: &str) -> SyncOfferWire {
        let key_hash = recipient(bundle);
        match call(
            &self.dst.socket,
            Message::SyncOfferRequest {
                request: SyncOfferRequestWire {
                    prefix: PREFIX.into(),
                    mode: ccsd_protocol::sync_wire::SYNC_OFFER_LOOKUP,
                    key_hash,
                },
            },
        ) {
            Message::SyncOffer { offer } => offer,
            other => panic!("no live offer: {other:?}"),
        }
    }

    /// A fresh offer from the target.
    fn new_offer(&self) -> SyncOfferWire {
        match call(
            &self.dst.socket,
            Message::SyncOfferRequest {
                request: SyncOfferRequestWire {
                    prefix: PREFIX.into(),
                    mode: ccsd_protocol::sync_wire::SYNC_OFFER_NEW,
                    key_hash: [0; 32],
                },
            },
        ) {
            Message::SyncOffer { offer } => offer,
            other => panic!("no offer: {other:?}"),
        }
    }

    /// Sends the export frame a hostile client builds: `offer` with
    /// `bundle`. Returns the first reply.
    fn raw_export(&self, offer: SyncOfferWire, bundle: &str) -> Message {
        call(
            &self.src.socket,
            Message::SyncExport {
                export: SyncExportWire {
                    offer,
                    prefix: PREFIX.into(),
                    revive: Vec::new(),
                    mode: ccsd_protocol::sync_wire::SYNC_EXPORT_RUN,
                    bundle: std::fs::read(bundle).unwrap(),
                },
            },
        )
    }

    fn pending(&self) -> String {
        let d = self.team.dir(&format!("pending-{}", self.src.counter()));
        let _ = std::fs::remove_dir(&d);
        std::fs::create_dir(&d).unwrap();
        ok(approver(&[
            "fetch",
            "--socket",
            self.src.sock(),
            "--out-dir",
            &d,
        ]))
    }
}

/// Applies a Development policy that lets this UID release under the prefix.
fn dev_policy(c: &Ccsd, dir: &Path) {
    let file = dir.join(format!("dev-policy-{}.json", c.store_id()));
    std::fs::write(
        &file,
        format!(
            r#"{{"store_id":"{}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"r","kind":"allow","actions":["release"],"uids":[{}],"paths":["{PREFIX}/*"],"tiers":[0],"delivery_modes":["socket-release"]}}]}}"#,
            c.store_id(),
            me()
        ),
    )
    .unwrap();
    ok(ctl(&[
        "--socket",
        c.sock(),
        "policy",
        "apply",
        file.to_str().unwrap(),
    ]));
}

fn recipient(bundle: &str) -> [u8; 32] {
    let b = Bundle::decode(&std::fs::read(bundle).unwrap()).unwrap();
    ApprovalRequest::decode(&b.request)
        .unwrap()
        .recipient_key_hash
        .unwrap()
}

fn assert_refused(reply: Message, reason: &str) {
    match reply {
        Message::RuntimeRefused { reason: r, .. } => assert_eq!(r, reason),
        other => panic!("expected the refusal {reason}, got {other:?}"),
    }
}

#[test]
fn a_team_mode_export_with_no_bundle_is_refused() {
    let f = Fixture::new();
    let before = f.dst.counter();
    refused(f.sync(&[]), "export approval missing");
    assert_eq!(f.dst.counter(), before);
    f.assert_target_holds_nothing();
}

#[test]
fn a_request_out_run_writes_one_request_and_exports_nothing() {
    let f = Fixture::new();
    let (src_before, dst_before) = (f.src.counter(), f.dst.counter());
    let dir = f.team.dir("req");
    let o = ok(f.sync(&["--request-out", &dir]));
    let op = field(&o, "operation_id");
    let hash = field(&o, "recipient_key_hash");
    assert_eq!(hash.len(), 64, "{o}");
    assert_eq!(
        field(&o, "request_file"),
        format!("{dir}/{op}.request"),
        "{o}"
    );
    let mut files: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert_eq!(
        files,
        vec![format!("{op}.payload"), format!("{op}.request")]
    );
    // Nothing was exported and neither vault moved.
    assert_eq!((f.src.counter(), f.dst.counter()), (src_before, dst_before));
    f.assert_target_holds_nothing();
    // The approvers see the target, its incarnation, the key hash and every
    // path and version before they sign.
    let shown = ok(approver(&[
        "show",
        "--request",
        &format!("{dir}/{op}.request"),
        "--payload",
        &format!("{dir}/{op}.payload"),
    ]));
    assert!(
        shown.contains(&format!(
            "sync export: target store {} incarnation 1 recipient_key_hash {hash}",
            f.dst.store_id()
        )),
        "{shown}"
    );
    for p in PATHS {
        assert!(shown.contains(&format!("  path {p} version 1")), "{shown}");
    }
}

#[test]
fn a_quorum_bundle_for_this_run_exports() {
    let f = Fixture::new();
    let bundle = f.approved_bundle("req");
    let o = ok(f.sync(&["--bundle", &bundle]));
    assert!(o.contains("3 installed"), "{o}");
    f.assert_target_holds_every_value();
    assert!(ok(f.sync(&["--check"]))
        .lines()
        .all(|l| l.ends_with(" same")));
}

#[test]
fn approval_is_bound_to_exact_versions() {
    let f = Fixture::new();
    let bundle = f.approved_bundle("req");
    // A new version at the source after the quorum signed.
    assert_eq!(store_secret(&f.src, PATHS[0], b"SYNTHETIC-newer"), 2);
    let before = f.dst.counter();
    refused(f.sync(&["--bundle", &bundle]), "export approval mismatch");
    assert_eq!(f.dst.counter(), before);
    f.assert_target_holds_nothing();
    // Defeat run: a bundle signed for the versions the source now holds
    // exports.
    let fresh = f.approved_bundle("req2");
    ok(f.sync(&["--bundle", &fresh]));
    assert_eq!(release(&f.dst, PATHS[0]), Some(b"SYNTHETIC-newer".to_vec()));
}

#[test]
fn approval_is_bound_to_the_target() {
    let f = Fixture::new();
    let bundle = f.approved_bundle("req");
    let live = f.live_offer(&bundle);

    // Another target store: ccsd-ctl finds no live offer for the bundle's
    // key there, and stops before the source.
    let (other_dir, k) = (private_dir(), private_dir());
    let skew = k.path().join("skew");
    std::fs::write(&skew, "0").unwrap();
    let other = Ccsd::start(other_dir.path(), &skew);
    assert_eq!(call(&other.socket, Message::VaultInit), Message::ControlOk);
    let owner = me().to_string();
    refused(
        ctl(&[
            "secret",
            "sync",
            "--from-socket",
            f.src.sock(),
            "--to-socket",
            other.sock(),
            "--prefix",
            PREFIX,
            "--owner-uid",
            &owner,
            "--bundle",
            &bundle,
        ]),
        "sync offer expired",
    );
    // A client that shows the source the bundle with the other target's
    // store ID, or the same target at another incarnation, is refused by the
    // source, and no frame leaves it.
    let mut swapped_store = live.clone();
    swapped_store.store_id = [0x5a; 16];
    assert_refused(
        f.raw_export(swapped_store, &bundle),
        "export approval mismatch",
    );
    let mut next_incarnation = live.clone();
    next_incarnation.incarnation += 1;
    assert_refused(
        f.raw_export(next_incarnation, &bundle),
        "export approval mismatch",
    );
    // Neither refusal consumed the bundle: the run it was signed for
    // completes.
    ok(f.sync(&["--bundle", &bundle]));
    f.assert_target_holds_every_value();
    other.stop();
}

#[test]
fn a_swapped_recipient_key_is_refused() {
    let f = Fixture::new();
    let bundle = f.approved_bundle("req");
    let live = f.live_offer(&bundle);
    // Another valid one-time key: the one a source administrator would hold
    // the private half of.
    let mut swapped = live.clone();
    swapped.public_key = f.new_offer().public_key;
    let before = f.dst.counter();
    assert_refused(f.raw_export(swapped, &bundle), "export approval mismatch");
    assert_eq!(f.dst.counter(), before);
    f.assert_target_holds_nothing();
}

#[test]
fn an_expired_offer_refuses_the_bundle_run() {
    let f = Fixture::new();
    let (op, dir, _) = f.request("req");
    let bundle = f.team.bundle(&dir, &op, &["alice", "bob"]);
    // The target's clock passes the 600 second offer window.
    std::fs::write(&f.dst_skew, "601").unwrap();
    let before = f.dst.counter();
    refused(f.sync(&["--bundle", &bundle]), "sync offer expired");
    assert_eq!(f.dst.counter(), before);
    f.assert_target_holds_nothing();
    // The bundle was not consumed: its request is still pending at the
    // source.
    assert!(f.pending().contains(&op), "the request was consumed");
    // A new pair completes.
    let fresh = f.approved_bundle("req2");
    ok(f.sync(&["--bundle", &fresh]));
    f.assert_target_holds_every_value();
}

#[test]
fn a_replaced_offer_refuses_the_first_bundle() {
    let f = Fixture::new();
    let first = f.approved_bundle("req1");
    let second = f.approved_bundle("req2");
    refused(f.sync(&["--bundle", &first]), "sync offer expired");
    f.assert_target_holds_nothing();
    ok(f.sync(&["--bundle", &second]));
    f.assert_target_holds_every_value();
}

#[test]
fn a_consumed_bundle_is_refused_on_a_second_export_also_after_a_restart() {
    let mut f = Fixture::new();
    let bundle = f.approved_bundle("req");
    ok(f.sync(&["--bundle", &bundle]));
    // A client that shows the source the used bundle again with a fresh
    // offer is refused.
    assert_refused(f.raw_export(f.new_offer(), &bundle), "Approval(Replayed)");
    // Also after a restart of the source: the journal holds the consumption.
    f.restart_src();
    assert_refused(f.raw_export(f.new_offer(), &bundle), "Approval(Replayed)");
}

#[test]
fn a_team_mode_target_imports_with_no_bundle() {
    // A development-mode source and a team-mode target: the import needs an
    // administrator and no quorum.
    let (a, b, k) = (private_dir(), private_dir(), private_dir());
    let skew = k.path().join("skew");
    std::fs::write(&skew, "0").unwrap();
    let src = Ccsd::start(a.path(), &skew);
    let dst = Ccsd::start(b.path(), &skew);
    let team = Team::new();
    team.enrol(&dst, PREFIX);
    for c in [&src, &dst] {
        assert_eq!(call(&c.socket, Message::VaultInit), Message::ControlOk);
    }
    for p in PATHS {
        store_secret(&src, p, &value(p));
    }
    let before = dst.counter();
    let owner = me().to_string();
    let o = ok(ctl(&[
        "secret",
        "sync",
        "--from-socket",
        src.sock(),
        "--to-socket",
        dst.sock(),
        "--prefix",
        PREFIX,
        "--owner-uid",
        &owner,
    ]));
    assert!(o.contains("3 installed"), "{o}");
    assert_eq!(dst.counter(), before + 1);
    for p in PATHS {
        assert_eq!(release(&dst, p), Some(value(p)), "{p}");
    }
    src.stop();
    dst.stop();
}
