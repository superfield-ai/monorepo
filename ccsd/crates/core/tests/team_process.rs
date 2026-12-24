//! Team authorization over the wire, with the real `ccsd`, `ccsd-ctl` and
//! `ccsd-approver` binaries (feature `ccsd-m3-team-wire-and-ctl`, ADR 0001).
//!
//! Every command is a child process. The daemon is the shipped `ccsd`. The
//! operator (`ccsd-ctl team ...`) and the approvers (`ccsd-approver fetch`,
//! `show`, `sign`, `bundle`) talk to core only over its Unix socket or
//! through files, as this test's UID.
//!
//! - `a_full_ceremony_enrols_a_roster_and_applies_a_team_policy`: keygen for
//!   three approvers, a roster request, fetch, sign by all three (the first
//!   roster needs every approver), execute; then a team policy request, fetch,
//!   one signature (below quorum: refused, nothing applied), a second
//!   signature (2 of 3), execute, a retry that returns the recorded outcome,
//!   and `policy apply` refused `QuorumRequired` afterwards.
//! - `the_requester_is_the_peers_kernel_uid_and_self_approval_is_refused`: the
//!   request names `uid:<this UID>`. A roster that enrols an approver under
//!   that id cannot be approved by it (`SelfApproval`, code 43). The ceremony
//!   in the first test, whose approvers are not that id, succeeds: that is the
//!   defeat run, the same flow differing only in the derived identity.
//! - `a_body_that_names_another_requester_is_refused_and_creates_nothing`: a
//!   raw frame with a requester item appended is a decode error, and no
//!   pending request exists afterwards. There is no field to name one.
//! - `a_peer_that_is_not_an_administrator_uses_no_team_call`: all four calls
//!   are `Unauthorized`.
//! - `a_team_policy_naming_socket_release_releases_a_stored_secret_over_the_socket`:
//!   after the roster, a team policy approved 2 of 3 lets this UID release one
//!   stored secret over the socket (ADR 0012). A second secret, whose rule
//!   leaves `delivery_modes` unbounded, is refused.
//!
//! Honest scope: the approver keys are SOFTWARE keys in files, and the
//! approvers, the operator and the daemon run as ONE host UID, so no
//! separate-device ceremony and no hardware module is shown. The
//! kernel-derived requester is shown for this UID only: a second UID is not
//! available to this test, so "another UID cannot sign as the requester" is
//! covered by the library test, not here.

// The software seal is retired from every supported path (feature
// `ccsd-software-seal-retired`). This test starts `ccsd` on the software KEK
// with `--test-software-seal`, which only a `test-software-seal` build has.
#![cfg(feature = "test-software-seal")]

mod support;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_protocol::{read_frame, write_frame, Frame, Message, SecretBytes};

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

fn refused(o: Output, name: &str) -> String {
    assert!(!o.status.success(), "should have failed: {}", out(&o));
    let e = err(&o);
    assert!(e.contains(name), "expected {name} in {e}");
    assert!(e.contains("nothing changed"), "{e}");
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
    stderr: Arc<Mutex<String>>,
}

impl Ccsd {
    fn start(sock_dir: &Path, store: &Path, admin: bool) -> Ccsd {
        let socket = sock_dir.join("core.sock");
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(&socket)
            .args(["--allow-uid", &me().to_string()])
            .args([
                "--test-software-seal",
                "--store",
                &store.join("s").display().to_string(),
            ])
            .arg("--create-store");
        if admin {
            cmd.args(["--admin", &me().to_string()]);
        }
        let mut child = cmd
            .env_clear()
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

    fn stop(mut self) {
        // SAFETY: kill on the pid of our own child.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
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

fn raw(socket: &Path, bytes: &[u8]) -> Message {
    let mut s = UnixStream::connect(socket).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
    s.write_all(bytes).unwrap();
    read_frame(&mut s).unwrap().message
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

struct Team {
    dir: tempfile::TempDir,
    pubkeys: Vec<(String, String)>,
}

impl Team {
    fn new() -> Team {
        Team {
            dir: private_dir(),
            pubkeys: Vec::new(),
        }
    }

    fn p(&self, name: &str) -> String {
        self.dir.path().join(name).display().to_string()
    }

    fn dir(&self, name: &str) -> String {
        let d = self.p(name);
        std::fs::create_dir(&d).unwrap();
        d
    }

    fn keygen(&mut self, id: &str) {
        let key = self.p(&format!("{id}.key"));
        let o = ok(approver(&["keygen", "--id", id, "--key", &key]));
        let line = o.lines().next().unwrap();
        // The key is hex: the LAST colon splits an id that holds one.
        let (_, pk) = line.rsplit_once(':').unwrap();
        self.pubkeys.push((id.to_string(), pk.to_string()));
    }

    fn roster_file(&self, store: &str, epoch: u32, threshold: u32, name: &str) -> String {
        let file = self.p(name);
        let entries: Vec<String> = self
            .pubkeys
            .iter()
            .flat_map(|(id, pk)| ["--entry".to_string(), format!("{id}:{pk}")])
            .collect();
        let (e, t) = (epoch.to_string(), threshold.to_string());
        let mut args = vec![
            "roster",
            "--store",
            store,
            "--epoch",
            &e,
            "--threshold",
            &t,
            "--out",
            &file,
        ];
        args.extend(entries.iter().map(String::as_str));
        ok(approver(&args));
        file
    }

    /// Signs the request `op` found in `fetched` as `id`.
    fn sign(&self, id: &str, fetched: &str, op: &str) -> Output {
        let key = self.p(&format!("{id}.key"));
        let sig = self.p(&format!("{op}.{id}.sig"));
        approver(&[
            "sign",
            "--id",
            id,
            "--key",
            &key,
            "--request",
            &format!("{fetched}/{op}.request"),
            "--payload",
            &format!("{fetched}/{op}.payload"),
            "--out",
            &sig,
            "--yes",
        ])
    }

    fn bundle(&self, fetched: &str, op: &str, signers: &[&str], name: &str) -> String {
        let file = self.p(name);
        let sigs: Vec<String> = signers
            .iter()
            .flat_map(|id| ["--sig".to_string(), self.p(&format!("{op}.{id}.sig"))])
            .collect();
        let (req, pay) = (
            format!("{fetched}/{op}.request"),
            format!("{fetched}/{op}.payload"),
        );
        let mut args = vec![
            "bundle",
            "--request",
            &req,
            "--payload",
            &pay,
            "--out",
            &file,
        ];
        args.extend(sigs.iter().map(String::as_str));
        ok(approver(&args));
        file
    }

    /// Requests the `kind` change in `file`, has `signers` approve it and
    /// executes the bundle. Returns what `team execute` printed.
    fn approve(&self, s: &str, kind: &str, file: &str, signers: &[&str]) -> String {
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
        let fetched = self.dir(&format!("{kind}-fetched"));
        ok(approver(&["fetch", "--socket", s, "--out-dir", &fetched]));
        for id in signers {
            ok(self.sign(id, &fetched, &op));
        }
        let bundle = self.bundle(&fetched, &op, signers, &format!("{kind}.bundle"));
        ok(ctl(&["--socket", s, "team", "execute", &bundle]))
    }
}

fn team_policy_json(store: &str) -> String {
    format!(
        r#"{{"mode":"team","store_id":"{store}","policy_epoch":1,"roster_epoch":1,"rules":[{{"id":"r","kind":"allow","actions":["authorize"],"uids":[65532],"paths":["/melt/db/app_rw"],"tiers":[1]}}]}}"#
    )
}

fn dev_policy_json(store: &str) -> String {
    team_policy_json(store)
        .replace(r#""mode":"team","#, "")
        .replace(r#""policy_epoch":1"#, r#""policy_epoch":2"#)
}

#[test]
fn a_full_ceremony_enrols_a_roster_and_applies_a_team_policy() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = Ccsd::start(sock_dir.path(), store.path(), true);
    let (s, sid) = (ccsd.sock(), ccsd.store_id());
    let mut t = Team::new();
    for id in ["alice", "bob", "carol"] {
        t.keygen(id);
    }

    // No roster yet.
    assert!(ok(ctl(&["--socket", s, "team", "roster"])).contains("no roster"));
    let roster = t.roster_file(&sid, 1, 2, "roster.bin");

    // The operator asks. The reply names the requester core derived.
    let sent = t.dir("sent");
    let o = ok(ctl(&[
        "--socket",
        s,
        "team",
        "request",
        "roster",
        &roster,
        "--out-dir",
        &sent,
    ]));
    assert_eq!(field(&o, "requester"), format!("uid:{}", me()));
    let op = field(&o, "operation_id");

    // The approver fetches it over the socket and reviews it.
    let f1 = t.dir("f1");
    let o = ok(approver(&["fetch", "--socket", s, "--out-dir", &f1]));
    assert!(o.contains(&op) && o.contains("pending 1"), "{o}");
    let shown = ok(approver(&[
        "show",
        "--request",
        &format!("{f1}/{op}.request"),
        "--payload",
        &format!("{f1}/{op}.payload"),
    ]));
    assert!(
        shown.contains("roster: epoch 1 threshold 2 of 3"),
        "{shown}"
    );

    // The first roster needs every approver: two of three is refused and
    // nothing is enrolled.
    for id in ["alice", "bob", "carol"] {
        ok(t.sign(id, &f1, &op));
    }
    let two = t.bundle(&f1, &op, &["alice", "bob"], "two.bundle");
    refused(ctl(&["--socket", s, "team", "execute", &two]), "Approval(");
    assert!(ok(ctl(&["--socket", s, "team", "roster"])).contains("no roster"));
    let three = t.bundle(&f1, &op, &["alice", "bob", "carol"], "three.bundle");
    let o = ok(ctl(&["--socket", s, "team", "execute", &three]));
    assert_eq!(field(&o, "signer_count"), "3");
    assert_eq!(field(&o, "tier"), "software");
    assert_eq!(field(&o, "recorded"), "false");
    let shown = ok(ctl(&["--socket", s, "team", "roster"]));
    assert!(shown.contains("roster epoch 1 threshold 2 of 3"), "{shown}");
    for id in ["alice", "bob", "carol"] {
        assert!(shown.contains(&format!("approver {id} ")), "{shown}");
    }
    // An approver reads the same roster over the socket.
    let fetched_roster = t.p("fetched-roster.bin");
    ok(approver(&[
        "fetch-roster",
        "--socket",
        s,
        "--out",
        &fetched_roster,
    ]));
    assert_eq!(
        std::fs::read(&fetched_roster).unwrap(),
        std::fs::read(&roster).unwrap()
    );

    // A team policy.
    let pf = t.p("team-policy.json");
    std::fs::write(&pf, team_policy_json(&sid)).unwrap();
    let sent2 = t.dir("sent2");
    let o = ok(ctl(&[
        "--socket",
        s,
        "team",
        "request",
        "policy",
        &pf,
        "--out-dir",
        &sent2,
    ]));
    let op2 = field(&o, "operation_id");
    let f2 = t.dir("f2");
    let o = ok(approver(&["fetch", "--socket", s, "--out-dir", &f2]));
    assert!(o.contains(&op2) && o.contains("pending 1"), "{o}");
    ok(t.sign("alice", &f2, &op2));
    ok(t.sign("bob", &f2, &op2));
    // One signature is below the quorum of two.
    let one = t.bundle(&f2, &op2, &["alice"], "one.bundle");
    refused(
        ctl(&["--socket", s, "team", "execute", &one]),
        "BelowQuorum",
    );
    // The same signer twice still counts once.
    let twice = t.bundle(&f2, &op2, &["alice", "alice"], "twice.bundle");
    refused(
        ctl(&["--socket", s, "team", "execute", &twice]),
        "Approval(",
    );
    let good = t.bundle(&f2, &op2, &["alice", "bob"], "good.bundle");
    let o = ok(ctl(&["--socket", s, "team", "execute", &good]));
    assert_eq!(field(&o, "policy_epoch"), "1");
    assert_eq!(field(&o, "signer_count"), "2");
    // A lost reply: the retry returns the recorded outcome, applies nothing.
    let o = ok(ctl(&["--socket", s, "team", "execute", &good]));
    assert_eq!(field(&o, "recorded"), "true");
    // No pending request is left.
    let f3 = t.dir("f3");
    assert!(ok(approver(&["fetch", "--socket", s, "--out-dir", &f3])).contains("pending 0"));
    // A team store takes no plain policy.
    let dev = t.p("dev.json");
    std::fs::write(&dev, dev_policy_json(&sid)).unwrap();
    let o = ctl(&["--socket", s, "policy", "apply", &dev]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("QuorumRequired"), "{}", err(&o));
    // `policy apply` will not even send a team file.
    let o = ctl(&["--socket", s, "policy", "apply", &pf]);
    assert_eq!(o.status.code(), Some(2), "{}", err(&o));
    ccsd.stop();
}

#[test]
fn the_requester_is_the_peers_kernel_uid_and_self_approval_is_refused() {
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = Ccsd::start(sock_dir.path(), store.path(), true);
    let (s, sid) = (ccsd.sock(), ccsd.store_id());
    let mut t = Team::new();
    let myself = format!("uid:{}", me());
    for id in [myself.as_str(), "bob", "carol"] {
        t.keygen(id);
    }
    let roster = t.roster_file(&sid, 1, 2, "roster.bin");
    let sent = t.dir("sent");
    let o = ok(ctl(&[
        "--socket",
        s,
        "team",
        "request",
        "roster",
        &roster,
        "--out-dir",
        &sent,
    ]));
    assert_eq!(field(&o, "requester"), myself);
    let op = field(&o, "operation_id");
    let f = t.dir("f");
    ok(approver(&["fetch", "--socket", s, "--out-dir", &f]));
    for id in [myself.as_str(), "bob", "carol"] {
        ok(t.sign(id, &f, &op));
    }
    // The first roster needs all three, and the requester is one of them.
    let all = t.bundle(&f, &op, &[&myself, "bob", "carol"], "all.bundle");
    refused(
        ctl(&["--socket", s, "team", "execute", &all]),
        "SelfApproval",
    );
    assert!(ok(ctl(&["--socket", s, "team", "roster"])).contains("no roster"));
    // The code on the wire is the unique one (43).
    let bytes = std::fs::read(&all).unwrap();
    match call(&ccsd.socket, Message::TeamExecute { bundle: bytes }) {
        Message::RuntimeRefused { code, reason } => assert_eq!(code, 43, "{reason}"),
        other => panic!("{other:?}"),
    }
    ccsd.stop();
}

#[test]
fn a_body_that_names_another_requester_is_refused_and_creates_nothing() {
    use ciborium::value::Value;
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = Ccsd::start(sock_dir.path(), store.path(), true);
    let (s, sid) = (ccsd.sock(), ccsd.store_id());
    let mut t = Team::new();
    for id in ["alice", "bob"] {
        t.keygen(id);
    }
    let roster = std::fs::read(t.roster_file(&sid, 1, 2, "roster.bin")).unwrap();
    let good = Message::TeamRequest {
        request: ccsd_protocol::team_wire::TeamRequestWire {
            action: 2,
            target: String::new(),
            payload: roster,
            recipient_key_hash: None,
            validity_secs: 300,
        },
    };
    // The same frame with a requester item appended to the body.
    let payload = Frame {
        request_id: [3; 16],
        message: good.clone(),
    }
    .encode()[4..]
        .to_vec();
    let mut value: Value = ciborium::de::from_reader(&payload[..]).unwrap();
    let Value::Array(frame) = &mut value else {
        panic!()
    };
    let Value::Array(body) = &mut frame[3] else {
        panic!()
    };
    body.push(Value::Text("somebody-else".into()));
    let mut forged = Vec::new();
    ciborium::ser::into_writer(&value, &mut forged).unwrap();
    let mut wire = (forged.len() as u32).to_be_bytes().to_vec();
    wire.extend_from_slice(&forged);
    match raw(&ccsd.socket, &wire) {
        Message::Error(_) => {}
        other => panic!("a forged requester body should be an error, got {other:?}"),
    }
    // Nothing was created.
    let none = t.dir("none");
    assert!(ok(ctl(
        &["--socket", s, "team", "pending", "--out-dir", &none,]
    ))
    .contains("pending 0"));
    // The genuine request carries the kernel identity.
    let Message::TeamRequestReply { request } = call(&ccsd.socket, good) else {
        panic!()
    };
    let r = ccsd_core::approval::ApprovalRequest::decode(&request).unwrap();
    assert_eq!(r.requester_id, format!("uid:{}", me()));
    // An action core does not execute is refused by its unique code (52).
    let bad = Message::TeamRequest {
        request: ccsd_protocol::team_wire::TeamRequestWire {
            action: 99,
            target: String::new(),
            payload: Vec::new(),
            recipient_key_hash: None,
            validity_secs: 300,
        },
    };
    match call(&ccsd.socket, bad) {
        Message::RuntimeRefused { code, .. } => assert_eq!(code, 52),
        other => panic!("{other:?}"),
    }
    ccsd.stop();
}

#[test]
fn a_peer_that_is_not_an_administrator_uses_no_team_call() {
    let (sock_dir, store) = (private_dir(), private_dir());
    // Allowed to connect, but not an administrator.
    let ccsd = Ccsd::start(sock_dir.path(), store.path(), false);
    let (s, sid) = (ccsd.sock(), ccsd.store_id());
    let mut t = Team::new();
    for id in ["alice", "bob"] {
        t.keygen(id);
    }
    let roster = t.roster_file(&sid, 1, 2, "roster.bin");
    let dir = t.dir("d");
    refused(
        ctl(&[
            "--socket",
            s,
            "team",
            "request",
            "roster",
            &roster,
            "--out-dir",
            &dir,
        ]),
        "Unauthorized",
    );
    refused(ctl(&["--socket", s, "team", "roster"]), "Unauthorized");
    refused(
        ctl(&["--socket", s, "team", "pending", "--out-dir", &dir]),
        "Unauthorized",
    );
    refused(
        ctl(&["--socket", s, "team", "execute", &roster]),
        "Unauthorized",
    );
    let o = approver(&["fetch", "--socket", s, "--out-dir", &dir]);
    assert!(
        !o.status.success() && err(&o).contains("Unauthorized"),
        "{}",
        err(&o)
    );
    ccsd.stop();
}

#[test]
fn a_team_policy_naming_socket_release_releases_a_stored_secret_over_the_socket() {
    const NAMED: &str = "/staging/app/api-key";
    const UNBOUNDED: &str = "/staging/app/other-key";
    const VALUE: &[u8] = b"SYNTHETIC-API-KEY-team-4f7c19";
    let (sock_dir, store) = (private_dir(), private_dir());
    let ccsd = Ccsd::start(sock_dir.path(), store.path(), true);
    let (s, sid) = (ccsd.sock(), ccsd.store_id());
    let mut t = Team::new();
    for id in ["alice", "bob", "carol"] {
        t.keygen(id);
    }
    let roster = t.roster_file(&sid, 1, 2, "roster.bin");
    // The first roster needs every approver.
    t.approve(s, "roster", &roster, &["alice", "bob", "carol"]);

    let rule = |id: &str, path: &str, modes: &str| {
        format!(
            r#"{{"id":"{id}","kind":"allow","actions":["release"],"uids":[{}],"paths":["{path}"],"tiers":[0]{modes}}}"#,
            me()
        )
    };
    let rules = [
        rule("named", NAMED, r#","delivery_modes":["socket-release"]"#),
        rule("unbounded", UNBOUNDED, ""),
    ]
    .join(",");
    let policy = t.p("team-release-policy.json");
    std::fs::write(
        &policy,
        format!(
            r#"{{"mode":"team","store_id":"{sid}","policy_epoch":1,"roster_epoch":1,"rules":[{rules}]}}"#
        ),
    )
    .unwrap();
    let o = t.approve(s, "policy", &policy, &["alice", "bob"]);
    assert_eq!(field(&o, "policy_epoch"), "1");
    assert_eq!(field(&o, "signer_count"), "2");

    assert_eq!(call(&ccsd.socket, Message::VaultInit), Message::ControlOk);
    for path in [NAMED, UNBOUNDED] {
        let stored = call(
            &ccsd.socket,
            Message::SecretStore {
                owner_uid: me(),
                path: path.into(),
                secret: SecretBytes::new(VALUE.to_vec()),
            },
        );
        assert_eq!(stored, Message::VaultVersion { version: 1 });
    }
    match call(&ccsd.socket, Message::SecretRelease { path: NAMED.into() }) {
        Message::SecretReleased {
            path,
            version,
            secret,
        } => {
            assert_eq!((path.as_str(), version), (NAMED, 1));
            assert_eq!(secret.expose(), VALUE);
        }
        other => panic!("expected the release, got {other:?}"),
    }
    let unnamed = Message::SecretRelease {
        path: UNBOUNDED.into(),
    };
    match call(&ccsd.socket, unnamed) {
        Message::RuntimeRefused { reason, .. } => {
            assert_eq!(reason, "unauthorized peer: policy DeliveryMode")
        }
        other => panic!("expected a delivery-mode refusal, got {other:?}"),
    }
    ccsd.stop();
}
