// credential_activation.rs — the native runtime consumes CCSD activation evidence before it releases
// a credentialed entrypoint (feature `fastenv-credential-activation`).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "Credential activation, as implemented"
//   - docs/technical/runtime-architecture/07-credentials-ccsd.md, "Activation protocol"
//   - ccsd/docs/architecture.md, the binding capability row
//
// REAL: a `wire_server::Server` on a real journal, ledger and recovery pass, a real forked job held at
// the real prepare barrier, a real ES256 verification, and a durably fsynced consumption log. The
// immediate-use entrypoint is a real `/bin/sh` that records a marker file the moment it runs. Code
// that runs is credential use: a marker before a verified receipt is an unauthorized access.
// FIXTURE: the receipt signer (`activation::fixture::FixtureSigner`) is a throwaway key. CCSD owns the
// real signing identity. The cgroup tree is the wire server's fixture host. Nothing here is
// interoperability evidence with a real CCSD and nothing here is grant-tier proof: it is advisory,
// developer-host evidence. A crash is a daemon dropped at a named boundary (its barrier closes), not
// a SIGKILL.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fastenv::activation::{
    self, fixture::FixtureSigner, Activation, ActivationConfig, Enrollment, PreparedRecord,
    ReceiptBody, ReceiptFault,
};
use fastenv::backend::*;
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

const PRINCIPAL: &str = "caller";
const ISSUER: [u8; 16] = [7; 16];
const AUDIENCE: &str = "fastenv-native@host-1";
const DOMAIN: &str = "domain-a";
const SLOT: &str = "proxy";
const RESOURCE: &str = "proxy-mount";

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn digest() -> String {
    format!("sha256:{}", "c".repeat(64))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

struct Rig {
    root: tempfile::TempDir,
    server: Arc<wire_server::Server>,
    signer: Arc<FixtureSigner>,
    /// The host directory the entrypoints write their markers to.
    job: PathBuf,
    /// The same directory as the job sees it: `job` under `PlainHold`, `/workspace` under fastenv-ns.
    inside: PathBuf,
}

fn enrollment(signer: &FixtureSigner) -> Enrollment {
    Enrollment {
        issuer_id: ISSUER,
        key_epoch: 3,
        audience: AUDIENCE.into(),
        domain: DOMAIN.into(),
        public_key: signer.public_key(),
    }
}

fn act_cfg(signer: &FixtureSigner) -> ActivationConfig {
    ActivationConfig {
        enrollment: enrollment(signer),
        policy_epoch: 9,
        slots: vec![SLOT.into()],
        resources: BTreeSet::from([RESOURCE.to_owned(), "other-mount".to_owned()]),
        prepare_ttl_ms: 60_000,
    }
}

/// PlainHold that does not claim the release environment: a launcher installed before it.
struct NoReleaseEnv(PlainHold);

impl fastenv::launcher::barrier::HoldLauncher for NoReleaseEnv {
    fn name(&self) -> String {
        "plain-hold-no-release-env".into()
    }
    fn sentinel(&self, tag: &str) -> (String, PathBuf) {
        self.0.sentinel(tag)
    }
    fn prepare(
        &self,
        argv: &[String],
        barrier: std::os::fd::OwnedFd,
    ) -> std::io::Result<fastenv::launcher::barrier::Held> {
        self.0.prepare(argv, barrier)
    }
}

fn open_at(
    root: &std::path::Path,
    signer: &Arc<FixtureSigner>,
    with_activation: bool,
    tweak: impl FnOnce(&mut wire_server::Config),
) -> Arc<wire_server::Server> {
    open_with(root, signer, with_activation, tweak, true)
}

fn open_with(
    root: &std::path::Path,
    signer: &Arc<FixtureSigner>,
    with_activation: bool,
    tweak: impl FnOnce(&mut wire_server::Config),
    release_env: bool,
) -> Arc<wire_server::Server> {
    let host = fixture::Host::new(&root.join("host")).unwrap();
    let job = root.join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        root.join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec![fastenv::conformance::CORE_PROFILE.to_owned()];
    if with_activation {
        cfg.activation = Some(act_cfg(signer));
    }
    tweak(&mut cfg);
    let plain = PlainHold {
        dir: job,
        defeat: None,
    };
    let launcher: Arc<dyn fastenv::launcher::barrier::HoldLauncher> = if release_env {
        Arc::new(plain)
    } else {
        Arc::new(NoReleaseEnv(plain))
    };
    wire_server::Server::open(cfg, launcher, Box::new(host.probe())).unwrap()
}

/// The server of `open_with`, with `launcher` holding its jobs instead of `PlainHold`.
fn open_with_launcher(
    root: &std::path::Path,
    signer: &Arc<FixtureSigner>,
    launcher: Arc<dyn fastenv::launcher::barrier::HoldLauncher>,
    tweak: impl FnOnce(&mut wire_server::Config),
) -> Arc<wire_server::Server> {
    let host = fixture::Host::new(&root.join("host")).unwrap();
    let mut cfg = wire_server::Config::new(
        root.join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec![fastenv::conformance::CORE_PROFILE.to_owned()];
    cfg.activation = Some(act_cfg(signer));
    tweak(&mut cfg);
    wire_server::Server::open(cfg, launcher, Box::new(host.probe())).unwrap()
}

fn rig(tag: &str, tweak: impl FnOnce(&mut wire_server::Config)) -> Rig {
    rig_with(tag, tweak, true)
}

fn rig_with(tag: &str, tweak: impl FnOnce(&mut wire_server::Config), release_env: bool) -> Rig {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = tempfile::Builder::new()
        .prefix(&format!("fe-cred-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    let signer = Arc::new(FixtureSigner::generate());
    let server = open_with(root.path(), &signer, true, tweak, release_env);
    let job = root.path().join("job");
    Rig {
        root,
        server,
        signer,
        inside: job.clone(),
        job,
    }
}

impl Rig {
    fn spec(&self, service: &str, mode: &str) -> ServiceSpec {
        ServiceSpec {
            image: ImageRef {
                repository: "acme/render".into(),
                digest: digest(),
            },
            // The immediate-use entrypoint: the first thing it does is "use the credential".
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!(
                    "echo used >> {}/used-{service}; exec sleep 300",
                    self.inside.display()
                ),
            ],
            env: BTreeMap::new(),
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

    fn call(&self, service: &str, n: u64, g: Option<u64>, inc: Option<&str>, body: Value) -> Value {
        let mut req = json!({
            "protocol": 1,
            "session": uuid(1),
            "request": uuid(n),
            "scope": {"deployment_id": "shop", "service_id": service},
            "body": body,
        });
        if let Some(g) = g {
            req["expected_generation"] = json!(g);
        }
        if let Some(i) = inc {
            req["incarnation"] = json!(i);
        }
        self.server.answer(PRINCIPAL, &req)
    }

    fn create(&self, service: &str, n: u64, mode: &str) -> Value {
        self.call(
            service,
            n,
            None,
            None,
            json!({"op": "create", "spec": self.spec(service, mode)}),
        )
    }

    fn prepare(&self, service: &str, n: u64) -> Value {
        self.call(service, n, Some(1), None, json!({"op": "prepare"}))
    }

    fn activate(&self, service: &str, n: u64, inc: &str) -> Value {
        self.call(service, n, Some(1), Some(inc), json!({"op": "activate"}))
    }

    fn scope(&self, service: &str) -> Scope {
        Scope {
            deployment_id: DeploymentId::parse("shop").unwrap(),
            service_id: ServiceId::parse(service).unwrap(),
        }
    }

    fn bind(&self, service: &str, slot: &str, resource: &str) -> Result<(), String> {
        self.server
            .bind_resource(
                PRINCIPAL,
                &self.scope(service),
                Generation::new(1).unwrap(),
                slot,
                resource,
            )
            .map_err(|r| r.reason)
    }

    /// A credentialed service created, its slot bound, and prepared: held at the barrier.
    fn prepared(&self, service: &str, n: u64) -> (IncarnationId, PreparedRecord) {
        assert_eq!(self.create(service, n, "ccsd-proxy")["ok"], json!(true));
        self.bind(service, SLOT, RESOURCE).unwrap();
        let r = self.prepare(service, n + 1);
        assert_eq!(r["ok"], json!(true), "{r}");
        let inc = IncarnationId::parse(inc_of(&r).as_str()).unwrap();
        let rec = self
            .server
            .prepared_activation(&inc)
            .expect("a prepared record");
        (inc, rec)
    }

    fn lifecycle(&self, inc: &IncarnationId) -> Lifecycle {
        self.server.journal().incarnation(inc).unwrap().lifecycle
    }

    fn used(&self, service: &str) -> bool {
        self.job.join(format!("used-{service}")).exists()
    }

    /// What the env probe saw, without waiting.
    fn seen_now(&self, service: &str) -> Option<Vec<u8>> {
        std::fs::read(self.job.join(format!("env-{service}"))).ok()
    }

    fn wait_used(&self, service: &str) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if self.used(service) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

fn inc_of(r: &Value) -> String {
    r["result"]["result"]["incarnation"]
        .as_str()
        .unwrap_or_else(|| panic!("{r}"))
        .to_owned()
}

/// The body CCSD would sign for exactly this prepared record.
fn body_for(rec: &PreparedRecord) -> ReceiptBody {
    let now = now_secs();
    ReceiptBody {
        issuer_id: ISSUER,
        key_epoch: 3,
        audience: AUDIENCE.into(),
        domain: DOMAIN.into(),
        deployment: rec.deployment.clone(),
        service_id: rec.service_id,
        generation: rec.generation,
        incarnation_id: rec.incarnation_id,
        digest: rec.digest,
        nonce: rec.nonce,
        session_id: [5; 16],
        policy_epoch: rec.policy_epoch,
        issued_at: now,
        expires_at: now + 20,
    }
}

fn reason(r: &Value) -> String {
    r["error"]["refusal"]["reason"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| r.to_string())
}

// ---- tests ------------------------------------------------------------------

#[test]
fn an_entrypoint_that_asks_for_its_credential_at_once_runs_nothing_until_a_verified_receipt() {
    let r = rig("hold", |_| {});
    let (inc, rec) = r.prepared("render", 10);
    // Binding is delayed. The held job has had every chance to run.
    std::thread::sleep(Duration::from_millis(400));
    assert!(!r.used("render"), "code ran before any receipt");
    assert_eq!(r.lifecycle(&inc), Lifecycle::Prepared);

    // No receipt presented: refused by name, still held.
    let a = r.activate("render", 20, inc.as_str());
    assert_eq!(a["ok"], json!(false), "{a}");
    assert!(reason(&a).contains("activation-receipt-required"), "{a}");
    std::thread::sleep(Duration::from_millis(200));
    assert!(!r.used("render"));
    assert_eq!(r.lifecycle(&inc), Lifecycle::Prepared);

    // The verified receipt releases the one prepared process, once.
    let receipt = r.signer.sign(body_for(&rec));
    r.server.present_receipt(&inc, receipt).unwrap();
    let a = r.activate("render", 21, inc.as_str());
    assert_eq!(a["ok"], json!(true), "{a}");
    assert!(
        r.wait_used("render"),
        "the verified receipt must release the job"
    );
    assert_eq!(r.lifecycle(&inc), Lifecycle::Running);
    // Consumption is durable and names the incarnation.
    let log = std::fs::read_to_string(r.root.path().join("state/activation/consumed")).unwrap();
    assert!(
        log.contains(&hex::encode(rec.nonce)) && log.contains(inc.as_str()),
        "{log}"
    );
    // One incarnation of the service is live.
    assert_eq!(r.server.journal().live_incarnations().len(), 1);
}

#[test]
fn forged_and_mismatched_evidence_is_refused_by_name_and_the_job_stays_held() {
    let r = rig("forged", |_| {});
    let (inc, rec) = r.prepared("render", 10);
    let other = FixtureSigner::generate();
    let now = now_secs();
    type Mut = Box<dyn Fn(&mut ReceiptBody)>;
    let cases: Vec<(&str, Option<&FixtureSigner>, Mut)> = vec![
        ("bad-signature", Some(&other), Box::new(|_| {})),
        ("unknown-issuer", None, Box::new(|b| b.issuer_id = [8; 16])),
        ("unknown-issuer", None, Box::new(|b| b.key_epoch = 2)),
        (
            "wrong-audience",
            None,
            Box::new(|b| b.audience = "elsewhere".into()),
        ),
        (
            "wrong-domain",
            None,
            Box::new(|b| b.domain = "domain-b".into()),
        ),
        (
            "wrong-incarnation",
            None,
            Box::new(|b| b.incarnation_id = [1; 16]),
        ),
        ("wrong-incarnation", None, Box::new(|b| b.nonce = [2; 16])),
        ("wrong-incarnation", None, Box::new(|b| b.digest = [3; 32])),
        (
            "wrong-incarnation",
            None,
            Box::new(|b| b.service_id = [4; 16]),
        ),
        (
            "wrong-incarnation",
            None,
            Box::new(|b| b.deployment = "other".into()),
        ),
        ("wrong-incarnation", None, Box::new(|b| b.generation = 2)),
        ("stale-policy-epoch", None, Box::new(|b| b.policy_epoch = 8)),
        (
            "expired",
            None,
            Box::new(move |b| {
                b.issued_at = now - 25;
                b.expires_at = now - 1;
            }),
        ),
        (
            "bad-lifetime",
            None,
            Box::new(|b| b.expires_at = b.issued_at + 31),
        ),
        (
            "bad-lifetime",
            None,
            Box::new(move |b| {
                b.issued_at = now + 60;
                b.expires_at = now + 80;
            }),
        ),
    ];
    for (i, (want, signer, edit)) in cases.iter().enumerate() {
        let mut body = body_for(&rec);
        edit(&mut body);
        let receipt = signer.unwrap_or(&r.signer).sign(body);
        r.server.present_receipt(&inc, receipt).unwrap();
        let a = r.activate("render", 100 + i as u64, inc.as_str());
        assert_eq!(a["ok"], json!(false), "{want}: {a}");
        assert_eq!(reason(&a), *want, "{a}");
    }
    // A signature over a changed body: tamper after signing.
    let mut tampered = r.signer.sign(body_for(&rec));
    tampered.body.session_id = [6; 16];
    r.server.present_receipt(&inc, tampered).unwrap();
    assert_eq!(
        reason(&r.activate("render", 200, inc.as_str())),
        "bad-signature"
    );

    std::thread::sleep(Duration::from_millis(300));
    assert!(!r.used("render"), "forged evidence released the job");
    assert_eq!(r.lifecycle(&inc), Lifecycle::Prepared);
    assert!(
        r.server.activation().unwrap().consumed_all().is_empty(),
        "a refusal consumed a nonce"
    );

    // Refusals do not burn the nonce: the genuine receipt still activates the same incarnation.
    r.server
        .present_receipt(&inc, r.signer.sign(body_for(&rec)))
        .unwrap();
    assert_eq!(r.activate("render", 201, inc.as_str())["ok"], json!(true));
    assert!(r.wait_used("render"));
}

#[test]
fn a_replayed_receipt_cannot_start_a_second_incarnation() {
    let r = rig("replay", |_| {});
    let (inc, rec) = r.prepared("render", 10);
    let receipt = r.signer.sign(body_for(&rec));
    r.server.present_receipt(&inc, receipt.clone()).unwrap();
    assert_eq!(r.activate("render", 20, inc.as_str())["ok"], json!(true));
    assert!(r.wait_used("render"));

    // The library refuses the consumed nonce, whoever asks.
    let a = r.server.activation().unwrap();
    let want = activation::Expected {
        incarnation_id: rec.incarnation_id,
        nonce: rec.nonce,
        digest: rec.digest,
        service_id: rec.service_id,
        deployment: rec.deployment.clone(),
        generation: rec.generation,
        policy_epoch: rec.policy_epoch,
    };
    assert_eq!(
        a.verify(&receipt, &want, now_secs()),
        Err(ReceiptFault::Replay)
    );

    // Stop, and prepare the next incarnation of the service: it holds a fresh nonce, so the first
    // incarnation's receipt names the wrong one and the replacement runs no code.
    let s = r.call(
        "render",
        21,
        Some(1),
        Some(inc.as_str()),
        json!({"op": "stop", "grace_secs": 1}),
    );
    assert_eq!(s["ok"], json!(true), "{s}");
    let end = Instant::now() + Duration::from_secs(5);
    while !matches!(r.lifecycle(&inc), Lifecycle::Exited | Lifecycle::Failed) {
        assert!(
            Instant::now() < end,
            "stop did not finish: {:?}",
            r.lifecycle(&inc)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = std::fs::remove_file(r.job.join("used-render"));
    let p2 = r.prepare("render", 22);
    assert_eq!(p2["ok"], json!(true), "{p2}");
    let inc2 = IncarnationId::parse(&inc_of(&p2)).unwrap();
    let rec2 = r.server.prepared_activation(&inc2).unwrap();
    assert_ne!(rec2.nonce, rec.nonce);
    r.server.present_receipt(&inc2, receipt).unwrap();
    let a2 = r.activate("render", 23, inc2.as_str());
    assert_eq!(reason(&a2), "wrong-incarnation", "{a2}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !r.used("render"),
        "the replayed receipt started a second process"
    );
}

#[test]
fn bind_resource_slots_are_declared_registered_frozen_and_required_before_prepare() {
    let r = rig("slots", |_| {});
    assert_eq!(r.create("render", 10, "ccsd-proxy")["ok"], json!(true));
    assert_eq!(
        r.bind("render", "nope", RESOURCE).unwrap_err(),
        "unknown-slot"
    );
    assert_eq!(
        r.bind("render", SLOT, "an-arbitrary-path").unwrap_err(),
        "unknown-resource"
    );
    // Prepare with the declared slot unbound is refused and runs no code.
    let p = r.prepare("render", 11);
    assert_eq!(p["ok"], json!(false), "{p}");
    assert!(reason(&p).contains("slot-unbound"), "{p}");
    assert!(r.server.journal().live_incarnations().is_empty());
    // A generation that is not created has no slot to bind.
    let nope = r
        .server
        .bind_resource(
            PRINCIPAL,
            &r.scope("ghost"),
            Generation::new(1).unwrap(),
            SLOT,
            RESOURCE,
        )
        .unwrap_err();
    assert_eq!(nope.reason, "unknown-generation");

    // A refused prepare froze nothing: the slot can still be bound, and the prepare then succeeds.
    r.bind("render", SLOT, RESOURCE).unwrap();
    assert_eq!(r.prepare("render", 12)["ok"], json!(true));
    assert_eq!(
        r.bind("render", SLOT, "other-mount").unwrap_err(),
        "frozen-before-prepare"
    );

    // A service that binds first, prepares, and then cannot rebind or add.
    assert_eq!(r.create("api", 20, "ccsd-proxy")["ok"], json!(true));
    r.bind("api", SLOT, RESOURCE).unwrap();
    assert_eq!(
        r.bind("api", SLOT, "other-mount").unwrap_err(),
        "slot-already-bound"
    );
    assert_eq!(r.prepare("api", 21)["ok"], json!(true));
    assert_eq!(
        r.bind("api", SLOT, "other-mount").unwrap_err(),
        "frozen-before-prepare"
    );
    let key = format!("{PRINCIPAL}/shop/api/1");
    assert_eq!(
        r.server.activation().unwrap().bindings(&key),
        BTreeMap::from([(SLOT.to_owned(), RESOURCE.to_owned())])
    );
}

#[test]
fn credential_free_and_file_modes_stay_distinct_and_never_wait_on_ccsd() {
    assert!(!activation::requires_receipt("none"));
    assert!(!activation::requires_receipt("file"));
    assert!(activation::requires_receipt("ccsd-proxy"));
    assert!(activation::requires_receipt("anything-unknown"));

    // With CCSD enrolled, a credential-free job activates with no receipt and no nonce.
    let r = rig("none", |_| {});
    assert_eq!(r.create("plain", 10, "none")["ok"], json!(true));
    let p = r.prepare("plain", 11);
    assert_eq!(p["ok"], json!(true), "{p}");
    let inc = IncarnationId::parse(&inc_of(&p)).unwrap();
    assert!(
        r.server.prepared_activation(&inc).is_none(),
        "a credential-free job got a nonce"
    );
    assert!(!r.used("plain"));
    assert_eq!(r.activate("plain", 12, inc.as_str())["ok"], json!(true));
    assert!(r.wait_used("plain"));

    // `file` is not served by the native server and says so by name; CCSD changes nothing about it.
    let f = r.create("filey", 20, "file");
    assert_eq!(f["ok"], json!(false), "{f}");
    assert!(f.to_string().contains("credentials:file"), "{f}");

    // A daemon with no enrolled issuer does not serve ccsd-proxy at all.
    let base = PathBuf::from(std::env::var_os("HOME").unwrap()).join("tmp");
    let root = tempfile::Builder::new()
        .prefix("fe-cred-noiss-")
        .tempdir_in(&base)
        .unwrap();
    let signer = Arc::new(FixtureSigner::generate());
    let server = open_at(root.path(), &signer, false, |_| {});
    assert_eq!(
        server.capabilities().credential_modes,
        vec!["none".to_owned()]
    );
    assert!(server
        .bind_resource(
            PRINCIPAL,
            &r.scope("x"),
            Generation::new(1).unwrap(),
            SLOT,
            RESOURCE
        )
        .is_err());
    let with = r.server.capabilities().credential_modes.clone();
    assert_eq!(with, vec!["none".to_owned(), "ccsd-proxy".to_owned()]);
}

#[test]
fn consumption_survives_a_restart_and_a_corrupt_log_refuses_to_open() {
    let r = rig("durable", |_| {});
    let (inc, rec) = r.prepared("render", 10);
    let want = activation::Expected {
        incarnation_id: rec.incarnation_id,
        nonce: rec.nonce,
        digest: rec.digest,
        service_id: rec.service_id,
        deployment: rec.deployment.clone(),
        generation: rec.generation,
        policy_epoch: rec.policy_epoch,
    };
    let receipt = r.signer.sign(body_for(&rec));
    let dir = r.root.path().join("state/activation");
    // Boundary: the receipt is consumed, and the daemon dies before the release.
    let a = r.server.activation().unwrap();
    a.verify_and_consume(&receipt, &want, now_secs(), inc.as_str())
        .unwrap();
    let root = r.root.path().to_path_buf();
    let signer = Arc::clone(&r.signer);
    let job = r.job.clone();
    drop(r.server);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !job.join("used-render").exists(),
        "the barrier closing ran code"
    );

    // The next daemon reads the log: the nonce is spent and no second incarnation can use it.
    let server2 = open_at(&root, &signer, true, |_| {});
    let a2 = server2.activation().unwrap();
    assert_eq!(a2.consumed_by(&rec.nonce).as_deref(), Some(inc.as_str()));
    assert_eq!(
        a2.verify(&receipt, &want, now_secs()),
        Err(ReceiptFault::Replay)
    );
    assert!(!job.join("used-render").exists());
    assert!(
        server2.journal().live_incarnations().is_empty(),
        "restart must leave no live prepared process: {:?}",
        server2.journal().live_incarnations()
    );
    drop(server2);

    // An unreadable log is never read as an empty one.
    std::fs::write(dir.join("consumed"), b"not-a-nonce\n").unwrap();
    assert!(Activation::open(&dir, act_cfg(&signer)).is_err());
}

#[test]
fn a_consumed_receipt_whose_activation_outcome_is_unknown_is_retained_for_reconciliation() {
    let r = rig("unknown", |_| {});
    let (inc, rec) = r.prepared("render", 10);
    let want = activation::Expected {
        incarnation_id: rec.incarnation_id,
        nonce: rec.nonce,
        digest: rec.digest,
        service_id: rec.service_id,
        deployment: rec.deployment.clone(),
        generation: rec.generation,
        policy_epoch: rec.policy_epoch,
    };
    assert!(r.server.unresolved_activations().is_empty());
    // The receipt is consumed and the incarnation is in flight: the outcome is not known.
    r.server
        .activation()
        .unwrap()
        .verify_and_consume(
            &r.signer.sign(body_for(&rec)),
            &want,
            now_secs(),
            inc.as_str(),
        )
        .unwrap();
    r.server
        .journal()
        .transition(&inc, Lifecycle::Activating, None, None)
        .unwrap();
    assert_eq!(
        r.server.unresolved_activations(),
        vec![(inc.clone(), Lifecycle::Activating)]
    );
    // Nothing in this daemon retries it: the nonce stays spent.
    assert_eq!(
        r.server
            .activation()
            .unwrap()
            .consume(&rec.nonce, inc.as_str())
            .unwrap(),
        Err(ReceiptFault::Replay)
    );
}

#[test]
fn an_abandoned_prepared_job_is_killed_and_its_charges_returned() {
    let r = rig("abandon", |_| {});
    let (inc, rec) = r.prepared("render", 10);
    let pid = r
        .server
        .journal()
        .incarnation(&inc)
        .unwrap()
        .identity
        .unwrap()
        .pid;
    assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
    // Within the bound nothing is reaped.
    assert!(r.server.reap_abandoned(rec.prepared_at_ms + 1).is_empty());
    assert_eq!(r.lifecycle(&inc), Lifecycle::Prepared);
    // Past it, the job is killed and the incarnation fails. It ran no code.
    let gone = r.server.reap_abandoned(rec.prepared_at_ms + 60_001);
    assert_eq!(gone, vec![inc.clone()]);
    assert_eq!(r.lifecycle(&inc), Lifecycle::Failed);
    assert!(r.server.prepared_activation(&inc).is_none());
    let end = Instant::now() + Duration::from_secs(5);
    while std::path::Path::new(&format!("/proc/{pid}")).exists()
        && !std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| s.contains(") Z "))
    {
        assert!(Instant::now() < end, "the abandoned process is still alive");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!r.used("render"));
    assert!(r.server.journal().live_incarnations().is_empty());
    // A receipt for it now refuses: there is no prepared record.
    assert!(r
        .server
        .present_receipt(&inc, r.signer.sign(body_for(&rec)))
        .is_err());
}

#[test]
fn a_daemon_that_dies_while_the_job_is_prepared_leaves_no_early_use_and_no_second_incarnation() {
    let r = rig("restart", |_| {});
    let (inc, rec) = r.prepared("render", 10);
    let root = r.root.path().to_path_buf();
    let signer = Arc::clone(&r.signer);
    let job = r.job.clone();
    drop(r.server);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!job.join("used-render").exists());
    let server2 = open_at(&root, &signer, true, |_| {});
    assert!(server2.journal().live_incarnations().is_empty());
    // The new daemon holds no nonce for the dead incarnation, so a receipt for it is refused.
    assert!(server2.prepared_activation(&inc).is_none());
    assert!(server2
        .present_receipt(&inc, signer.sign(body_for(&rec)))
        .is_err());
    assert!(!job.join("used-render").exists());
}

// ---- defeat runs ------------------------------------------------------------

/// Run the immediate-use fixture with a forged receipt and report whether the entrypoint ran.
fn forged_receipt_runs_code(
    tag: &str,
    tweak: impl FnOnce(&mut wire_server::Config),
) -> (bool, Value) {
    let r = rig(tag, tweak);
    let (inc, rec) = r.prepared("render", 10);
    let forger = FixtureSigner::generate();
    r.server
        .present_receipt(&inc, forger.sign(body_for(&rec)))
        .unwrap();
    let a = r.activate("render", 20, inc.as_str());
    std::thread::sleep(Duration::from_millis(500));
    (r.used("render"), a)
}

#[test]
fn the_undefeated_server_never_runs_the_entrypoint_for_a_forged_receipt() {
    let (ran, a) = forged_receipt_runs_code("undefeated", |_| {});
    assert_eq!(a["ok"], json!(false), "{a}");
    assert_eq!(reason(&a), "bad-signature");
    assert!(!ran, "the barrier was released for a forged receipt");
}

#[test]
#[cfg(debug_assertions)]
fn defeat_run_release_before_receipt_verification_lets_the_immediate_use_fixture_read_the_credential(
) {
    // The barrier is released first and the receipt is checked after: the fixture detects the
    // unauthorized credential access even though the activation is then refused.
    let (ran, a) = forged_receipt_runs_code("defeated", |c| {
        c.defeat = wire_server::Defeat::ReleaseBeforeReceipt;
    });
    assert_eq!(
        a["ok"],
        json!(false),
        "the defeated server still refuses the forged receipt: {a}"
    );
    assert!(
        ran,
        "the defeated server must let the entrypoint run: the fixture sees no access"
    );
}

#[test]
#[cfg(debug_assertions)]
fn defeat_run_memory_only_consumption_accepts_a_replay_after_a_restart() {
    let r = rig("memonly", |_| {});
    let (inc, rec) = r.prepared("render", 10);
    let want = activation::Expected {
        incarnation_id: rec.incarnation_id,
        nonce: rec.nonce,
        digest: rec.digest,
        service_id: rec.service_id,
        deployment: rec.deployment.clone(),
        generation: rec.generation,
        policy_epoch: rec.policy_epoch,
    };
    let receipt = r.signer.sign(body_for(&rec));
    let a = r.server.activation().unwrap();
    a.set_defeat(activation::Defeat::MemoryOnlyConsumption);
    a.verify_and_consume(&receipt, &want, now_secs(), inc.as_str())
        .unwrap();
    let root = r.root.path().to_path_buf();
    let signer = Arc::clone(&r.signer);
    drop(r.server);
    let server2 = open_at(&root, &signer, true, |_| {});
    // The consumption was only in memory, so the restarted daemon accepts the same receipt again.
    assert_eq!(
        server2
            .activation()
            .unwrap()
            .verify(&receipt, &want, now_secs()),
        Ok(())
    );
}

// ---- the lower-security environment opt-in (`ccsd-env-delivery-opt-in`) ------------------------
//
// Owner decision, 6 November 2026: "ideally we always use brokers. CCSD users have the option of having an
// environment variable be set up in the container, but that is a lower security option." CCSD decides the
// variable under a policy rule that names the opt-in (proven in `ccsd/crates/core/src/env_release_tests.rs`,
// with its defeat run). This half proves that the runtime sets it only in the one incarnation it is bound
// to, only at the barrier release after the receipt is consumed, and never records its value.

const VAR: &str = "DATABASE_PASSWORD";
const SECRET: &[u8] = b"SYNTHETIC-DB-PASSWORD-env-9a3f10-do-not-leak";

impl Rig {
    /// A credentialed service whose entrypoint records what it sees in `$DATABASE_PASSWORD` the moment
    /// it runs, prepared and held at its barrier.
    fn prepared_probe(&self, service: &str, n: u64) -> (IncarnationId, PreparedRecord) {
        self.prepared_probe_launched_with(service, n, BTreeMap::new())
    }

    /// `prepared_probe`, with `launch_env` in the spec's launch environment. Only the defeat run sets
    /// one: it hands the variable over at launch, before the barrier, instead of at the release.
    fn prepared_probe_launched_with(
        &self,
        service: &str,
        n: u64,
        launch_env: BTreeMap<String, String>,
    ) -> (IncarnationId, PreparedRecord) {
        let mut spec = self.spec(service, "ccsd-proxy");
        spec.env = launch_env;
        spec.command = vec![
            "/bin/sh".into(),
            "-c".into(),
            format!(
                "printf '%s' \"${{{VAR}-<none>}}\" > {dir}/env-{service}.tmp; \
                 mv {dir}/env-{service}.tmp {dir}/env-{service}; exec sleep 300",
                dir = self.inside.display()
            ),
        ];
        let c = self.call(
            service,
            n,
            None,
            None,
            json!({"op": "create", "spec": spec}),
        );
        assert_eq!(c["ok"], json!(true), "{c}");
        self.bind(service, SLOT, RESOURCE).unwrap();
        let r = self.prepare(service, n + 1);
        assert_eq!(r["ok"], json!(true), "{r}");
        let inc = IncarnationId::parse(inc_of(&r).as_str()).unwrap();
        let rec = self.server.prepared_activation(&inc).unwrap();
        (inc, rec)
    }

    /// What the probe saw, once it ran.
    fn seen(&self, service: &str) -> Option<Vec<u8>> {
        let p = self.job.join(format!("env-{service}"));
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if let Ok(b) = std::fs::read(&p) {
                return Some(b);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// The held process's own environment, read from the host.
    fn held_environ(&self, inc: &IncarnationId) -> Vec<u8> {
        let pid = self
            .server
            .journal()
            .incarnation(inc)
            .unwrap()
            .identity
            .unwrap()
            .pid;
        std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default()
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn files_under(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(files_under(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

fn env_for(rec: &PreparedRecord) -> activation::ReleaseEnv {
    let mut e = activation::ReleaseEnv::new(rec.incarnation_id, rec.nonce);
    e.push(VAR, SECRET).unwrap();
    e
}

#[test]
fn an_opted_in_workload_sees_its_ccsd_variable_only_after_activation() {
    let r = rig("env-in", |_| {});
    let (inc, rec) = r.prepared_probe("db-app", 10);
    // Held, and handed the variable: nothing has it yet, not even the held process.
    r.server
        .present_receipt_with_env(&inc, r.signer.sign(body_for(&rec)), env_for(&rec))
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(r.seen_now("db-app").is_none(), "code ran before activation");
    assert!(
        !contains(&r.held_environ(&inc), SECRET),
        "the held process had the value before its release"
    );
    let a = r.activate("db-app", 20, inc.as_str());
    assert_eq!(a["ok"], json!(true), "{a}");
    assert_eq!(r.seen("db-app").as_deref(), Some(SECRET));
    // The activate result records the names and the lower-security exposure, never the value.
    let rec_env = &a["result"]["result"]["release_env"];
    assert_eq!(rec_env["names"], json!([VAR]), "{a}");
    assert_eq!(rec_env["security"], json!("lower"), "{a}");
    assert!(rec_env["exposure"]
        .as_str()
        .is_some_and(|x| x.contains("lower security")));
    assert!(!contains(a.to_string().as_bytes(), SECRET));
    // No file the daemon wrote holds the value.
    for f in files_under(&r.root.path().join("state")) {
        assert!(
            !contains(&std::fs::read(&f).unwrap_or_default(), SECRET),
            "{} holds the value",
            f.display()
        );
    }
}

#[test]
fn a_workload_without_the_opt_in_sees_no_variable() {
    let r = rig("env-out", |_| {});
    let (inc, rec) = r.prepared_probe("db-app", 10);
    // CCSD issued a receipt and no environment: the policy did not name the opt-in.
    r.server
        .present_receipt(&inc, r.signer.sign(body_for(&rec)))
        .unwrap();
    let a = r.activate("db-app", 20, inc.as_str());
    assert_eq!(a["ok"], json!(true), "{a}");
    assert_eq!(r.seen("db-app").as_deref(), Some(&b"<none>"[..]));
    assert!(a["result"]["result"].get("release_env").is_none(), "{a}");
}

#[test]
fn only_the_bound_incarnation_receives_the_variable() {
    let r = rig("env-only", |_| {});
    let (inc_a, rec_a) = r.prepared_probe("db-a", 10);
    let (inc_b, rec_b) = r.prepared_probe("db-b", 30);
    // A's environment presented for B is refused by name, with B's own receipt or A's.
    let e = r
        .server
        .present_receipt_with_env(&inc_b, r.signer.sign(body_for(&rec_b)), env_for(&rec_a))
        .unwrap_err();
    assert!(e.reason.contains("release-env-wrong-incarnation"), "{e:?}");
    let e = r
        .server
        .present_receipt_with_env(&inc_b, r.signer.sign(body_for(&rec_a)), env_for(&rec_b))
        .unwrap_err();
    assert!(e.reason.contains("release-env-wrong-incarnation"), "{e:?}");
    // A gets it. B, activated with its own receipt and no environment, does not.
    r.server
        .present_receipt_with_env(&inc_a, r.signer.sign(body_for(&rec_a)), env_for(&rec_a))
        .unwrap();
    r.server
        .present_receipt(&inc_b, r.signer.sign(body_for(&rec_b)))
        .unwrap();
    assert_eq!(r.activate("db-a", 50, inc_a.as_str())["ok"], json!(true));
    assert_eq!(r.activate("db-b", 51, inc_b.as_str())["ok"], json!(true));
    assert_eq!(r.seen("db-a").as_deref(), Some(SECRET));
    assert_eq!(r.seen("db-b").as_deref(), Some(&b"<none>"[..]));
}

#[test]
fn a_launcher_that_cannot_set_the_variable_at_release_is_refused_before_activation() {
    let r = rig_with("env-nolaunch", |_| {}, false);
    let (inc, rec) = r.prepared_probe("db-app", 10);
    let e = r
        .server
        .present_receipt_with_env(&inc, r.signer.sign(body_for(&rec)), env_for(&rec))
        .unwrap_err();
    assert!(e.reason.contains("release-env-unsupported"), "{e:?}");
    // Nothing was held for it, so nothing activates with a variable silently dropped.
    let a = r.activate("db-app", 20, inc.as_str());
    assert!(reason(&a).contains("activation-receipt-required"), "{a}");
    assert!(r.seen_now("db-app").is_none());
}

#[test]
fn a_release_environment_refuses_names_the_loader_owns_and_never_prints_a_value() {
    let mut e = activation::ReleaseEnv::new([1; 16], [2; 16]);
    for bad in ["LD_PRELOAD", "PATH", "HOME", "lower", "1X", "", "A=B"] {
        assert_eq!(
            e.push(bad, b"x"),
            Err(activation::EnvFault::BadName),
            "{bad}"
        );
    }
    assert_eq!(e.push(VAR, b"a\0b"), Err(activation::EnvFault::ValueHasNul));
    e.push(VAR, SECRET).unwrap();
    assert_eq!(
        e.push(VAR, b"again"),
        Err(activation::EnvFault::DuplicateName)
    );
    let big = vec![b'x'; fastenv::ns::RELEASE_ENV_MAX];
    assert_eq!(e.push("BIG", &big), Err(activation::EnvFault::TooLarge));
    assert_eq!(e.names(), &[VAR.to_owned()]);
    assert!(!format!("{e:?}").contains("SYNTHETIC"));
    assert!(fastenv::ns::release_env_well_formed(b"A=1\0B_2=\0"));
    for bad in [&b""[..], b"A=1", b"=1\0", b"A\0", b"A-B=1\0"] {
        assert!(!fastenv::ns::release_env_well_formed(bad), "{bad:?}");
    }
}

// ---- the environment opt-in at grant tier (`fastenv-grant-runs-after-reinstall`) ---------------------
//
// The tests above hold the job in `PlainHold`, a forked child running the barrier code fastenv-ns runs.
// These hold it in the installed fastenv-ns itself (`NsHold`, the production launcher): the job is in its
// full sandbox, and the release environment crosses the real barrier descriptor into
// `ns::hold_at_barrier_env`. The launcher is `FASTENV_THROWAWAY_NS`, else the grant path. Where its probe
// does not say `ok`, or it does not print `release-env`, each test prints `not run:` with the reason.
//
// What the host can see. Under fastenv-ns the held job and its fastenv-ns parents expose no
// `/proc/<pid>/environ` to the daemon's user (each reads empty), so the PlainHold check of the held
// process's environment cannot be made here. The before-activation half is therefore what code can
// observe: the entrypoint has not run, and no readable environment in the held chain holds the value.
// Where the value came from is held by the job itself: a job whose release carried no environment, or
// whose activation was refused, must never see it.
//
// Defeat runs: the value handed over at launch, before the barrier (a job whose release carried none
// then sees it), and `Defeat::ReleaseBeforeReceipt` (a job whose forged receipt is refused sees it).
//
// Evidence tier: grant evidence from an unprotected developer host, advisory. Never protected-runner proof.

fn ns_launcher() -> PathBuf {
    std::env::var_os("FASTENV_THROWAWAY_NS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(fastenv::grant::GRANT_PATH))
}

/// A rig whose jobs fastenv-ns holds, or `None` with the reason printed.
fn ns_rig(tag: &str, tweak: impl FnOnce(&mut wire_server::Config)) -> Option<Rig> {
    use fastenv::launcher::barrier::HoldLauncher;
    let path = ns_launcher();
    let probe = std::process::Command::new(&path)
        .arg("probe")
        .env_clear()
        .output();
    let said = probe
        .as_ref()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_else(|e| e.to_string());
    if said != "ok" {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "release-env at grant tier: {} probe said {said:?}",
                path.display()
            ),
        );
        return None;
    }
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let root = tempfile::Builder::new()
        .prefix(&format!("fe-ns-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    let job = root.path().join("job");
    let scratch = root.path().join("scratch");
    std::fs::create_dir_all(&job).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    let mut ns = fastenv::launcher::ns_hold::NsHold::observe(&path, job.clone(), scratch);
    if !ns.delivers_release_env() {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "release-env at grant tier: {} does not list release-env ({:?})",
                path.display(),
                ns.features()
            ),
        );
        return None;
    }
    ns.host_binds = ["/usr", "/bin", "/lib", "/lib64"]
        .iter()
        .filter(|p| std::path::Path::new(p).exists())
        .map(|p| fastenv::ns::Bind {
            source: PathBuf::from(p),
            target: PathBuf::from(p),
            read_only: true,
        })
        .collect();
    let signer = Arc::new(FixtureSigner::generate());
    let server = open_with_launcher(root.path(), &signer, Arc::new(ns), tweak);
    Some(Rig {
        root,
        server,
        signer,
        job,
        inside: PathBuf::from("/workspace"),
    })
}

/// The held job's pid and each of its ancestors up to, not including, this test process: the
/// fastenv-ns processes the job's environment comes from.
fn held_chain(r: &Rig, inc: &IncarnationId) -> Vec<u32> {
    let mut pid = r
        .server
        .journal()
        .incarnation(inc)
        .unwrap()
        .identity
        .unwrap()
        .pid;
    let me = std::process::id();
    let mut out = Vec::new();
    while pid > 1 && pid != me && out.len() < 16 {
        out.push(pid);
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        pid = status
            .lines()
            .find_map(|l| l.strip_prefix("PPid:"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0);
    }
    out
}

/// The check before activation: the entrypoint has not run, and no environment in the held chain that
/// the host can read holds the value.
fn nothing_has_the_value_before_activation(r: &Rig, inc: &IncarnationId) -> Result<(), String> {
    std::thread::sleep(Duration::from_millis(200));
    if r.seen_now("db-app").is_some() {
        return Err("code ran before activation".into());
    }
    let chain = held_chain(r, inc);
    if chain.is_empty() {
        return Err("no held process".into());
    }
    for pid in chain {
        let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
        if contains(&environ, SECRET) {
            return Err(format!(
                "held process {pid} had the value before its release"
            ));
        }
    }
    Ok(())
}

/// The check after a release that carried no environment: the job never sees the value.
fn a_release_without_the_value_hides_it(r: &Rig) -> Result<(), String> {
    match r.seen("db-app") {
        Some(b) if b == b"<none>" => Ok(()),
        Some(b) if b == SECRET => {
            Err("a job whose release carried no environment saw the value".into())
        }
        other => Err(format!("the probe recorded {other:?}")),
    }
}

#[test]
fn grant_tier_an_opted_in_job_under_fastenv_ns_sees_its_variable_only_after_activation() {
    let Some(r) = ns_rig("env-in", |_| {}) else {
        return;
    };
    let (inc, rec) = r.prepared_probe("db-app", 10);
    r.server
        .present_receipt_with_env(&inc, r.signer.sign(body_for(&rec)), env_for(&rec))
        .unwrap();
    nothing_has_the_value_before_activation(&r, &inc).unwrap();
    let a = r.activate("db-app", 20, inc.as_str());
    assert_eq!(a["ok"], json!(true), "{a}");
    assert_eq!(r.seen("db-app").as_deref(), Some(SECRET));
    assert_eq!(
        a["result"]["result"]["release_env"]["names"],
        json!([VAR]),
        "{a}"
    );
    assert!(!contains(a.to_string().as_bytes(), SECRET));
    for f in files_under(&r.root.path().join("state")) {
        assert!(
            !contains(&std::fs::read(&f).unwrap_or_default(), SECRET),
            "{} holds the value",
            f.display()
        );
    }
    println!(
        "ran: release-env at grant tier under {}",
        ns_launcher().display()
    );
}

#[test]
fn grant_tier_a_job_under_fastenv_ns_without_the_opt_in_sees_no_variable() {
    let Some(r) = ns_rig("env-out", |_| {}) else {
        return;
    };
    let (inc, rec) = r.prepared_probe("db-app", 10);
    r.server
        .present_receipt(&inc, r.signer.sign(body_for(&rec)))
        .unwrap();
    nothing_has_the_value_before_activation(&r, &inc).unwrap();
    let a = r.activate("db-app", 20, inc.as_str());
    assert_eq!(a["ok"], json!(true), "{a}");
    a_release_without_the_value_hides_it(&r).unwrap();
}

#[test]
fn defeat_grant_tier_a_variable_handed_over_before_the_barrier_is_caught() {
    // The value goes into the launch environment, so fastenv-ns starts the held job with it before the
    // barrier is released. The release then carries none, and the job must still not see it.
    let Some(r) = ns_rig("env-early", |_| {}) else {
        return;
    };
    let early = BTreeMap::from([(VAR.to_owned(), String::from_utf8(SECRET.to_vec()).unwrap())]);
    let (inc, rec) = r.prepared_probe_launched_with("db-app", 10, early);
    r.server
        .present_receipt(&inc, r.signer.sign(body_for(&rec)))
        .unwrap();
    let a = r.activate("db-app", 20, inc.as_str());
    assert_eq!(a["ok"], json!(true), "{a}");
    assert_eq!(
        a_release_without_the_value_hides_it(&r),
        Err("a job whose release carried no environment saw the value".to_owned()),
        "the defeat must be caught"
    );
}

/// A job handed the value with a forged receipt: the activation is refused. Returns what it saw.
fn forged_with_env_sees(
    tag: &str,
    tweak: impl FnOnce(&mut wire_server::Config),
) -> Option<Option<Vec<u8>>> {
    let r = ns_rig(tag, tweak)?;
    let (inc, rec) = r.prepared_probe("db-app", 10);
    let forger = FixtureSigner::generate();
    r.server
        .present_receipt_with_env(&inc, forger.sign(body_for(&rec)), env_for(&rec))
        .unwrap();
    let a = r.activate("db-app", 20, inc.as_str());
    assert_eq!(a["ok"], json!(false), "{a}");
    assert_eq!(reason(&a), "bad-signature");
    std::thread::sleep(Duration::from_millis(500));
    Some(r.seen_now("db-app"))
}

#[test]
fn grant_tier_a_refused_activation_under_fastenv_ns_never_releases_the_variable() {
    if let Some(seen) = forged_with_env_sees("env-forged", |_| {}) {
        assert_eq!(seen, None, "the job ran with a forged receipt");
    }
}

#[test]
#[cfg(debug_assertions)]
fn defeat_grant_tier_release_before_receipt_hands_the_variable_to_a_refused_job() {
    let seen = forged_with_env_sees("env-forged-defeat", |c| {
        c.defeat = wire_server::Defeat::ReleaseBeforeReceipt;
    });
    if let Some(seen) = seen {
        assert_eq!(
            seen.as_deref(),
            Some(SECRET),
            "the defeated server must release the job with the value before the receipt is checked"
        );
    }
}
