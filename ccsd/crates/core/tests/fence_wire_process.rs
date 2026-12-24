//! Writer fencing wired into the daemon and restore (ADR 0010, ADR 0025,
//! ADR 0027, feature `ccsd-m5-fencing-wired-into-daemon-and-restore`).
//! Evidence tier: advisory, "local two-process", one UID.
//!
//! REAL: the `ccsd-seal-service` binary (item 1 goes through its socket), the
//! `ccsd` binary as host B on a store the library restored into a new
//! incarnation with fencing configured, and the `ccsd-ctl` binary that reads
//! the fence and submits evidence. Host A is a library runtime that ran,
//! released a secret and was backed up.
//!
//! The kill test (ADR 0025 decision 7) fails every journal write of `ccsd`
//! with a test hook, takes item 1, kills the daemon and restarts it: the
//! journal holds the record of each step `fence.log` holds before any request.
//! Its defeat run restarts with the replay of `fence.log` off.
//!
//! Two more kill tests do the same for refused fence evidence and for a
//! rejected old incarnation (feature
//! `ccsd-incident-block-clear-and-remaining-owed-records`), each with the same
//! defeat run.
//!
//! The run: restore into incarnation 2, start `ccsd`, show a secret release, a
//! policy and an approval refused while fenced, submit each kind of evidence
//! and show serving resume, then show an approval of the old incarnation
//! refused. The defeat run starts `ccsd --test-defeat-fence-gate` and shows the
//! grant going through while fenced.
//!
//! ONE UID, and one machine. NOT PROVEN: a real two-host network, a real
//! hardware or host seal, separate machines, a partitioned host A, the
//! hardened profile of a daemon (the daemon refuses to start in it), real
//! provider and gateway interfaces, a connection or an audit record carrying
//! an incarnation over the wire (no wire message carries one).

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
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use support::LISTEN_WAIT;

use ccsd_core::approval::{ApprovalAction, ApprovalRequest, Bundle};
use ccsd_core::audit::{Action as AuditAction, AuditRecord};
use ccsd_core::fencing::{
    Attestation, Exception, FenceConfig, FenceEvent, FenceSigner, FencingMode, LocalItem1, Roster,
    SignedAttestation, SignedException, Subject, Termination,
};
use ccsd_core::fencing_wire as ew;
use ccsd_core::journal::replay_readonly;
use ccsd_core::operator_seal::{load_instance, OperatorSeal};
use ccsd_core::platform::Profile;
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{
    Config, FencingEvidence, FencingSetup, Freshness, PriorLatch, RestoreRequest, Runtime,
};
use ccsd_protocol::{read_frame, write_frame, Frame, Message};
use zeroize::Zeroizing;

const PW: &[u8] = b"SYNTHETIC-DB-PASSWORD-fence-wire-5c1d";
const ROLE: &str = "/db/app/role";
/// `Refusal::Fence(Fenced)` and `Refusal::Fence(OldIncarnation)` on the wire.
const CODE_FENCED: u16 = 130;
const CODE_OLD: u16 = 131;
const CODE_JOURNAL_FAULT: u16 = 25;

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
    fn start(socket: &Path, store: &Path, id: [u8; 16], fence_cfg: &Path, defeat: bool) -> Ccsd {
        Self::start_with(socket, store, id, fence_cfg, defeat, &[])
    }

    /// [`Ccsd::start`] with the test hooks named in `env`.
    fn start_with(
        socket: &Path,
        store: &Path,
        id: [u8; 16],
        fence_cfg: &Path,
        defeat: bool,
        env: &[(&str, &Path)],
    ) -> Ccsd {
        let _ = std::fs::remove_file(socket);
        let uid = me().to_string();
        let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak());
        cmd.arg("--socket")
            .arg(socket)
            .args(["--allow-uid", &uid, "--admin", &uid, "--responder", &uid])
            .args(["--test-software-seal", "--store"])
            .arg(store)
            .arg("--store-id")
            .arg(hex(&id))
            .arg("--fencing-config")
            .arg(fence_cfg);
        if defeat {
            cmd.arg("--test-defeat-fence-gate");
        }
        let mut child = cmd
            .env_clear()
            .envs(env.iter().copied())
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
        Ccsd {
            child,
            socket: socket.to_path_buf(),
        }
    }

    /// `ccsd-ctl` against this daemon: success and its output.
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
}

impl Ccsd {
    /// SIGKILL, as a crash.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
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

fn release(socket: &Path) -> Message {
    call(socket, Message::SecretRelease { path: ROLE.into() })
}

fn released(m: &Message) -> bool {
    matches!(m, Message::SecretReleased { secret, .. } if secret.expose() == PW)
}

struct Keys {
    infra: FenceSigner,
    ops: Vec<FenceSigner>,
}

fn keys() -> Keys {
    Keys {
        infra: FenceSigner::from_seed(&[31; 32], [31; 16]).unwrap(),
        ops: (0..3u8)
            .map(|i| FenceSigner::from_seed(&[40 + i; 32], [40 + i; 16]).unwrap())
            .collect(),
    }
}

fn key_json(k: &ccsd_core::receipt::PinnedKey) -> String {
    format!(
        r#"{{"key_id":"{}","public_key":"{}"}}"#,
        hex(&k.key_id),
        hex(&k.public_key)
    )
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

struct World {
    _root: tempfile::TempDir,
    _svc: Service,
    svc_sock: PathBuf,
    root: PathBuf,
    keys: Keys,
}

fn world() -> World {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix("fw-")
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = d.path().to_path_buf();
    let svc_sock = root.join("seal.sock");
    let svc = Service::start(&private(&root, "seal"), &svc_sock);
    World {
        _root: d,
        _svc: svc,
        svc_sock,
        root,
        keys: keys(),
    }
}

/// A restored store in incarnation 2, held fenced, and a daemon on it.
struct Host {
    ccsd: Ccsd,
    store: [u8; 16],
    b_dir: PathBuf,
    old: [u8; 16],
    new: [u8; 16],
    fence_cfg: PathBuf,
    providers: PathBuf,
}

fn restored_host(w: &World, tag: u8, mode: FencingMode, lifetime: u64, defeat: bool) -> Host {
    let store = [tag; 16];
    let r = &w.root;
    // Host A: a library runtime at incarnation 1 that serves, then is backed up.
    let a_dir = private(r, &format!("a{tag}"));
    let mut acfg = Config::new(&a_dir, store);
    acfg.admins = BTreeSet::from([me()]);
    let a = Runtime::bootstrap(acfg).unwrap();
    a.apply_policy(me(), &policy(store).encode()).unwrap();
    a.init_vault(me()).unwrap();
    a.store_static_secret(me(), me(), ROLE, Zeroizing::new(PW.to_vec()))
        .unwrap();
    assert_eq!(
        a.release_static_secret(me(), ROLE).unwrap().expose(),
        PW,
        "A serves before the recovery"
    );
    let backup = a_dir.join("backup.vault");
    let info = a.backup_vault(me(), &backup).unwrap();
    a.shutdown_clean().unwrap();
    let old = load_instance(&private(r, &format!("ai{tag}")), true).unwrap();
    OperatorSeal::connect_unix(&w.svc_sock, old, unsafe { libc::getuid() })
        .unwrap()
        .register(store, 1)
        .unwrap();
    // Host B: restore into a new incarnation with fencing configured.
    let b_dir = private(r, &format!("b{tag}"));
    let new = load_instance(&private(r, &format!("bi{tag}")), true).unwrap();
    assert_ne!(old, new);
    let providers = private(r, &format!("prov{tag}"));
    let gateway = private(r, &format!("gate{tag}"));
    std::fs::create_dir(b_dir.join("kek")).unwrap();
    std::fs::set_permissions(b_dir.join("kek"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::copy(
        a_dir.join("kek/software.kek"),
        b_dir.join("kek/software.kek"),
    )
    .unwrap();
    let setup = FencingSetup {
        config: FenceConfig::new(
            Profile::Development,
            mode,
            vec![w.keys.infra.pinned()],
            Roster {
                keys: w.keys.ops.iter().map(FenceSigner::pinned).collect(),
                threshold: 2,
            },
            lifetime,
        ),
        item1: LocalItem1 {
            seal_peer: ccsd_core::operator_seal::SealPeer::own(),
            seal_socket: w.svc_sock.clone(),
            provider_dir: providers.clone(),
            gateway_dir: gateway.clone(),
        },
        old_instance: old,
        new_instance: new,
    };
    let mut bcfg = Config::new(&b_dir, store);
    bcfg.admins = BTreeSet::from([me()]);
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
            prior_latch: PriorLatch::Path(a_dir.join("denial.latch")),
            prior_seal_instance: None,
        },
    )
    .unwrap();
    assert_eq!(report.new_incarnation, 2);
    drop(rt);
    assert!(b_dir.join("fence.log").exists());
    let fence_cfg = r.join(format!("fence{tag}.json"));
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
            key_json(&w.keys.infra.pinned()),
            w.keys
                .ops
                .iter()
                .map(|s| key_json(&s.pinned()))
                .collect::<Vec<_>>()
                .join(","),
            w.svc_sock.display(),
            providers.display(),
            gateway.display(),
            hex(&old),
            hex(&new)
        ),
    )
    .unwrap();
    let ccsd = Ccsd::start(
        &r.join(format!("c{tag}.sock")),
        &b_dir,
        store,
        &fence_cfg,
        defeat,
    );
    Host {
        ccsd,
        store,
        b_dir,
        old,
        new,
        fence_cfg,
        providers,
    }
}

fn field(status: &str, name: &str) -> String {
    status
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{name} ")))
        .unwrap_or_else(|| panic!("no {name} in {status}"))
        .to_string()
}

fn subject(h: &Host, status: &str) -> Subject {
    Subject {
        store_id: h.store,
        old_instance: h.old,
        new_incarnation: field(status, "new_incarnation").parse().unwrap(),
        nonce: unhex(&field(status, "nonce")),
    }
}

fn write(w: &World, name: &str, bytes: &[u8]) -> String {
    let p = w.root.join(name);
    std::fs::write(&p, bytes).unwrap();
    p.display().to_string()
}

/// Everything before evidence: fenced, grants and approvals refused, item 1.
fn until_item1(h: &Host) -> String {
    assert_eq!(
        call(&h.ccsd.socket, Message::ConfirmReconcile),
        Message::ControlOk
    );
    let (ok, status) = h.ccsd.ctl(&["fence", "status"]);
    assert!(ok, "{status}");
    assert_eq!(field(&status, "state"), "fenced");
    assert_eq!(field(&status, "new_incarnation"), "2");
    assert_eq!(
        field(&status, "missing"),
        "item1.seal_revoked,item1.providers_disabled,item1.gateway_removed,item1.incarnation_recorded,item2.evidence"
    );
    // No grant, no policy and no approval is served, whatever its content.
    let m = release(&h.ccsd.socket);
    assert!(refused_with(&m, CODE_FENCED), "grant while fenced: {m:?}");
    let m = call(
        &h.ccsd.socket,
        Message::PolicyApply {
            policy: policy(h.store).encode(),
        },
    );
    assert!(refused_with(&m, CODE_FENCED), "policy while fenced: {m:?}");
    let m = call(&h.ccsd.socket, approval_bundle(h.store, 2));
    assert!(
        refused_with(&m, CODE_FENCED),
        "approval while fenced: {m:?}"
    );
    // Activation without evidence is refused and names what is missing.
    let (ok, text) = h.ccsd.ctl(&["fence", "activate"]);
    assert!(
        !ok && text.contains("Blocked") && text.contains("item2.evidence"),
        "{text}"
    );
    // Item 1 through the real seal service.
    let (ok, text) = h.ccsd.ctl(&["fence", "item1"]);
    assert!(ok, "{text}");
    assert_eq!(field(&text, "missing"), "item2.evidence", "{text}");
    assert!(
        std::fs::read_dir(&h.providers).unwrap().count() == 1,
        "the provider marker exists"
    );
    // Item 1 alone does not activate. Still no grant.
    let (ok, text) = h.ccsd.ctl(&["fence", "activate"]);
    assert!(!ok, "{text}");
    assert!(refused_with(&release(&h.ccsd.socket), CODE_FENCED));
    text
}

/// After activation: serving resumes, and the old incarnation is rejected.
fn after_activation(h: &Host, via_unfenced: bool) {
    let (ok, status) = h.ccsd.ctl(&["fence", "status"]);
    assert!(ok, "{status}");
    assert_eq!(field(&status, "state"), "activated");
    assert_eq!(field(&status, "missing"), "none");
    if via_unfenced {
        assert_eq!(
            field(&status, "unfenced_end_condition"),
            "until host A is rebuilt"
        );
    }
    // Serving resumes: the restored store holds no policy, so apply one.
    assert_eq!(
        call(
            &h.ccsd.socket,
            Message::PolicyApply {
                policy: policy(h.store).encode()
            }
        ),
        Message::PolicyApplied { policy_epoch: 1 }
    );
    assert!(released(&release(&h.ccsd.socket)), "serving resumes");
    // The old incarnation is rejected, the new one gets past the check.
    let m = call(&h.ccsd.socket, approval_bundle(h.store, 1));
    assert!(refused_with(&m, CODE_OLD), "old incarnation: {m:?}");
    let m = call(&h.ccsd.socket, approval_bundle(h.store, 2));
    assert!(
        !refused_with(&m, CODE_OLD) && !refused_with(&m, CODE_FENCED),
        "new incarnation: {m:?}"
    );
}

#[test]
fn infrastructure_evidence_activates_a_restored_store() {
    let w = world();
    let h = restored_host(&w, 1, FencingMode::Infrastructure, 900, false);
    let status = until_item1(&h);
    let s = subject(&h, &status);
    let t = |subject: Subject| {
        w.keys.infra.sign_termination(Termination {
            subject,
            terminated_at: now(),
            not_after: now() + 600,
            key_id: [0; 16],
        })
    };
    // A record for another instance is refused, and the fence is unchanged.
    let forged = write(
        &w,
        "forged.ev",
        &ew::encode_termination(&t(Subject {
            old_instance: h.new,
            ..s
        })),
    );
    let (ok, text) = h.ccsd.ctl(&["fence", "infrastructure", &forged]);
    assert!(!ok && field(&text, "item2") == "none", "{text}");
    // A record signed by a key the daemon does not pin is refused.
    let rogue = FenceSigner::from_seed(&[99; 32], [31; 16]).unwrap();
    let unpinned = write(
        &w,
        "rogue.ev",
        &ew::encode_termination(&rogue.sign_termination(Termination {
            subject: s,
            terminated_at: now(),
            not_after: now() + 600,
            key_id: [0; 16],
        })),
    );
    let (ok, text) = h.ccsd.ctl(&["fence", "infrastructure", &unpinned]);
    assert!(!ok && field(&text, "item2") == "none", "{text}");
    assert!(refused_with(&release(&h.ccsd.socket), CODE_FENCED));
    // The genuine record is taken.
    let good = write(&w, "good.ev", &ew::encode_termination(&t(s)));
    let (ok, text) = h.ccsd.ctl(&["fence", "infrastructure", &good]);
    assert!(ok, "{text}");
    assert_eq!(field(&text, "item2"), "infrastructure_record");
    assert!(
        refused_with(&release(&h.ccsd.socket), CODE_FENCED),
        "verified is not activated"
    );
    let (ok, text) = h.ccsd.ctl(&["fence", "activate"]);
    assert!(ok, "{text}");
    after_activation(&h, false);
    // Activation survives a restart of the daemon.
    let Host {
        ccsd,
        store,
        b_dir,
        fence_cfg,
        ..
    } = h;
    let sock = ccsd.socket.clone();
    drop(ccsd);
    let again = Ccsd::start(&sock, &b_dir, store, &fence_cfg, false);
    let (ok, status) = again.ctl(&["fence", "status"]);
    assert!(ok && field(&status, "state") == "activated", "{status}");
    // Dropping the flag does not skip the fence: the daemon refuses to start.
    drop(again);
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_ccsd").unwrap().leak())
        .arg("--socket")
        .arg(w.root.join("nofence.sock"))
        .args([
            "--allow-uid",
            &me().to_string(),
            "--responder",
            &me().to_string(),
        ])
        .args(["--test-software-seal", "--store"])
        .arg(&b_dir)
        .arg("--store-id")
        .arg(hex(&store))
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("NotConfigured"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_manual_attestation_activates_and_one_signer_does_not() {
    let w = world();
    let h = restored_host(&w, 2, FencingMode::Manual, 900, false);
    let status = until_item1(&h);
    let record = Attestation {
        subject: subject(&h, &status),
        attested_at: now(),
        not_after: now() + 600,
    };
    let one = SignedAttestation {
        signatures: vec![w.keys.ops[0].sign_attestation(&record)],
        record: record.clone(),
    };
    let f = write(&w, "one.ev", &ew::encode_attestation(&one));
    let (ok, text) = h.ccsd.ctl(&["fence", "manual", &f]);
    assert!(!ok && field(&text, "item2") == "none", "{text}");
    let two = SignedAttestation {
        signatures: vec![
            w.keys.ops[0].sign_attestation(&record),
            w.keys.ops[1].sign_attestation(&record),
        ],
        record,
    };
    let f = write(&w, "two.ev", &ew::encode_attestation(&two));
    let (ok, text) = h.ccsd.ctl(&["fence", "manual", &f]);
    assert!(
        ok && field(&text, "item2") == "manual_attestation",
        "{text}"
    );
    let (ok, text) = h.ccsd.ctl(&["fence", "activate"]);
    assert!(ok, "{text}");
    after_activation(&h, false);
}

/// The credential lifetime of the expiry wait case. The "too soon" call must
/// reach core inside it on a loaded host: with 2 s it did not, and core rightly
/// took the wait. The calls between item 1 and that one are each cut off by
/// their client within seconds.
const EXPIRY_LIFETIME_SECS: u64 = 60;

/// Returns once the lifetime has passed since `item1_answered`. Core counts
/// whole seconds, so one more is waited.
fn wait_out_the_lifetime(item1_answered: Instant) {
    let all = Duration::from_secs(EXPIRY_LIFETIME_SECS + 1);
    std::thread::sleep(all.saturating_sub(item1_answered.elapsed()));
}

#[test]
fn the_expiry_wait_activates_only_after_the_lifetime() {
    let w = world();
    let h = restored_host(
        &w,
        3,
        FencingMode::Infrastructure,
        EXPIRY_LIFETIME_SECS,
        false,
    );
    until_item1(&h);
    // Item 1 is done by now, so the lifetime has passed at the latest this
    // long from here.
    let item1_answered = Instant::now();
    let (ok, text) = h.ccsd.ctl(&["fence", "expiry-wait"]);
    assert!(!ok && field(&text, "item2") == "none", "too soon: {text}");
    wait_out_the_lifetime(item1_answered);
    let (ok, text) = h.ccsd.ctl(&["fence", "expiry-wait"]);
    assert!(ok && field(&text, "item2") == "expiry_wait", "{text}");
    let (ok, text) = h.ccsd.ctl(&["fence", "activate"]);
    assert!(ok, "{text}");
    after_activation(&h, false);
}

#[test]
fn the_quorum_exception_activates_in_development_with_its_end_condition() {
    let w = world();
    let h = restored_host(&w, 4, FencingMode::Infrastructure, 900, false);
    let status = until_item1(&h);
    let record = Exception {
        subject: subject(&h, &status),
        signed_at: now(),
        not_after: now() + 600,
        end_condition: "until host A is rebuilt".into(),
    };
    let one = SignedException {
        signatures: vec![w.keys.ops[0].sign_exception(&record)],
        record: record.clone(),
    };
    let f = write(&w, "exc1.ev", &ew::encode_exception(&one));
    let (ok, text) = h.ccsd.ctl(&["fence", "unfenced", &f]);
    assert!(!ok && field(&text, "state") == "fenced", "{text}");
    let two = SignedException {
        signatures: vec![
            w.keys.ops[0].sign_exception(&record),
            w.keys.ops[2].sign_exception(&record),
        ],
        record,
    };
    let f = write(&w, "exc2.ev", &ew::encode_exception(&two));
    let (ok, text) = h.ccsd.ctl(&["fence", "unfenced", &f]);
    assert!(ok && field(&text, "state") == "activated", "{text}");
    after_activation(&h, true);
}

#[test]
fn defeat_a_daemon_that_serves_before_activation_lets_a_grant_through() {
    let w = world();
    let h = restored_host(&w, 5, FencingMode::Infrastructure, 900, true);
    assert_eq!(
        call(&h.ccsd.socket, Message::ConfirmReconcile),
        Message::ControlOk
    );
    let (ok, status) = h.ccsd.ctl(&["fence", "status"]);
    assert!(ok && field(&status, "state") == "fenced", "{status}");
    // The fence is still fenced, and the defeated daemon serves anyway. The
    // honest assertion of the other tests (`refused_with(.., CODE_FENCED)`)
    // fails against it.
    assert!(matches!(
        call(
            &h.ccsd.socket,
            Message::PolicyApply {
                policy: policy(h.store).encode()
            }
        ),
        Message::PolicyApplied { .. }
    ));
    let m = release(&h.ccsd.socket);
    assert!(
        released(&m),
        "the defeated gate lets the grant through: {m:?}"
    );
    assert!(!refused_with(&m, CODE_FENCED));
}

/// How often the journal of `store` holds the record of each of `steps`.
fn step_records(store: &Path, steps: &[FenceEvent]) -> Vec<usize> {
    let mut records = Vec::new();
    replay_readonly(&store.join("journal.log"), |_, a| {
        if let Some(a) = a {
            let r = AuditRecord::decode(&a.bytes).unwrap();
            records.push((r.action, r.outcome, r.detail));
        }
        Ok(())
    })
    .unwrap();
    steps
        .iter()
        .map(|e| {
            let (action, outcome, detail) = e.audit_parts();
            let want = (action as u8, outcome, detail);
            records.iter().filter(|r| **r == want).count()
        })
        .collect()
}

/// Item 1 while no journal write succeeds, a kill, and a restart. Returns the
/// host with the restarted daemon, before any request reaches it, and the
/// four item 1 steps.
fn killed_during_a_journal_fault(
    w: &World,
    tag: u8,
    restart_env: &[(&str, &Path)],
) -> (Host, [FenceEvent; 4]) {
    let mut h = restored_host(w, tag, FencingMode::Infrastructure, 900, false);
    // The restore wrote `requested` and `fenced` to `fence.log` alone: the
    // first start records them.
    let opening = [FenceEvent::Step { tag: 1 }, FenceEvent::Step { tag: 2 }];
    assert_eq!(step_records(&h.b_dir, &opening), [1, 1]);
    let socket = h.ccsd.socket.clone();
    let fail = w.root.join(format!("fail{tag}"));
    // Stop the first daemon, so that one with the hook takes the store.
    h.ccsd.kill();
    h.ccsd = Ccsd::start_with(
        &socket,
        &h.b_dir,
        h.store,
        &h.fence_cfg,
        false,
        &[("CCSD_TEST_JOURNAL_FAIL_FILE", &fail)],
    );
    assert_eq!(call(&socket, Message::ConfirmReconcile), Message::ControlOk);
    std::fs::write(&fail, b"").unwrap();
    let (ok, text) = h.ccsd.ctl(&["fence", "item1"]);
    assert!(!ok && text.contains("JournalFault"), "{text}");
    let item1 = [8, 9, 10, 11].map(|tag| FenceEvent::Step { tag });
    assert_eq!(step_records(&h.b_dir, &item1), [0; 4], "owed, not written");
    h.ccsd.kill();
    std::fs::remove_file(&fail).unwrap();
    h.ccsd = Ccsd::start_with(&socket, &h.b_dir, h.store, &h.fence_cfg, false, restart_env);
    (h, item1)
}

#[test]
fn a_fence_step_owed_at_a_kill_during_a_journal_fault_is_recorded_before_any_answer() {
    let w = world();
    let (mut h, item1) = killed_during_a_journal_fault(&w, 6, &[]);
    // Nothing has been sent to this daemon: the records are there already.
    assert_eq!(step_records(&h.b_dir, &item1), [1; 4]);
    let (ok, status) = {
        assert_eq!(
            call(&h.ccsd.socket, Message::ConfirmReconcile),
            Message::ControlOk
        );
        h.ccsd.ctl(&["fence", "status"])
    };
    assert!(
        ok && field(&status, "missing") == "item2.evidence",
        "{status}"
    );
    // A further start writes none of them twice.
    let socket = h.ccsd.socket.clone();
    h.ccsd.kill();
    h.ccsd = Ccsd::start(&socket, &h.b_dir, h.store, &h.fence_cfg, false);
    assert_eq!(step_records(&h.b_dir, &item1), [1; 4]);
}

#[test]
fn defeat_a_restart_that_does_not_replay_the_fence_log_leaves_the_record_missing() {
    let w = world();
    let on = Path::new("1");
    let (h, item1) = killed_during_a_journal_fault(&w, 7, &[("CCSD_TEST_NO_FENCE_REPLAY", on)]);
    // The daemon serves, and the kill test's assertion fails against it.
    assert_eq!(
        call(&h.ccsd.socket, Message::ConfirmReconcile),
        Message::ControlOk
    );
    assert_eq!(step_records(&h.b_dir, &item1), [0; 4]);
}

/// The outcomes of the journal's records of `action`, in order.
fn outcomes(store: &Path, action: AuditAction) -> Vec<u16> {
    let mut out = Vec::new();
    replay_readonly(&store.join("journal.log"), |_, a| {
        if let Some(a) = a {
            let r = AuditRecord::decode(&a.bytes).unwrap();
            if r.action == action as u8 {
                out.push(r.outcome);
            }
        }
        Ok(())
    })
    .unwrap();
    out
}

/// Restarts the daemon of `h` with the journal fault hook armed by the file it
/// returns, which does not exist yet.
fn with_fault_hook(w: &World, h: &mut Host, tag: u8) -> PathBuf {
    let socket = h.ccsd.socket.clone();
    let fail = w.root.join(format!("fail{tag}"));
    h.ccsd.kill();
    h.ccsd = Ccsd::start_with(
        &socket,
        &h.b_dir,
        h.store,
        &h.fence_cfg,
        false,
        &[("CCSD_TEST_JOURNAL_FAIL_FILE", &fail)],
    );
    assert_eq!(call(&socket, Message::ConfirmReconcile), Message::ControlOk);
    fail
}

fn kill_and_restart(h: &mut Host, restart_env: &[(&str, &Path)]) {
    let socket = h.ccsd.socket.clone();
    h.ccsd.kill();
    h.ccsd = Ccsd::start_with(&socket, &h.b_dir, h.store, &h.fence_cfg, false, restart_env);
}

/// Evidence refused twice, once on a healthy journal and once while no journal
/// write succeeds, then a kill and a restart.
fn evidence_refused_before_a_kill(w: &World, tag: u8, restart_env: &[(&str, &Path)]) -> Host {
    let mut h = restored_host(w, tag, FencingMode::Infrastructure, 900, false);
    let fail = with_fault_hook(w, &mut h, tag);
    // Before item 1, the expiry wait is refused.
    let (ok, text) = h.ccsd.ctl(&["fence", "expiry-wait"]);
    assert!(!ok && field(&text, "item2") == "none", "{text}");
    assert_eq!(outcomes(&h.b_dir, AuditAction::FenceRefused).len(), 1);
    std::fs::write(&fail, b"").unwrap();
    let (ok, text) = h.ccsd.ctl(&["fence", "expiry-wait"]);
    assert!(!ok && text.contains("JournalFault"), "{text}");
    assert_eq!(
        outcomes(&h.b_dir, AuditAction::FenceRefused).len(),
        1,
        "owed, not written"
    );
    std::fs::remove_file(&fail).unwrap();
    kill_and_restart(&mut h, restart_env);
    h
}

#[test]
fn refused_evidence_owed_at_a_kill_is_recorded_before_any_answer() {
    let w = world();
    let mut h = evidence_refused_before_a_kill(&w, 8, &[]);
    // Nothing has been sent to this daemon: both records are there, alike.
    let records = outcomes(&h.b_dir, AuditAction::FenceRefused);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0], records[1]);
    // A further start writes neither twice.
    kill_and_restart(&mut h, &[]);
    assert_eq!(outcomes(&h.b_dir, AuditAction::FenceRefused), records);
}

#[test]
fn defeat_a_restart_without_the_replay_loses_the_refused_evidence() {
    let w = world();
    let off = Path::new("1");
    let h = evidence_refused_before_a_kill(&w, 9, &[("CCSD_TEST_NO_FENCE_REPLAY", off)]);
    assert_eq!(outcomes(&h.b_dir, AuditAction::FenceRefused).len(), 1);
}

/// An activated store rejects an old incarnation while no journal write
/// succeeds, then a kill and a restart.
fn old_incarnation_rejected_before_a_kill(
    w: &World,
    tag: u8,
    restart_env: &[(&str, &Path)],
) -> Host {
    let mut h = restored_host(w, tag, FencingMode::Infrastructure, 2, false);
    until_item1(&h);
    std::thread::sleep(Duration::from_secs(3));
    for step in ["expiry-wait", "activate"] {
        let (ok, text) = h.ccsd.ctl(&["fence", step]);
        assert!(ok, "{text}");
    }
    let fail = with_fault_hook(w, &mut h, tag);
    assert_eq!(
        outcomes(&h.b_dir, AuditAction::OldIncarnationRejected),
        [0u16; 0]
    );
    std::fs::write(&fail, b"").unwrap();
    let m = call(&h.ccsd.socket, approval_bundle(h.store, 1));
    assert!(refused_with(&m, CODE_JOURNAL_FAULT), "{m:?}");
    assert_eq!(
        outcomes(&h.b_dir, AuditAction::OldIncarnationRejected),
        [0u16; 0],
        "owed, not written"
    );
    std::fs::remove_file(&fail).unwrap();
    kill_and_restart(&mut h, restart_env);
    h
}

#[test]
fn a_rejected_old_incarnation_owed_at_a_kill_is_recorded_before_any_answer() {
    let w = world();
    let mut h = old_incarnation_rejected_before_a_kill(&w, 10, &[]);
    let records = outcomes(&h.b_dir, AuditAction::OldIncarnationRejected);
    assert_eq!(records.len(), 1);
    kill_and_restart(&mut h, &[]);
    assert_eq!(
        outcomes(&h.b_dir, AuditAction::OldIncarnationRejected),
        records
    );
}

#[test]
fn defeat_a_restart_without_the_replay_loses_the_rejected_old_incarnation() {
    let w = world();
    let off = Path::new("1");
    let h = old_incarnation_rejected_before_a_kill(&w, 11, &[("CCSD_TEST_NO_FENCE_REPLAY", off)]);
    assert_eq!(
        outcomes(&h.b_dir, AuditAction::OldIncarnationRejected),
        [0u16; 0]
    );
}
