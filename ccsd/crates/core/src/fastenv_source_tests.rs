//! The fastenv wire client against a real fastenv version 1 server
//! (`crate::fastenv_source`, feature `fastenv-serves-attest-and-receipt`).
//! A child of the binding tests, so it shares their policy and principals.
//!
//! REAL: a `fastenv::wire_server::Server` in this process, on a real journal,
//! serving its real unix socket behind the real socket grant gate. The job is
//! a real forked `/bin/sh` held at the real prepare barrier. The watcher's
//! token grants only `attest`, `attest_snapshot` and `present_receipt`. The
//! receipt is signed by CCSD's own `ReceiptSigner`, carried as `ccsd-protocol`
//! message type 66, and verified and consumed by fastenv's own verifier at
//! `activate`. FIXTURE: fastenv's cgroup host is its fixture host, the job
//! lifecycle requests go to the server in process (`Server::answer`), and the
//! watcher's clock is a test counter started at the wall clock, so twenty
//! seconds between renewals pass without waiting. The counter catches up with
//! the wall clock when a session is prepared for binding
//! (`Wire::session_for`), because fastenv checks a receipt's lifetime against
//! the wall clock: a slow setup cannot expire a receipt the watcher just issued.
//! Advisory, development host.

use std::collections::BTreeMap as Map;
use std::path::PathBuf;

use fastenv::activation::{ActivationConfig, Enrollment as FastenvEnrollment};
use fastenv::backend::{Credentials, ImageRef, IncarnationId, Limits, NetworkSpec, ServiceSpec};
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::socket_grant::{Enrollment as GrantEnrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

use super::*;
use crate::fastenv_source::{FastenvSource, PresentFault};
use crate::runtime::{Liveness, LocalState, Refusal};
use crate::watcher::{Outcome, Renewer};

const JOBS: &str = "jobs";
const WATCHER: &str = "ccsd-watcher";
const AUDIENCE: &str = "fastenv-dom";

fn wall() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn ccsd_enrollment(pinned_peer: &str) -> crate::binding::Enrollment {
    crate::binding::Enrollment {
        domain: "dom".into(),
        audience: AUDIENCE.into(),
        issuer_id: [7; 16],
        key_epoch: 3,
        pinned_peer: pinned_peer.into(),
    }
}

struct Wire {
    _root: tempfile::TempDir,
    _dir: tempfile::TempDir,
    server: Arc<wire_server::Server>,
    sock: PathBuf,
    token: String,
    time: Arc<AtomicU64>,
    clock: Clock,
    rt: Arc<Runtime>,
    /// The peer string of the real server, as the source reports it.
    peer: String,
    signer_public: [u8; 65],
    watcher: Arc<Watcher<FastenvSource>>,
}

fn wire(tag: &str) -> Wire {
    wire_pinned(tag, None)
}

/// A real fastenv server enrolled with the receipt key of a real CCSD watcher.
/// `pin` overrides the watcher's pinned peer.
fn wire_pinned(tag: &str, pin: Option<&str>) -> Wire {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = tempfile::Builder::new()
        .prefix(&format!("ccsd-fe-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    let signer = ReceiptSigner::generate().unwrap();
    let signer_public = signer.public_key();

    // ---- fastenv, with CCSD's receipt key enrolled ----
    let host = fixture::Host::new(&root.path().join("host")).unwrap();
    let job = root.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let boot = host_boot_id().unwrap();
    let mut cfg = wire_server::Config::new(
        root.path().join("state"),
        &boot,
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec![fastenv::conformance::CORE_PROFILE.to_owned()];
    cfg.activation = Some(ActivationConfig {
        enrollment: FastenvEnrollment {
            issuer_id: [7; 16],
            key_epoch: 3,
            audience: AUDIENCE.into(),
            domain: "dom".into(),
            public_key: signer_public,
        },
        // The epoch of `std_policy`, which core puts in every receipt.
        policy_epoch: 1,
        slots: vec![],
        resources: Default::default(),
        prepare_ttl_ms: 600_000,
    });
    let server = wire_server::Server::open(
        cfg,
        Arc::new(PlainHold {
            dir: job,
            defeat: None,
        }),
        Box::new(host.probe()),
    )
    .unwrap();

    // The watcher's identity: this process, enrolled as its own principal, with
    // a token that may read attest and present receipts and nothing else.
    let pid = std::process::id();
    let seen = fastenv::recovery::observe_proc(std::path::Path::new("/proc"), pid)
        .unwrap()
        .unwrap();
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    let peer = Peer {
        uid,
        pid,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    };
    server
        .authority()
        .enroll(GrantEnrollment::controller(WATCHER, &peer, &boot))
        .unwrap();
    let ops = ["attest", "attest_snapshot", "present_receipt"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let grant = Grant {
        ops,
        ..Default::default()
    };
    let issued = server
        .authority()
        .issue_root(WATCHER, "job-ccsd-watcher", grant, None, None)
        .expect("issue the watcher's token");
    let sock = root.path().join("s");
    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });

    // ---- CCSD core and its watcher, on a test clock started at the wall clock ----
    let dir = tempfile::tempdir().unwrap();
    let time = Arc::new(AtomicU64::new(wall()));
    let t = Arc::clone(&time);
    let clock: Clock = Arc::new(move || t.load(Ordering::SeqCst));
    let mut c = Config::new(dir.path(), STORE);
    c.admins = BTreeSet::from([ADMIN]);
    c.responders = BTreeSet::from([RESPONDER]);
    c.clock = Arc::clone(&clock);
    let rt = Runtime::bootstrap(c).unwrap();
    rt.apply_policy(ADMIN, &std_policy().encode()).unwrap();
    let token = issued.token.expose().to_owned();
    let source = FastenvSource::new(sock.clone(), token.clone(), Arc::clone(&clock));
    let real_peer = source.peer();
    assert!(
        real_peer.starts_with("fastenv uid="),
        "the source reads the server's peer: {real_peer:?}"
    );
    let watcher = Watcher::new(
        source,
        ccsd_enrollment(pin.unwrap_or(&real_peer)),
        signer,
        Arc::clone(&clock),
        15,
    );
    Wire {
        _root: root,
        _dir: dir,
        server,
        sock,
        token,
        time,
        clock,
        rt: Arc::new(rt),
        peer: real_peer,
        signer_public,
        watcher: Arc::new(watcher),
    }
}

fn reason(r: &Value) -> String {
    r["error"]["refusal"]["reason"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| r.to_string())
}

impl Wire {
    fn now(&self) -> u64 {
        self.time.load(Ordering::SeqCst)
    }

    fn advance(&self, s: u64) {
        self.time.fetch_add(s, Ordering::SeqCst);
    }

    /// A second client on the watcher's token: what presents receipts.
    fn client(&self) -> FastenvSource {
        FastenvSource::new(
            self.sock.clone(),
            self.token.clone(),
            Arc::clone(&self.clock),
        )
    }

    fn call(&self, service: &str, n: u64, inc: Option<&str>, body: Value) -> Value {
        let mut req = json!({
            "protocol": 1,
            "session": uuid(1),
            "request": uuid(n),
            "scope": {"deployment_id": "dep", "service_id": service},
            "expected_generation": 1,
            "body": body,
        });
        if let Some(i) = inc {
            req["incarnation"] = json!(i);
        }
        // A create names no generation yet: it makes the first one.
        if body["op"] == json!("create") {
            req.as_object_mut().unwrap().remove("expected_generation");
        }
        self.server.answer(JOBS, &req)
    }

    fn spec(&self, mode: &str) -> ServiceSpec {
        ServiceSpec {
            image: ImageRef {
                repository: "acme/render".into(),
                digest: format!("sha256:{}", "c".repeat(64)),
            },
            command: vec!["/bin/sh".into(), "-c".into(), "exec sleep 300".into()],
            env: Map::new(),
            network: NetworkSpec::default(),
            limits: Limits {
                memory_bytes: Some(256 << 20),
                cpus: Some(1.0),
                pids: Some(64),
                disk_bytes: Some(64 << 20),
                wall_clock_secs: Some(0),
            },
            tier: "grant".into(),
            profile: fastenv::conformance::CORE_PROFILE.into(),
            credentials: Credentials { mode: mode.into() },
            volumes: vec![],
            files: vec![],
            readiness: None,
            incarnation_env: None,
            image_user: None,
        }
    }

    /// Creates and prepares one service: its job is held at the barrier.
    fn prepare(&self, service: &str, base: u64, mode: &str) -> IncarnationId {
        let r = self.call(
            service,
            base,
            None,
            json!({"op": "create", "spec": self.spec(mode)}),
        );
        assert_eq!(r["ok"], json!(true), "create: {r}");
        let r = self.call(service, base + 1, None, json!({"op": "prepare"}));
        assert_eq!(r["ok"], json!(true), "prepare: {r}");
        let inc = r["result"]["result"]["incarnation"]
            .as_str()
            .unwrap_or_else(|| panic!("{r}"));
        IncarnationId::parse(inc).unwrap()
    }

    fn activate(&self, service: &str, n: u64, inc: &IncarnationId) -> Value {
        self.call(service, n, Some(inc.as_str()), json!({"op": "activate"}))
    }

    fn stop(&self, service: &str, n: u64, inc: &IncarnationId) -> Value {
        self.call(
            service,
            n,
            Some(inc.as_str()),
            json!({"op": "stop", "grace_secs": 1}),
        )
    }

    /// A CCSD session prepared for the incarnation fastenv prepared, and the
    /// intent the orchestrator holds for it. The intent is never evidence.
    ///
    /// The test clock first catches up with the wall clock, never moving back.
    /// The receipt the watcher binds next is stamped on the test clock, and
    /// fastenv's activate checks its 15 s lifetime against the wall clock. A
    /// counter left where `wire()` started it would issue that receipt already
    /// expired after a setup slower than 15 s (seen under load, 6 November
    /// 2026). It is still a counter, not the wall clock itself, so renewals
    /// can skip ahead. A tick during the bind is safe: the watcher reads its
    /// `now` after `attest` answers (feature `ccsd-watcher-bind-clock-order`).
    fn session_for(&self, inc: &IncarnationId) -> ([u8; 16], BindingIntent) {
        self.time.fetch_max(wall(), Ordering::SeqCst);
        let rec = self
            .server
            .prepared_activation(inc)
            .expect("a prepared record");
        let mut r = request();
        r.upstream_lifetime_secs = None;
        r.local_lifetime_secs = 60;
        let id = self
            .rt
            .prepare_session(
                APP,
                crate::runtime::SessionIds {
                    service_id: rec.service_id,
                    incarnation_id: rec.incarnation_id,
                    nonce: rec.nonce,
                    digest: rec.digest,
                    job_deadline: None,
                },
                r,
            )
            .unwrap();
        let intent = BindingIntent {
            uid: APP,
            session_id: id,
            domain: rec.domain.clone(),
            deployment: rec.deployment.clone(),
            service_id: rec.service_id,
            generation: rec.generation,
            incarnation_id: rec.incarnation_id,
            digest: rec.digest,
            nonce: rec.nonce,
        };
        (id, intent)
    }
}

// ---- the whole loop against a real server -------------------------------------

#[test]
fn a_real_fastenv_workload_binds_renews_while_running_and_lapses_after_it_ends() {
    let w = wire("loop");
    let inc = w.prepare("render", 10, "ccsd-proxy");

    // attest over the wire returns the prepared record and process identity.
    let (id, intent) = w.session_for(&inc);
    let receipt = w.watcher.bind(&w.rt, &intent).expect("bind through attest");
    assert_eq!(receipt.body.incarnation_id, intent.incarnation_id);
    assert_eq!(receipt.body.nonce, intent.nonce);
    assert_eq!(receipt.body.audience, AUDIENCE);

    // Without a receipt the job is held and runs nothing.
    let r = w.activate("render", 12, &inc);
    assert_eq!(r["ok"], json!(false), "{r}");

    // The receipt crosses fastenv's wire as message type 66 and fastenv's own
    // verifier accepts CCSD's signature at activate.
    w.client().present_receipt(&receipt).expect("present");
    let r = w.activate("render", 13, &inc);
    assert_eq!(r["ok"], json!(true), "activate: {r}");

    // Running: the snapshot shows it, and use is authorized.
    w.watcher
        .reconcile()
        .expect("reconcile through attest_snapshot");
    w.watcher
        .authorize_use(&w.rt, APP, id)
        .expect("use while running");

    // Renewed while running, past the 60 s bound of an unrenewed session.
    let renewer = Renewer::new(Arc::clone(&w.watcher), Arc::clone(&w.rt), w.clock.clone());
    let start = w.now();
    let mut renewals = 0;
    for _ in 0..90 {
        w.advance(1);
        for (sid, o) in renewer.tick() {
            assert_eq!(sid, id);
            match o {
                Outcome::Renewed { .. } => renewals += 1,
                Outcome::NotDue => {}
                other => panic!("while running: {other:?}"),
            }
        }
        w.watcher
            .authorize_use(&w.rt, APP, id)
            .unwrap_or_else(|f| panic!("use refused while running at +{}: {f:?}", w.now() - start));
    }
    assert!(renewals >= 4, "renewed every 20 s: {renewals}");
    let v = w.rt.session_view(APP, id).unwrap();
    assert_eq!(v.local, LocalState::Active);
    assert!(v.local_expires_at > start + 60, "outlived the first window");

    // The job ends. The next reconciliation sees it exited and the session
    // lapses for good.
    let r = w.stop("render", 14, &inc);
    assert_eq!(r["ok"], json!(true), "stop: {r}");
    let mut lapsed = None;
    for _ in 0..25 {
        w.advance(1);
        for (_, o) in renewer.tick() {
            assert!(
                !matches!(o, Outcome::Renewed { .. }),
                "renewed after the job ended"
            );
            if let Outcome::Lapsed(f) = o {
                lapsed = Some(f);
            }
        }
    }
    assert_eq!(lapsed, Some(UseFault::Gone));
    assert_eq!(
        w.watcher.authorize_use(&w.rt, APP, id),
        Err(UseFault::NotBound)
    );
}

// ---- defeat runs ---------------------------------------------------------------

#[test]
fn defeat_run_a_receipt_for_another_incarnation_is_refused_wrong_incarnation() {
    let w = wire("wrong");
    let a = w.prepare("render-a", 20, "ccsd-proxy");
    let b = w.prepare("render-b", 30, "ccsd-proxy");
    let (_, ia) = w.session_for(&a);
    let (_, ib) = w.session_for(&b);
    let ra = w.watcher.bind(&w.rt, &ia).unwrap();
    let rb = w.watcher.bind(&w.rt, &ib).unwrap();

    // CCSD's own verifier refuses A's receipt for B.
    let verifier = ReceiptVerifier::new(&ccsd_enrollment(&w.peer), &w.signer_public).unwrap();
    let want_b = Expected {
        incarnation_id: ib.incarnation_id,
        nonce: ib.nonce,
        digest: ib.digest,
        service_id: ib.service_id,
        policy_epoch: 1,
    };
    assert_eq!(
        verifier.verify_and_consume(&ra, &want_b, w.now()),
        Err(ReceiptFault::WrongIncarnation)
    );

    // fastenv refuses it at activate, over the wire, and B runs nothing.
    let client = w.client();
    client
        .present_receipt_for(&ib.incarnation_id, &ra)
        .expect("presenting verifies nothing");
    let r = w.activate("render-b", 32, &b);
    assert_eq!(r["ok"], json!(false), "{r}");
    assert_eq!(reason(&r), "wrong-incarnation", "{r}");
    let snap = w.watcher.source().snapshot().unwrap();
    assert_eq!(
        snap.incarnations.get(&ib.incarnation_id),
        Some(&IncarnationState::Prepared),
        "B is still held"
    );

    // B's own receipt still activates it.
    client.present_receipt(&rb).unwrap();
    let r = w.activate("render-b", 33, &b);
    assert_eq!(r["ok"], json!(true), "{r}");
}

#[test]
fn defeat_run_a_watcher_pinned_to_another_peer_is_not_enrolled() {
    // SAFETY: getuid cannot fail.
    let other = format!(
        "fastenv uid={} at /run/other.sock",
        unsafe { libc::getuid() } + 1
    );
    let w = wire_pinned("pin", Some(&other));
    let inc = w.prepare("render", 40, "ccsd-proxy");
    let (id, intent) = w.session_for(&inc);
    assert_ne!(w.peer, other);
    assert_eq!(w.watcher.bind(&w.rt, &intent), Err(BindFault::NotEnrolled));
    assert_eq!(w.watcher.reconcile(), Err(UseFault::Stale));
    assert_eq!(
        w.watcher.authorize_use(&w.rt, APP, id),
        Err(UseFault::NotBound)
    );

    // The same server, with the watcher pinned to its real peer, binds.
    let control = Watcher::new(
        FastenvSource::new(w.sock.clone(), w.token.clone(), w.clock.clone()),
        ccsd_enrollment(&w.peer),
        ReceiptSigner::generate().unwrap(),
        w.clock.clone(),
        15,
    );
    control
        .bind(&w.rt, &intent)
        .expect("pinned to the real peer");
}

// ---- a workload outside any fastenv incarnation --------------------------------

#[test]
fn a_legacy_launcher_workload_outside_any_fastenv_incarnation_is_refused_by_name() {
    let w = wire("legacy");
    // A workload on Melt's legacy launcher has no fastenv incarnation. Its
    // orchestrator can only name one it made up.
    let made_up: [u8; 16] = *b"legacy-launcher!";
    let mut r = request();
    r.upstream_lifetime_secs = None;
    r.local_lifetime_secs = 60;
    let id =
        w.rt.prepare_session(
            APP,
            crate::runtime::SessionIds {
                service_id: [1; 16],
                incarnation_id: made_up,
                nonce: [2; 16],
                digest: [3; 32],
                job_deadline: None,
            },
            r,
        )
        .unwrap();
    let intent = BindingIntent {
        uid: APP,
        session_id: id,
        domain: "dom".into(),
        deployment: "dep".into(),
        service_id: [1; 16],
        generation: 1,
        incarnation_id: made_up,
        digest: [3; 32],
        nonce: [2; 16],
    };
    // fastenv has no prepared record for it: refused by name, no receipt.
    assert_eq!(
        w.watcher.bind(&w.rt, &intent),
        Err(BindFault::UnknownIncarnation)
    );
    // The watcher grants no use of an unbound session.
    assert_eq!(
        w.watcher.authorize_use(&w.rt, APP, id),
        Err(UseFault::NotBound)
    );
    // A caller-forwarded claim of liveness is weaker evidence, and core
    // refuses it: the session was never bound.
    let claimed = Liveness {
        incarnation_id: made_up,
        observed_at: w.now(),
    };
    assert_eq!(
        w.rt.authorize_use(APP, id, claimed).map(|_| ()),
        Err(Refusal::Replay)
    );

    // A credential-free fastenv job is not a `ccsd-proxy` incarnation either.
    let free = w.prepare("plain", 50, "none");
    let free_id: [u8; 16] = fastenv::activation::uuid_bytes(free.as_str()).unwrap();
    assert_eq!(
        w.watcher.source().attest(&free_id),
        Err(SourceError::NotFound)
    );
    // Presenting a receipt for it is refused by name.
    let stray = w.client();
    let rec = ReceiptBody {
        issuer_id: [7; 16],
        key_epoch: 3,
        audience: AUDIENCE.into(),
        domain: "dom".into(),
        deployment: "dep".into(),
        service_id: [1; 16],
        generation: 1,
        incarnation_id: free_id,
        digest: [3; 32],
        nonce: [2; 16],
        session_id: id,
        policy_epoch: 1,
        issued_at: w.now(),
        expires_at: w.now() + 10,
    };
    let forged = ActivationReceipt {
        body: rec,
        signature: [0; 64],
    };
    assert_eq!(
        stray.present_receipt(&forged),
        Err(PresentFault::Refused("no-prepared-record".into()))
    );
}
