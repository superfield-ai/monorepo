//! Seal migration, KEK rotation, the retired-seal erase and restore under the
//! operator seal, over the wire (ADR 0026, ADR 0029, feature
//! `ccsd-m5-seal-migration-wire-ctl-and-operator-restore`).
//! Evidence tier: advisory, "local two-process", one UID.
//!
//! REAL: the `ccsd-seal-service` binary, the `ccsd` daemon (restarted between
//! steps, killed, never shut down cleanly), the `ccsd-ctl` binary for every
//! seal command, and the `ccsd-approver` binary for the team-mode quorum.
//! The backup and the restore call core's library in this test process,
//! because no wire message or daemon flag runs a restore (ADR 0027 keeps it a
//! library call). All processes run as ONE UID: a second user cannot be used
//! without root, so they are separated by process and directory only.
//!
//! NOT PROVEN: a real two-host network, a real host or hardware seal, a second
//! user, a crash by process kill inside a migration (ADR 0026's matrix uses
//! failpoints), restore under the operator seal together with writer fencing
//! in a running daemon, migration back to a software KEK (refused by name),
//! and rotating the service's own KEK in a running ADR 0037 matrix (see seal_service_kek_rotation_process.rs).
//!
//! - `a_store_rotates_migrates_restarts_restores_from_backup_and_serves`
//! - `team_mode_needs_a_quorum_bundle_for_the_retired_seal_erase`
//! - `defeat_the_erase_runs_without_the_quorum_bundle`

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
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::operator_seal::load_instance;
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{Config, FencingEvidence, Freshness, PriorLatch, RestoreRequest, Runtime};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use zeroize::Zeroizing;

const STORE: [u8; 16] = [0x61; 16];
const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-seal-wire-8e3a";
const ROLE: &str = "/db/app/role";

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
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

fn private(base: &Path, name: &str) -> PathBuf {
    let p = base.join(name);
    std::fs::create_dir(&p).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p
}

fn wait_for(path: &Path, child: &mut Child) {
    let start = Instant::now();
    while !path.exists() {
        if let Some(s) = child.try_wait().unwrap() {
            panic!("process exited before listening: {s}");
        }
        assert!(start.elapsed() < LISTEN_WAIT, "no socket");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Service {
    child: Child,
}

impl Service {
    fn start(dir: &Path, socket: &Path) -> Service {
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
        wait_for(socket, &mut child);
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
}

impl Ccsd {
    fn start(socket: &Path, store: &Path, seal: Option<&Path>, defeat: bool) -> Ccsd {
        let _ = std::fs::remove_file(socket);
        let uid = me().to_string();
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(socket)
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .arg("--store")
            .arg(store)
            .arg("--store-id")
            .arg(hex(&STORE));
        match seal {
            Some(s) => cmd.arg("--seal-service").arg(s),
            None => cmd.arg("--test-software-seal"),
        };
        if defeat {
            cmd.arg("--test-defeat-seal-erase-quorum");
        }
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = BufReader::new(child.stderr.take().unwrap());
        let sink = Arc::clone(&log);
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
            panic!("ccsd did not start: {}", log.lock().unwrap());
        }
        let d = Ccsd {
            child,
            socket: socket.to_path_buf(),
        };
        // A killed daemon leaves an unclean store: a responder confirms it.
        let _ = call(&d.socket, Message::ConfirmReconcile);
        d
    }

    /// Kills the daemon this test started. It never shuts down cleanly.
    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// `ccsd-ctl` against this daemon: success and its output.
    fn ctl(&self, args: &[&str]) -> (bool, String) {
        let out = run(
            &*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak(),
            &[&["--socket", self.socket.to_str().unwrap()], args].concat(),
        );
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        (out.status.success(), text)
    }

    fn released(&self) -> bool {
        matches!(
            call(&self.socket, Message::SecretRelease { path: ROLE.into() }),
            Message::SecretReleased { secret, .. } if secret.expose() == PW
        )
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

fn run(bin: &str, args: &[&str]) -> Output {
    Command::new(bin)
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .expect("run")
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

fn base_cfg(dir: &Path, seal: Option<&Path>) -> Config {
    let mut c = Config::new(dir, STORE);
    c.admins = BTreeSet::from([me()]);
    c.responders = BTreeSet::from([me()]);
    c.seal_service = seal.map(Path::to_path_buf);
    c
}

/// A software-sealed store with a policy and one secret, as a library call.
fn stocked_store(dir: &Path) {
    let rt = Runtime::bootstrap(base_cfg(dir, None)).unwrap();
    rt.apply_policy(me(), &policy().encode()).unwrap();
    rt.init_vault(me()).unwrap();
    rt.store_static_secret(me(), me(), ROLE, Zeroizing::new(PW.to_vec()))
        .unwrap();
    rt.shutdown_clean().unwrap();
}

struct World {
    _root: tempfile::TempDir,
    root: PathBuf,
    svc_sock: PathBuf,
    _svc: Service,
}

fn world(tag: &str) -> World {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("sw{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = d.path().to_path_buf();
    let svc_sock = root.join("seal.sock");
    let svc = Service::start(&private(&root, "seal"), &svc_sock);
    World {
        _root: d,
        root,
        svc_sock,
        _svc: svc,
    }
}

#[test]
fn a_store_rotates_migrates_restarts_restores_from_backup_and_serves() {
    let w = world("a");
    let store = private(&w.root, "a");
    stocked_store(&store);
    let sock = w.root.join("c.sock");
    let kek = store.join("kek");
    let svc = w.svc_sock.to_str().unwrap().to_string();

    // A KEK rotation over the socket, then a restart under the new KEK.
    let d = Ccsd::start(&sock, &store, None, false);
    assert!(d.released(), "serves before any change");
    let (ok, text) = d.ctl(&["seal", "rotate-kek"]);
    assert!(ok, "{text}");
    assert!(text.contains("epoch 2"), "{text}");
    assert!(kek.join("software.kek.retired").exists());
    assert!(d.released(), "serves right after the rotation");
    d.kill();
    let d = Ccsd::start(&sock, &store, None, false);
    assert!(d.released(), "serves after a restart under the new KEK");
    // A second rotation waits for the erase. The erase runs the drill.
    let (ok, text) = d.ctl(&["seal", "rotate-kek"]);
    assert!(!ok && text.contains("SealRetirePending"), "{text}");
    let (ok, text) = d.ctl(&["seal", "erase-retired"]);
    assert!(ok && text.contains("erased retired seal"), "{text}");
    assert!(!kek.join("software.kek.retired").exists());
    assert!(d.released());

    // The migration to the operator seal service over the socket.
    let (ok, text) = d.ctl(&["seal", "migrate", &svc]);
    assert!(ok, "{text}");
    assert!(text.contains("operator-seal-local"), "{text}");
    assert!(d.released(), "serves right after the migration");
    d.kill();
    // The old software configuration refuses to start, the service one serves.
    let mut child = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .arg("--socket")
        .arg(w.root.join("x.sock"))
        .args([
            "--admin",
            &me().to_string(),
            "--allow-uid",
            &me().to_string(),
        ])
        .args(["--test-software-seal", "--store"])
        .arg(&store)
        .arg("--store-id")
        .arg(hex(&STORE))
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert!(!child.wait().unwrap().success(), "no fallback to a KEK");
    let d = Ccsd::start(&sock, &store, Some(&w.svc_sock), false);
    assert!(d.released(), "serves under the service after a restart");
    // The old software KEK is erased after the drill.
    let (ok, text) = d.ctl(&["seal", "erase-retired"]);
    assert!(ok, "{text}");
    assert!(!kek.join("software.kek").exists());
    // Moving away from the operator seal is refused by name and changes
    // nothing. A rotation of the service's own KEK with none staged is refused
    // by name too (ADR 0037, `seal_service_kek_rotation_process.rs`).
    let (ok, text) = d.ctl(&["seal", "migrate", &svc]);
    assert!(!ok && text.contains("OperatorSealMigration"), "{text}");
    assert!(d.released());
    let (ok, text) = d.ctl(&["seal", "rotate-kek"]);
    assert!(!ok && text.contains("RotationState"), "{text}");
    assert!(d.released());
    d.kill();

    // The backup, taken under the operator seal, by the library.
    let (rt, _) = Runtime::open(base_cfg(&store, Some(&w.svc_sock))).unwrap();
    rt.confirm_reconcile(me()).unwrap();
    let backup = w.root.join("backup.vault");
    let info = rt.backup_vault(me(), &backup).unwrap();
    let prior = load_instance(&store, false).unwrap();
    drop(rt);

    // The restore onto a new store bound to the service.
    let b_dir = private(&w.root, "b");
    let req = |instance| RestoreRequest {
        uid: me(),
        evidence: FencingEvidence::DevelopmentUnfenced,
        freshness: Freshness::Checkpoint {
            incarnation: info.incarnation,
            counter: info.counter,
            manifest_hash: info.manifest_hash,
        },
        prior_latch: PriorLatch::Unavailable,
        prior_seal_instance: instance,
    };
    assert!(Runtime::restore(base_cfg(&b_dir, Some(&w.svc_sock)), &backup, req(None)).is_err());
    let (rt, report) = Runtime::restore(
        base_cfg(&b_dir, Some(&w.svc_sock)),
        &backup,
        req(Some(prior)),
    )
    .unwrap();
    assert_eq!(report.new_incarnation, 2);
    drop(rt);
    assert_ne!(load_instance(&b_dir, false).unwrap(), prior);
    assert!(
        !b_dir.join("kek").exists(),
        "no software KEK on the new store"
    );
    // The real daemon on the restored store reads the secret.
    let sock_b = w.root.join("b.sock");
    let d = Ccsd::start(&sock_b, &b_dir, Some(&w.svc_sock), false);
    // A restore comes up with no policy: the operator applies one.
    assert!(matches!(
        call(
            &d.socket,
            Message::PolicyApply {
                policy: policy().encode()
            }
        ),
        Message::PolicyApplied { .. }
    ));
    assert!(d.released(), "a restored store under the service serves");
    // Every file of both stores and the service holds no plaintext.
    d.kill();
    walk(&w.root, &mut |p| {
        let b = std::fs::read(p).unwrap_or_default();
        assert!(!b.windows(PW.len()).any(|x| x == PW), "{p:?}");
    });
}

fn walk(dir: &Path, f: &mut dyn FnMut(&Path)) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, f);
        } else if !p.to_string_lossy().ends_with(".sock") {
            f(&p);
        }
    }
}

// ---- team mode ---------------------------------------------------------------

struct Approvers {
    dir: PathBuf,
    ids: Vec<(String, String)>,
}

fn approver(args: &[&str]) -> Output {
    run(
        &*std::env::var("CARGO_BIN_EXE_ccsd-approver").unwrap().leak(),
        args,
    )
}

fn ok(o: Output) -> String {
    assert!(
        o.status.success(),
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

impl Approvers {
    fn new(dir: PathBuf) -> Approvers {
        let mut a = Approvers {
            dir,
            ids: Vec::new(),
        };
        for id in ["alice", "bob", "carol"] {
            let key = a.p(&format!("{id}.key"));
            let out = ok(approver(&["keygen", "--id", id, "--key", &key]));
            let (_, pk) = out.lines().next().unwrap().rsplit_once(':').unwrap();
            a.ids.push((id.to_string(), pk.to_string()));
        }
        a
    }

    fn p(&self, name: &str) -> String {
        self.dir.join(name).display().to_string()
    }

    fn roster(&self) -> String {
        let file = self.p("roster.bin");
        let entries: Vec<String> = self
            .ids
            .iter()
            .flat_map(|(id, pk)| ["--entry".to_string(), format!("{id}:{pk}")])
            .collect();
        let store = hex(&STORE);
        let mut args = vec![
            "roster",
            "--store",
            &store,
            "--epoch",
            "1",
            "--threshold",
            "2",
            "--out",
            &file,
        ];
        args.extend(entries.iter().map(String::as_str));
        ok(approver(&args));
        file
    }

    /// Signs the request in `req_dir` as each of `by`, and joins the bundle.
    fn bundle(&self, req_dir: &str, op: &str, by: &[&str], name: &str) -> String {
        let (req, pay) = (
            format!("{req_dir}/{op}.request"),
            format!("{req_dir}/{op}.payload"),
        );
        // The approver reads what it signs.
        let shown = ok(approver(&["show", "--request", &req, "--payload", &pay]));
        assert!(shown.contains("seal step"), "{shown}");
        let mut sigs = Vec::new();
        for id in by {
            let sig = self.p(&format!("{name}.{id}.sig"));
            ok(approver(&[
                "sign",
                "--id",
                id,
                "--key",
                &self.p(&format!("{id}.key")),
                "--request",
                &req,
                "--payload",
                &pay,
                "--out",
                &sig,
                "--yes",
            ]));
            sigs.push(sig);
        }
        let file = self.p(name);
        let mut args = vec![
            "bundle",
            "--request",
            &req,
            "--payload",
            &pay,
            "--out",
            &file,
        ];
        for s in &sigs {
            args.push("--sig");
            args.push(s);
        }
        ok(approver(&args));
        file
    }
}

/// `seal request STEP --out-dir D`, then the approvers sign: the bundle file.
fn quorum(d: &Ccsd, a: &Approvers, step: &[&str], by: &[&str], name: &str) -> String {
    let out_dir = a.p(&format!("{name}.d"));
    std::fs::create_dir(&out_dir).unwrap();
    let mut args = vec!["seal", "request"];
    args.extend_from_slice(step);
    args.extend(["--out-dir", &out_dir]);
    let (ok_, text) = d.ctl(&args);
    assert!(ok_, "{text}");
    let op = text
        .lines()
        .find_map(|l| l.strip_prefix("operation_id "))
        .unwrap()
        .to_string();
    a.bundle(&out_dir, &op, by, name)
}

/// A team-mode store, a daemon on it, and a KEK rotated by quorum so that a
/// retired KEK waits for its erase.
fn team_daemon(w: &World, tag: &str, defeat: bool) -> (Ccsd, Approvers, PathBuf) {
    let store = private(&w.root, tag);
    stocked_store(&store);
    let d = Ccsd::start(&w.root.join(format!("{tag}.sock")), &store, None, defeat);
    let a = Approvers::new(private(&w.root, &format!("{tag}-ap")));
    // The first roster needs every approver.
    let roster = a.roster();
    let rd = a.p("rr");
    std::fs::create_dir(&rd).unwrap();
    let (ok_, text) = d.ctl(&["team", "request", "roster", &roster, "--out-dir", &rd]);
    assert!(ok_, "{text}");
    let op = text
        .lines()
        .find_map(|l| l.strip_prefix("operation_id "))
        .unwrap()
        .to_string();
    let b = {
        let (req, pay) = (format!("{rd}/{op}.request"), format!("{rd}/{op}.payload"));
        let mut sigs = Vec::new();
        for (id, _) in &a.ids {
            let sig = a.p(&format!("roster.{id}.sig"));
            ok(approver(&[
                "sign",
                "--id",
                id,
                "--key",
                &a.p(&format!("{id}.key")),
                "--request",
                &req,
                "--payload",
                &pay,
                "--out",
                &sig,
                "--yes",
            ]));
            sigs.push(sig);
        }
        let file = a.p("roster.bundle");
        let mut args = vec![
            "bundle",
            "--request",
            &req,
            "--payload",
            &pay,
            "--out",
            &file,
        ];
        for s in &sigs {
            args.push("--sig");
            args.push(s);
        }
        ok(approver(&args));
        file
    };
    let (ok_, text) = d.ctl(&["team", "execute", &b]);
    assert!(ok_, "{text}");
    // A plain rotation is refused in team mode, and a quorum runs it.
    let (ok_, text) = d.ctl(&["seal", "rotate-kek"]);
    assert!(!ok_ && text.contains("QuorumRequired"), "{text}");
    assert!(!store.join("kek/software.kek.retired").exists());
    let rot = quorum(&d, &a, &["rotate-kek"], &["alice", "bob"], "rot");
    let (ok_, text) = d.ctl(&["seal", "rotate-kek", "--bundle", &rot]);
    assert!(ok_, "{text}");
    assert!(store.join("kek/software.kek.retired").exists());
    assert!(d.released());
    (d, a, store)
}

#[test]
fn team_mode_needs_a_quorum_bundle_for_the_retired_seal_erase() {
    let w = world("t");
    let (d, a, store) = team_daemon(&w, "t", false);
    let retired = store.join("kek/software.kek.retired");
    // A plain erase is refused and the retired KEK stays.
    let (ok_, text) = d.ctl(&["seal", "erase-retired"]);
    assert!(!ok_ && text.contains("QuorumRequired"), "{text}");
    assert!(retired.exists(), "the retired KEK survives a plain erase");
    // One approver is below the quorum.
    let one = quorum(&d, &a, &["erase-retired"], &["alice"], "one");
    let (ok_, text) = d.ctl(&["seal", "erase-retired", "--bundle", &one]);
    assert!(!ok_ && text.contains("BelowQuorum"), "{text}");
    assert!(retired.exists());
    // Two of three erase it, once.
    let two = quorum(&d, &a, &["erase-retired"], &["bob", "carol"], "two");
    let (ok_, text) = d.ctl(&["seal", "erase-retired", "--bundle", &two]);
    assert!(ok_ && text.contains("erased retired seal"), "{text}");
    assert!(!retired.exists());
    assert!(d.released());
    let (ok_, text) = d.ctl(&["seal", "erase-retired", "--bundle", &two]);
    assert!(
        !ok_ && text.contains("Replayed"),
        "a bundle is spent once: {text}"
    );
    // The approval is journaled: a restart serves.
    let sock = w.root.join("t2.sock");
    d.kill();
    let d = Ccsd::start(&sock, &store, None, false);
    assert!(d.released());
}

#[test]
fn defeat_the_erase_runs_without_the_quorum_bundle() {
    // With the test-only switch the same plain erase that the test above
    // refuses succeeds and the retired KEK is gone, so that refusal is the
    // quorum rule and not an accident of the setup.
    let w = world("d");
    let (d, _a, store) = team_daemon(&w, "d", true);
    let (ok_, text) = d.ctl(&["seal", "erase-retired"]);
    assert!(ok_, "{text}");
    assert!(!store.join("kek/software.kek.retired").exists());
}
