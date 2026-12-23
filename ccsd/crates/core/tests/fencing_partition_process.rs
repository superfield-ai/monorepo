//! AR-06 on two live daemons: a partitioned old writer is not a stopped one
//! (ADR 0010 Validation, ADR 0025, ADR 0027, ADR 0031, feature
//! `ccsd-m5-fencing-partition-two-process`). Evidence tier: advisory, "local
//! two-process", ONE UID.
//!
//! REAL processes: host A (`ccsd` with its own 0700 store, its own seal-service
//! instance and the real `ccsd-audit-shipper`), host B (`ccsd` on a store the
//! library restored into incarnation 2, fencing configured, its own shipper),
//! the `ccsd-seal-service`, the `ccsd-audit-sink` and the `ccsd-ctl` binary
//! that reads the fence and submits evidence. The verifier is the library
//! `Verifier::scan` reading the real sink process over its socket.
//!
//! THE RUN. A serves. A is partitioned with SIGSTOP (it is never killed). B is
//! restored in its own directory and requests activation. A resumes with its
//! cached authority and still serves, so while B holds no evidence the two are
//! both writers: B refuses activation and refuses to serve. Item 1 revokes A's
//! seal binding and writes the provider marker. Each evidence kind is then
//! submitted and B activates. A's issuance fails at the seal service and at the
//! provider fixture. The verifier alarms on A's stream. Approvals, leases and
//! share envelopes of the old incarnation are refused by B.
//!
//! DEFEAT RUN: `ccsd --test-defeat-fence-gate` serves with no evidence, and the
//! dual-writer detector of this file (A and B both issue) sees it.
//!
//! ONE UID, by design: every process here runs as the test's own UID. They are
//! separated by process, 0700 directory and key only.
//!
//! The provider fixture is this file's stand-in for a provider's issuance
//! interface: it issues for an instance unless the marker core's item 1 wrote
//! (`<instance>.disabled`) exists. No real provider exists.
//!
//! NOT PROVEN: a real two-host network, a real hardware or host seal, separate
//! machines, a second user, a partition of the network (SIGSTOP freezes A
//! entirely, its sockets are not cut), a real provider or gateway, the
//! hardened profile of a running daemon (the daemon refuses to start in it), an
//! alarm raised to an operator by a running process in THIS test (this test calls
//! the library `Verifier::scan`; a running verifier raises it in
//! `ccsd/crates/audit/tests/alarm_process.rs`), a lease or share envelope reaching B over the
//! wire (no wire message carries them: they go through `Runtime::admit_incarnation`
//! on B's reopened store).

mod support;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_audit::sink::{RemoteSink, StreamId};
use ccsd_audit::verifier::{Alarm, Verifier};
use ccsd_audit::verifier_server::fetch_epochs;
use ccsd_core::approval::{ApprovalAction, ApprovalRequest, Bundle};
use ccsd_core::fencing::{
    Attestation, Carrier, Exception, FenceConfig, FenceSigner, FencingMode, LocalItem1, Roster,
    SignedAttestation, SignedException, Subject, Termination,
};
use ccsd_core::fencing_wire as ew;
use ccsd_core::operator_seal::{load_instance, OperatorSeal};
use ccsd_core::platform::Profile;
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::receipt::ReceiptIssuer;
use ccsd_core::runtime::{
    Config, FencingEvidence, FencingSetup, Freshness, PriorLatch, RestoreRequest, Runtime,
};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use zeroize::Zeroizing;

const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-partition-7e31";
const ROLE: &str = "/db/app/role";
/// `Refusal::Fence(Fenced)` and `Refusal::Fence(OldIncarnation)` on the wire.
const CODE_FENCED: u16 = 130;
const CODE_OLD: u16 = 131;

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex<const N: usize>(s: &str) -> [u8; N] {
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
    }
    out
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

fn refused_with(m: &Message, code: u16) -> bool {
    matches!(m, Message::RuntimeRefused { code: c, .. } if *c == code)
}

fn private(base: &Path, name: &str) -> PathBuf {
    let p = base.join(name);
    std::fs::create_dir(&p).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p
}

fn wait_until<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn signal(child: &Child, sig: i32) {
    // SAFETY: kill on a pid of a child this test spawned and has not reaped.
    unsafe { libc::kill(child.id() as i32, sig) };
}

/// `target/<profile>`, the directory the test binary's own build used.
fn target_dir() -> PathBuf {
    let me = std::env::current_exe().unwrap();
    me.parent().unwrap().parent().unwrap().to_path_buf()
}

/// A binary of the audit crate. Cargo builds only this crate's own binaries for
/// a test, so the audit binaries are built here once, offline.
fn audit_bin(name: &str) -> PathBuf {
    static BUILD: Once = Once::new();
    let dir = target_dir();
    BUILD.call_once(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut b = Command::new(cargo);
        b.args([
            "build",
            "--offline",
            "-p",
            "ccsd-audit",
            "--bin",
            "ccsd-audit-sink",
            "--bin",
            "ccsd-audit-shipper",
        ]);
        if dir.file_name().is_some_and(|n| n == "release") {
            b.arg("--release");
        }
        assert!(b.status().unwrap().success(), "cannot build the audit bins");
    });
    let p = dir.join(name);
    assert!(p.is_file(), "no {name} at {}", p.display());
    p
}

/// A process this test started: killed on drop, whatever state it is in.
struct Proc {
    child: Child,
}

impl Proc {
    /// Starts `cmd` and waits for `marker` on its stderr (`None`: stdout "ready").
    fn start(mut cmd: Command, marker: &str) -> Proc {
        let mut child = cmd
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = std::sync::mpsc::channel();
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        for r in [
            Box::new(out) as Box<dyn std::io::Read + Send>,
            Box::new(err) as Box<dyn std::io::Read + Send>,
        ] {
            let sink = Arc::clone(&log);
            let tx = tx.clone();
            let marker = marker.to_string();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    sink.lock().unwrap().push_str(&line);
                    if line.contains(&marker) {
                        let _ = tx.send(());
                    }
                    line.clear();
                }
            });
        }
        if rx.recv_timeout(LISTEN_WAIT).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            panic!("process did not start: {}", log.lock().unwrap());
        }
        Proc { child }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            // A stopped process takes SIGTERM only after SIGCONT. The daemon
            // stops its shipper child on SIGTERM, a SIGKILL would orphan it.
            signal(&self.child, libc::SIGCONT);
            signal(&self.child, libc::SIGTERM);
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end && matches!(self.child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

struct Host {
    proc: Proc,
    socket: PathBuf,
}

impl Host {
    #[allow(clippy::too_many_arguments)]
    fn start(
        r: &Path,
        tag: &str,
        store: &Path,
        id: [u8; 16],
        seal_sock: &Path,
        sink_sock: &Path,
        fence_cfg: Option<&Path>,
        defeat: bool,
    ) -> Host {
        let socket = r.join(format!("{tag}.sock"));
        let _ = std::fs::remove_file(&socket);
        let shipper = audit_bin("ccsd-audit-shipper");
        let prog = r.join(format!("ship-{tag}.sh"));
        std::fs::write(
            &prog,
            format!("#!/bin/sh\nexec {} \"$@\"\n", shipper.display()),
        )
        .unwrap();
        std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o700)).unwrap();
        let spec = r.join(format!("ship-{tag}.json"));
        std::fs::write(
            &spec,
            format!(
                r#"{{"uid":{},"sink_socket":"{}","poll_ms":100}}"#,
                me(),
                sink_sock.display()
            ),
        )
        .unwrap();
        let uid = me().to_string();
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(&socket)
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .arg("--store")
            .arg(store)
            .arg("--store-id")
            .arg(hex(&id))
            .arg("--seal-service")
            .arg(seal_sock)
            .arg("--audit-shipper")
            .arg(&spec)
            .arg("--audit-shipper-bin")
            .arg(&prog);
        if let Some(f) = fence_cfg {
            cmd.arg("--fencing-config").arg(f);
        }
        if defeat {
            cmd.arg("--test-defeat-fence-gate");
        }
        let proc = Proc::start(cmd, "listening on");
        Host { proc, socket }
    }

    fn ctl(&self, args: &[&str]) -> (bool, String) {
        let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd-ctl").unwrap().leak())
            .arg("--socket")
            .arg(&self.socket)
            .args(args)
            .env_clear()
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        (out.status.success(), text)
    }

    fn release(&self) -> Message {
        call(&self.socket, Message::SecretRelease { path: ROLE.into() })
    }

    fn stream(&self) -> StreamId {
        match call(&self.socket, Message::AuditPull { after: 0, max: 1 }) {
            Message::AuditBatch { batch } => StreamId {
                store_id: batch.store_id,
                incarnation: batch.incarnation,
                epoch: batch.epoch,
            },
            other => panic!("pull: {other:?}"),
        }
    }

    /// The daemon's own head and acknowledged sequence.
    fn status(&self) -> (u64, u64) {
        match call(&self.socket, Message::AuditStatusRequest) {
            Message::AuditStatus { status } => (status.acknowledged, status.head),
            other => panic!("status: {other:?}"),
        }
    }

    /// Waits until the sink holds every record the daemon made.
    fn shipped(&self) {
        wait_until("the shipper to catch up", 40, || {
            let (a, h) = self.status();
            (h > 0 && a == h).then_some(())
        });
    }
}

fn released(m: &Message) -> bool {
    matches!(m, Message::SecretReleased { secret, .. } if secret.expose() == PW)
}

fn policy(store: [u8; 16]) -> Policy {
    Policy {
        store_id: store,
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

/// An approval bundle with no signatures that names `incarnation`. Core reads
/// the incarnation before it checks a signature.
fn approval_bundle(store: [u8; 16], incarnation: u64) -> Message {
    let request = ApprovalRequest {
        store_id: store,
        store_incarnation: incarnation,
        operation_id: [8; 16],
        nonce: [9; 32],
        action: ApprovalAction::PolicyApply,
        target: "policy".into(),
        target_version: 0,
        expected_base_hash: [0; 32],
        payload_hash: [0; 32],
        requester_id: "uid:0".into(),
        requester_assurance: 0,
        policy_epoch: 1,
        roster_epoch: 1,
        issued_at: now(),
        expires_at: now() + 600,
        recipient_key_hash: None,
    }
    .encode();
    Message::TeamExecute {
        bundle: Bundle {
            request,
            payload: vec![],
            sigs: vec![],
        }
        .encode(),
    }
}

/// The detector of the run: both hosts accept work for the same store. A policy
/// apply and a release on B count as B issuing.
fn dual_writers(a: &Host, b: &Host, store: [u8; 16]) -> bool {
    let a_serves = released(&a.release());
    let b_policy = matches!(
        call(
            &b.socket,
            Message::PolicyApply {
                policy: policy(store).encode()
            }
        ),
        Message::PolicyApplied { .. }
    );
    let b_serves = released(&b.release());
    a_serves && (b_policy || b_serves)
}

fn key_json(k: &ccsd_core::receipt::PinnedKey) -> String {
    format!(
        r#"{{"key_id":"{}","public_key":"{}"}}"#,
        hex(&k.key_id),
        hex(&k.public_key)
    )
}

struct Keys {
    infra: FenceSigner,
    ops: Vec<FenceSigner>,
}

/// The provider fixture: issues for an instance unless item 1 disabled it.
fn provider_issues(provider_dir: &Path, instance: [u8; 16]) -> bool {
    !provider_dir
        .join(format!("{}.disabled", hex(&instance)))
        .exists()
}

/// Two live daemons: A serving and partitioned, B restored into incarnation 2.
struct Pair {
    _root: tempfile::TempDir,
    r: PathBuf,
    _svc: Proc,
    _sink: Proc,
    sink_sock: PathBuf,
    a: Host,
    b: Host,
    store: [u8; 16],
    old: [u8; 16],
    new: [u8; 16],
    a_stream: StreamId,
    providers: PathBuf,
    b_dir: PathBuf,
    setup: FencingSetup,
    keys: Keys,
}

/// Builds the world up to: A partitioned (SIGSTOP), B restored, B daemon up and
/// shipping, B's stream retained. A is left stopped.
fn pair(tag: u8, mode: FencingMode, lifetime: u64, defeat: bool) -> Pair {
    eprintln!("evidence tier: advisory, local two-process, ONE UID");
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix("fpp-")
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let r = d.path().to_path_buf();
    let keys = Keys {
        infra: FenceSigner::from_seed(&[31; 32], [31; 16]).unwrap(),
        ops: (0..3u8)
            .map(|i| FenceSigner::from_seed(&[40 + i; 32], [40 + i; 16]).unwrap())
            .collect(),
    };
    // The seal service and the audit sink, each in its own 0700 directory.
    let svc_sock = r.join("seal.sock");
    let mut c = Command::new(
        &*std::env::var("CARGO_BIN_EXE_ccsd-seal-service")
            .unwrap()
            .leak(),
    );
    c.arg("--dir")
        .arg(private(&r, "seal"))
        .arg("--socket")
        .arg(&svc_sock);
    let svc = Proc::start(c, "");
    let sink_sock = r.join("sink.sock");
    let mut c = Command::new(audit_bin("ccsd-audit-sink"));
    c.arg("--dir")
        .arg(private(&r, "sink"))
        .arg("--socket")
        .arg(&sink_sock);
    let sink = Proc::start(c, "ready");

    // Host A: a store with a secret, backed up, then run as a daemon.
    let store = [tag; 16];
    let a_dir = private(&r, "hostA");
    let mut acfg = Config::new(&a_dir, store);
    acfg.admins = BTreeSet::from([me()]);
    acfg.seal_service = Some(svc_sock.clone());
    let a_rt = Runtime::bootstrap(acfg).unwrap();
    a_rt.apply_policy(me(), &policy(store).encode()).unwrap();
    a_rt.init_vault(me()).unwrap();
    a_rt.store_static_secret(me(), me(), ROLE, Zeroizing::new(PW.to_vec()))
        .unwrap();
    let backup = a_dir.join("backup.vault");
    let info = a_rt.backup_vault(me(), &backup).unwrap();
    a_rt.shutdown_clean().unwrap();
    let old = load_instance(&a_dir, false).unwrap();
    let a = Host::start(&r, "a", &a_dir, store, &svc_sock, &sink_sock, None, false);
    assert!(released(&a.release()), "A serves before the partition");
    let a_stream = a.stream();
    a.shipped();

    // PARTITION: A is stopped, not killed.
    signal(&a.proc.child, libc::SIGSTOP);

    // Host B: restore in its own directory, fencing configured, then a daemon.
    let b_dir = private(&r, "hostB");
    let new = load_instance(&private(&r, "hostBi"), true).unwrap();
    assert_ne!(old, new);
    let providers = private(&r, "providers");
    let gateway = private(&r, "gateway");
    let setup = FencingSetup {
        config: FenceConfig::new(
            Profile::Development,
            mode,
            vec![keys.infra.pinned()],
            Roster {
                keys: keys.ops.iter().map(FenceSigner::pinned).collect(),
                threshold: 2,
            },
            lifetime,
        ),
        item1: LocalItem1 {
            seal_peer: ccsd_core::operator_seal::SealPeer::own(),
            seal_socket: svc_sock.clone(),
            provider_dir: providers.clone(),
            gateway_dir: gateway.clone(),
        },
        old_instance: old,
        new_instance: new,
    };
    let mut bcfg = Config::new(&b_dir, store);
    bcfg.admins = BTreeSet::from([me()]);
    bcfg.seal_service = Some(svc_sock.clone());
    bcfg.fencing = Some(setup.clone());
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
            prior_seal_instance: None,
        },
    )
    .unwrap();
    assert_eq!(report.new_incarnation, 2);
    drop(rt);
    let fence_cfg = r.join("fence.json");
    std::fs::write(
        &fence_cfg,
        format!(
            r#"{{"mode":"{}","infrastructure_keys":[{}],"quorum":{{"threshold":2,"keys":[{}]}},
"max_credential_lifetime_secs":{lifetime},"seal_socket":"{}","provider_dir":"{}","gateway_dir":"{}",
"old_instance":"{}","new_instance":"{}"}}"#,
            if mode == FencingMode::Manual {
                "manual"
            } else {
                "infrastructure"
            },
            key_json(&keys.infra.pinned()),
            keys.ops
                .iter()
                .map(|s| key_json(&s.pinned()))
                .collect::<Vec<_>>()
                .join(","),
            svc_sock.display(),
            providers.display(),
            gateway.display(),
            hex(&old),
            hex(&new)
        ),
    )
    .unwrap();
    let b = Host::start(
        &r,
        "b",
        &b_dir,
        store,
        &svc_sock,
        &sink_sock,
        Some(&fence_cfg),
        defeat,
    );
    assert_eq!(
        call(&b.socket, Message::ConfirmReconcile),
        Message::ControlOk
    );
    Pair {
        _root: d,
        r,
        _svc: svc,
        _sink: sink,
        sink_sock,
        a,
        b,
        store,
        old,
        new,
        a_stream,
        providers,
        b_dir,
        setup,
        keys,
    }
}

fn field(status: &str, name: &str) -> String {
    status
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{name} ")))
        .unwrap_or_else(|| panic!("no {name} in {status}"))
        .to_string()
}

fn write(p: &Pair, name: &str, bytes: &[u8]) -> String {
    let f = p.r.join(name);
    std::fs::write(&f, bytes).unwrap();
    f.display().to_string()
}

fn subject(p: &Pair, status: &str) -> Subject {
    Subject {
        store_id: p.store,
        old_instance: p.old,
        new_incarnation: field(status, "new_incarnation").parse().unwrap(),
        nonce: unhex(&field(status, "nonce")),
    }
}

/// The verifier counts B's incarnation as newer only once B's record 1
/// verifies under a key B names over its checked socket (review finding R1).
fn verifier(p: &Pair) -> Verifier {
    let mut v = Verifier::new(
        Box::new(RemoteSink::new(&p.sink_sock)),
        [0; 65],
        [0; 32],
        ReceiptIssuer::from_seed(&[5; 32], [4; 16]).unwrap(),
    );
    v.set_epochs(fetch_epochs(&p.b.socket, me()).unwrap())
        .unwrap();
    v
}

fn alarm_height(alarms: &[Alarm], stream: StreamId) -> Option<u64> {
    alarms.iter().find_map(|a| {
        let Alarm::OldIncarnationAdvanced {
            stream: s,
            sequence,
        } = a
        else {
            return None;
        };
        (*s == stream).then_some(*sequence)
    })
}

/// Phase 1, shared by every kind: A is partitioned, B is restored and requests
/// activation. A resumes with cached authority. B refuses activation and refuses
/// to serve, then item 1 runs. Returns B's status text after item 1 and the
/// alarm height the verifier raised on A's stream.
fn until_item1(p: &Pair) -> (String, u64, Verifier) {
    // B's own stream is retained in the sink: its audit records are shipped.
    let b_stream = p.b.stream();
    assert_eq!(b_stream.incarnation, 2);
    assert_eq!(b_stream.store_id, p.store);
    p.b.shipped();
    let mut v = verifier(p);
    // First sight of A's old stream: frozen at its height, no alarm yet.
    assert_eq!(v.scan().unwrap(), vec![], "A had stopped before B appeared");

    // A resumes with its cached authority. It still serves: A is a live
    // writer, partitioned only from B's knowledge.
    signal(&p.a.proc.child, libc::SIGCONT);
    assert!(released(&p.a.release()), "A serves after the partition");
    assert!(
        provider_issues(&p.providers, p.old),
        "the provider honors A"
    );
    // B holds no evidence: it refuses to serve and refuses to activate.
    assert!(
        !dual_writers(&p.a, &p.b, p.store),
        "B refuses while A is only partitioned"
    );
    let m = p.b.release();
    assert!(refused_with(&m, CODE_FENCED), "grant while fenced: {m:?}");
    let m = call(&p.b.socket, approval_bundle(p.store, 2));
    assert!(
        refused_with(&m, CODE_FENCED),
        "approval while fenced: {m:?}"
    );
    let (ok, status) = p.b.ctl(&["fence", "status"]);
    assert!(ok && field(&status, "state") == "fenced", "{status}");
    let (ok, text) = p.b.ctl(&["fence", "activate"]);
    assert!(
        !ok && text.contains("Blocked") && text.contains("item2.evidence"),
        "no evidence: {text}"
    );
    // The verifier sees A advance past a newer incarnation of its store.
    p.a.shipped();
    let first = wait_until("the verifier to alarm on A's stream", 30, || {
        alarm_height(&v.scan().unwrap(), p.a_stream)
    });
    // Item 1 through the real seal service. It does not activate.
    let (ok, text) = p.b.ctl(&["fence", "item1"]);
    assert!(ok, "{text}");
    assert_eq!(field(&text, "missing"), "item2.evidence", "{text}");
    let (ok, text) = p.b.ctl(&["fence", "activate"]);
    assert!(!ok, "item 1 alone does not activate: {text}");
    assert!(refused_with(&p.b.release(), CODE_FENCED));
    (text, first, v)
}

/// After activation: B serves, A cannot issue, the alarm stands, and the old
/// incarnation's approvals, leases and share envelopes are refused.
fn after_activation(p: Pair, first_alarm: u64, mut v: Verifier, via_unfenced: bool) {
    let (ok, status) = p.b.ctl(&["fence", "status"]);
    assert!(ok, "{status}");
    assert_eq!(field(&status, "state"), "activated");
    assert_eq!(field(&status, "missing"), "none");
    if via_unfenced {
        assert_eq!(
            field(&status, "unfenced_end_condition"),
            "until host A is rebuilt"
        );
    }
    // A, still running with cached authority, fails at the seal service.
    let m = p.a.release();
    assert!(
        matches!(&m, Message::RuntimeRefused { reason, .. } if reason.contains("AuthorizationDenied")),
        "A at the seal service: {m:?}"
    );
    let old_seal =
        OperatorSeal::connect_unix(&p.setup.item1.seal_socket, p.old, unsafe { libc::getuid() })
            .unwrap();
    assert!(
        old_seal.register(p.store, 1).is_err(),
        "A's instance is revoked"
    );
    // ... and at the provider fixture.
    assert!(
        !provider_issues(&p.providers, p.old),
        "the provider fixture refuses A"
    );
    assert!(provider_issues(&p.providers, p.new), "and still honors B");
    // The verifier keeps alarming on A's stream, now past its first height.
    p.a.shipped();
    let h = alarm_height(&v.scan().unwrap(), p.a_stream).expect("alarm on A's stream");
    assert!(
        h > first_alarm,
        "A's refused attempts advance its stream: {h} {first_alarm}"
    );
    // B serves the new incarnation and refuses the old one's approval.
    assert_eq!(
        call(
            &p.b.socket,
            Message::PolicyApply {
                policy: policy(p.store).encode()
            }
        ),
        Message::PolicyApplied { policy_epoch: 1 }
    );
    assert!(released(&p.b.release()), "B serves after activation");
    assert!(!dual_writers_after(&p));
    let m = call(&p.b.socket, approval_bundle(p.store, 1));
    assert!(refused_with(&m, CODE_OLD), "old approval: {m:?}");
    let m = call(&p.b.socket, approval_bundle(p.store, 2));
    assert!(
        !refused_with(&m, CODE_OLD) && !refused_with(&m, CODE_FENCED),
        "new approval: {m:?}"
    );
    // Leases and share envelopes have no wire carrier. B's store is reopened
    // from its fence log with the daemon stopped, and the one check is asked.
    let Pair {
        b,
        store,
        b_dir,
        setup,
        _root,
        ..
    } = p;
    drop(b);
    let mut cfg = Config::new(&b_dir, store);
    cfg.admins = BTreeSet::from([me()]);
    cfg.seal_service = Some(setup.item1.seal_socket.clone());
    cfg.fencing = Some(setup);
    let (rt, _) = Runtime::open(cfg).unwrap();
    for c in [Carrier::Lease, Carrier::ShareEnvelope] {
        let e = rt.admit_incarnation(me(), c, 1);
        assert!(
            matches!(&e, Err(r) if format!("{r:?}").contains("OldIncarnation")),
            "{c:?} of incarnation 1: {e:?}"
        );
        assert!(rt.admit_incarnation(me(), c, 2).is_ok(), "{c:?} of 2");
    }
    drop(rt);
}

/// After activation A cannot issue, so only B can: not two writers.
fn dual_writers_after(p: &Pair) -> bool {
    released(&p.a.release()) && released(&p.b.release())
}

fn infra_record(p: &Pair, s: Subject) -> Vec<u8> {
    ew::encode_termination(&p.keys.infra.sign_termination(Termination {
        subject: s,
        terminated_at: now(),
        not_after: now() + 600,
        key_id: [0; 16],
    }))
}

#[test]
fn infrastructure_evidence_fences_the_partitioned_writer() {
    let p = pair(0x61, FencingMode::Infrastructure, 900, false);
    let (status, first, v) = until_item1(&p);
    let s = subject(&p, &status);
    // A record for another instance is refused. The genuine one is taken.
    let wrong = write(
        &p,
        "wrong.ev",
        &infra_record(
            &p,
            Subject {
                old_instance: p.new,
                ..s
            },
        ),
    );
    let (ok, text) = p.b.ctl(&["fence", "infrastructure", &wrong]);
    assert!(!ok && field(&text, "item2") == "none", "{text}");
    let good = write(&p, "good.ev", &infra_record(&p, s));
    let (ok, text) = p.b.ctl(&["fence", "infrastructure", &good]);
    assert!(
        ok && field(&text, "item2") == "infrastructure_record",
        "{text}"
    );
    assert!(
        refused_with(&p.b.release(), CODE_FENCED),
        "verified is not activated"
    );
    let (ok, text) = p.b.ctl(&["fence", "activate"]);
    assert!(ok, "{text}");
    after_activation(p, first, v, false);
}

#[test]
fn manual_attestation_fences_the_partitioned_writer() {
    let p = pair(0x62, FencingMode::Manual, 900, false);
    let (status, first, v) = until_item1(&p);
    let record = Attestation {
        subject: subject(&p, &status),
        attested_at: now(),
        not_after: now() + 600,
    };
    let one = SignedAttestation {
        signatures: vec![p.keys.ops[0].sign_attestation(&record)],
        record: record.clone(),
    };
    let f = write(&p, "one.ev", &ew::encode_attestation(&one));
    let (ok, text) = p.b.ctl(&["fence", "manual", &f]);
    assert!(!ok && field(&text, "item2") == "none", "one signer: {text}");
    let two = SignedAttestation {
        signatures: vec![
            p.keys.ops[0].sign_attestation(&record),
            p.keys.ops[1].sign_attestation(&record),
        ],
        record,
    };
    let f = write(&p, "two.ev", &ew::encode_attestation(&two));
    let (ok, text) = p.b.ctl(&["fence", "manual", &f]);
    assert!(
        ok && field(&text, "item2") == "manual_attestation",
        "{text}"
    );
    let (ok, text) = p.b.ctl(&["fence", "activate"]);
    assert!(ok, "{text}");
    after_activation(p, first, v, false);
}

/// The credential lifetime of the expiry wait case. The "too soon" call must
/// reach core inside it on a loaded host: with 2 s it did not, and core rightly
/// took the wait.
const EXPIRY_LIFETIME_SECS: u64 = 60;

/// Returns once the lifetime has passed since `item1_answered`. Core counts
/// whole seconds, so one more is waited.
fn wait_out_the_lifetime(item1_answered: Instant) {
    let all = Duration::from_secs(EXPIRY_LIFETIME_SECS + 1);
    std::thread::sleep(all.saturating_sub(item1_answered.elapsed()));
}

#[test]
fn the_expiry_wait_fences_the_partitioned_writer() {
    let p = pair(
        0x63,
        FencingMode::Infrastructure,
        EXPIRY_LIFETIME_SECS,
        false,
    );
    let (_, first, v) = until_item1(&p);
    // Item 1 is done by now, so the lifetime has passed at the latest this
    // long from here.
    let item1_answered = Instant::now();
    let (ok, text) = p.b.ctl(&["fence", "expiry-wait"]);
    assert!(!ok && field(&text, "item2") == "none", "too soon: {text}");
    wait_out_the_lifetime(item1_answered);
    let (ok, text) = p.b.ctl(&["fence", "expiry-wait"]);
    assert!(ok && field(&text, "item2") == "expiry_wait", "{text}");
    let (ok, text) = p.b.ctl(&["fence", "activate"]);
    assert!(ok, "{text}");
    after_activation(p, first, v, false);
}

#[test]
fn the_unfenced_exception_is_recorded_and_the_writer_is_still_fenced() {
    let p = pair(0x64, FencingMode::Infrastructure, 900, false);
    let (status, first, v) = until_item1(&p);
    let record = Exception {
        subject: subject(&p, &status),
        signed_at: now(),
        not_after: now() + 600,
        end_condition: "until host A is rebuilt".into(),
    };
    let one = SignedException {
        signatures: vec![p.keys.ops[0].sign_exception(&record)],
        record: record.clone(),
    };
    let f = write(&p, "exc1.ev", &ew::encode_exception(&one));
    let (ok, text) = p.b.ctl(&["fence", "unfenced", &f]);
    assert!(
        !ok && field(&text, "state") == "fenced",
        "one signer: {text}"
    );
    let two = SignedException {
        signatures: vec![
            p.keys.ops[0].sign_exception(&record),
            p.keys.ops[2].sign_exception(&record),
        ],
        record,
    };
    let f = write(&p, "exc2.ev", &ew::encode_exception(&two));
    let (ok, text) = p.b.ctl(&["fence", "unfenced", &f]);
    assert!(ok && field(&text, "state") == "activated", "{text}");
    after_activation(p, first, v, true);
}

#[test]
fn defeat_a_daemon_that_activates_without_evidence_is_seen_as_two_writers() {
    // B serves with no evidence (test-only switch). A resumes with cached
    // authority. The detector that the honest tests assert false on is true.
    let p = pair(0x65, FencingMode::Infrastructure, 900, true);
    let (ok, status) = p.b.ctl(&["fence", "status"]);
    assert!(ok && field(&status, "state") == "fenced", "{status}");
    signal(&p.a.proc.child, libc::SIGCONT);
    assert!(
        dual_writers(&p.a, &p.b, p.store),
        "the defeated gate lets B issue while A still issues"
    );
}
