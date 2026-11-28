//! The integrated native foundation (`fastenv::native_foundation`). Plan: fastenv-seam-services.
//!
//! REAL: a `wire_server::Server` is opened in process on a real journal, ledger and recovery pass, with
//! the cgroup fixture host. `observe` reads that server. It is advisory wiring evidence: no process is
//! launched, no grant host is used, and nothing here is grant-tier proof.
//! SYNTHETIC: the all-wired observation and the hand-built run are positive controls for `accept` and
//! the base of the defeat runs. They are not evidence of anything.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anomaly::exporter::{Delivery, Sink};
use anomaly::model::Row;
use fastenv::backend::*;
use fastenv::layer_cache::{ExpansionLimits, LayerCache};
use fastenv::quota::admission::DiskGuarantee;
use fastenv::quota::volume::{
    Access, JournalLiveness, NewVolume, Retain, VolumeDefeat, VolumeError, Volumes,
};
use fastenv::registry_source::{
    DescriptorTransport, LiveRegistrySource, RegistryAuthority, RegistryEnrollment, WireRequest,
    WireResponse,
};
use fastenv::runtime_telemetry::CollectorPolicy;
use fastenv::socket_grant::AdmittedAuthority;
use serde_json::{json, Value};
use sha2::Digest as _;

use fastenv::conformance::foundation::*;
use fastenv::conformance::*;
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::host_boot_id;
use fastenv::launcher::barrier::JobMounts;
use fastenv::native_foundation::*;
use fastenv::wire_server::{self, fixture};

fn open(
    tag: &str,
    tweak: impl FnOnce(&mut wire_server::Config),
) -> (tempfile::TempDir, Arc<wire_server::Server>) {
    let base = std::path::PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let tmp = tempfile::Builder::new()
        .prefix(&format!("fe-seam-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    let host = fixture::Host::new(&tmp.path().join("host")).unwrap();
    let job = tmp.path().join("job");
    std::fs::create_dir_all(&job).unwrap();
    let mut cfg = wire_server::Config::new(
        tmp.path().join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    tweak(&mut cfg);
    let launcher = Arc::new(PlainHold {
        dir: job,
        defeat: None,
    });
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe())).unwrap();
    (tmp, server)
}

fn wiring(o: &Observation, i: Integration) -> &Wiring {
    &o.integrations.iter().find(|(x, _)| *x == i).unwrap().1
}

fn all_wired() -> Observation {
    Observation {
        integrations: Integration::ALL
            .iter()
            .map(|&i| {
                (
                    i,
                    Wiring::Wired {
                        evidence: "advisory",
                    },
                )
            })
            .collect(),
        advertised_profiles: vec![],
    }
}

fn synthetic_run() -> FoundationRun {
    let results = NATIVE_FOUNDATION
        .requirements
        .iter()
        .map(|r| {
            let kind = CATALOG.iter().find(|c| c.id == r.case_id).unwrap().kind;
            CaseResult {
                id: r.case_id.into(),
                area: "synthetic".into(),
                kind,
                outcome: match kind {
                    CaseKind::Positive => Outcome::Asserted { assertions: 3 },
                    CaseKind::Refusal => Outcome::RefusalVerified { assertions: 3 },
                },
            }
        })
        .collect();
    FoundationRun {
        head: "1".repeat(40),
        base: "2".repeat(40),
        profile: MATRIX_PROFILE.into(),
        subject: Subject {
            provider: "synthetic-native".into(),
            kind: ProviderKind::Native,
            tier_label: "grant".into(),
            evidence: EvidenceTier::Grant,
            backend_version: 1,
            protected: true,
            host: HostInfo {
                kernel: "6.8.0-synthetic".into(),
                arch: "x86_64".into(),
                hostname: "synthetic".into(),
                uid: 1000,
                host_grant: true,
            },
        },
        results,
        claimed_profiles: vec![],
    }
}

#[test]
fn a_real_server_is_observed_and_only_what_it_serves_is_published() {
    let (_t, s) = open("plain", |c| c.profiles = vec![]);
    let o = observe(&s);
    for i in [
        Integration::AuthenticatedClient,
        Integration::LifecycleJournal,
        Integration::Streams,
        Integration::Cleanup,
    ] {
        assert!(wiring(&o, i).is_wired(), "{i:?}");
    }
    // No ceiling, no relay: refused by name, never inferred.
    for i in [
        Integration::ControllerReservations,
        Integration::NetworkAndHealth,
        Integration::AuthorizedImages,
        Integration::FencedVolumes,
        Integration::Telemetry,
    ] {
        assert!(!wiring(&o, i).is_wired(), "{i:?}");
    }
    let p = publish(&o);
    assert!(p.supported.iter().all(|(_, e)| *e == "advisory"));
    assert_eq!(p.supported.len(), 4);
    for prof in NATIVE_FOUNDATION.never_claimed_profiles {
        assert!(p
            .refused
            .iter()
            .any(|(n, _)| n == &format!("profile:{prof}")));
        assert!(!p.supported.iter().any(|(n, _)| n.contains(prof)));
    }
}

#[test]
fn a_replica_ceiling_wires_controller_reservations() {
    let (_t, s) = open("ceil", |c| {
        c.worker_max.insert("render".into(), 2);
    });
    assert!(wiring(&observe(&s), Integration::ControllerReservations).is_wired());
}

#[test]
fn the_real_server_with_the_journal_fixture_run_is_refused() {
    let (_t, s) = open("refuse", |c| c.profiles = vec![]);
    let f = fastenv::conformance::fixture::JournalFixture::new().advertising(MATRIX_PROFILE);
    let report = run_profile(&f, MATRIX_PROFILE);
    let run = FoundationRun::from_report(&report, "unrecorded", "main");
    let r = accept(&NATIVE_FOUNDATION, &observe(&s), &run);
    for i in [
        Integration::AuthorizedImages,
        Integration::FencedVolumes,
        Integration::Telemetry,
    ] {
        assert!(
            r.iter().any(|x| matches!(x, AcceptanceRefusal::IntegrationUnwired { integration, .. } if *integration == i)),
            "{i:?}"
        );
    }
    assert!(r.iter().any(|x| matches!(
        x,
        AcceptanceRefusal::Run(FoundationRefusal::NotNativeProvider { .. })
    )));
}

#[test]
fn a_default_server_advertising_native_worker_is_forged_completeness() {
    let (_t, s) = open("forge", |_| {});
    assert!(observe(&s)
        .advertised_profiles
        .contains(&"native-worker".to_owned()));
    let r = accept(&NATIVE_FOUNDATION, &observe(&s), &synthetic_run());
    assert!(r.contains(&AcceptanceRefusal::ProfileAdvertised {
        profile: "native-worker".into()
    }));
}

#[test]
fn control_every_integration_and_a_satisfying_run_has_no_reason_to_refuse() {
    assert_eq!(
        accept(&NATIVE_FOUNDATION, &all_wired(), &synthetic_run()),
        vec![]
    );
}

#[test]
fn defeat_run_an_omitted_integration_fails_foundation_acceptance() {
    for omit in Integration::ALL {
        let mut o = all_wired();
        o.integrations.retain(|(i, _)| *i != omit);
        assert_eq!(
            accept(&NATIVE_FOUNDATION, &o, &synthetic_run()),
            vec![AcceptanceRefusal::IntegrationMissing { integration: omit }],
            "{omit:?}"
        );
    }
}

#[test]
fn defeat_run_forged_profile_completeness_fails_foundation_acceptance() {
    let mut o = all_wired();
    o.advertised_profiles = vec!["ci-isolated".into()];
    assert_eq!(
        accept(&NATIVE_FOUNDATION, &o, &synthetic_run()),
        vec![AcceptanceRefusal::ProfileAdvertised {
            profile: "ci-isolated".into()
        }]
    );
    let mut run = synthetic_run();
    run.claimed_profiles = vec!["native-worker".into()];
    assert_eq!(
        accept(&NATIVE_FOUNDATION, &all_wired(), &run),
        vec![AcceptanceRefusal::Run(
            FoundationRefusal::DownstreamProfileClaimed {
                profile: "native-worker".into()
            }
        )]
    );
}

// ---- the integrated path: images, volumes and telemetry through prepare -----------------------------
//
// REAL: a `wire_server::Server` on a real journal, ledger, cgroup fixture, a real layer cache with real
// pins and a real unpacked tree, real volumes with the journal as the liveness proof, and a real bounded
// exporter. The launched job is a real `sleep` held at the barrier.
// FIXTURE (advisory): the registry transport is an in-process stand-in that serves blobs, the verified
// authority is built by hand in the shape the gate produces, and the cgroup tree is ordinary files. None
// of it is grant-tier proof.

const PRINCIPAL: &str = "caller";

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

fn layer() -> Vec<u8> {
    use std::io::Write;
    let mut b = tar::Builder::new(Vec::new());
    for (name, ty, data) in [
        ("app/", b'5', &b""[..]),
        ("app/run.sh", b'0', &b"echo hi\n"[..]),
    ] {
        let mut h = tar::Header::new_gnu();
        h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        h.set_size(data.len() as u64);
        h.set_mode(0o755);
        h.set_entry_type(tar::EntryType::new(ty));
        h.set_cksum();
        b.append(&h, data).unwrap();
    }
    let tar = b.into_inner().unwrap();
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(&tar).unwrap();
    e.finish().unwrap()
}

/// A stand-in registry: serves a blob to a repository that may reach its digest.
#[derive(Clone, Default)]
struct Registry {
    dir: PathBuf,
    reach: Arc<Mutex<BTreeSet<(String, String)>>>,
}

impl Registry {
    fn serve(&self, repo: &str, bytes: &[u8]) -> String {
        let hex = hex::encode(sha2::Sha256::digest(bytes));
        std::fs::write(self.dir.join(&hex), bytes).unwrap();
        let d = format!("sha256:{hex}");
        self.reach.lock().unwrap().insert((repo.into(), d.clone()));
        d
    }
    fn withdraw(&self, repo: &str, d: &str) {
        self.reach.lock().unwrap().remove(&(repo.into(), d.into()));
    }
}

impl DescriptorTransport for Registry {
    fn round_trip(&self, payload: &[u8]) -> io::Result<(Vec<u8>, Option<std::fs::File>)> {
        let req: WireRequest = serde_json::from_slice(payload).unwrap();
        let ok = self
            .reach
            .lock()
            .unwrap()
            .contains(&(req.repository.clone(), req.digest.clone()));
        if !ok {
            let r = WireResponse::Refused {
                reason: "not-found".into(),
            };
            return Ok((serde_json::to_vec(&r).unwrap(), None));
        }
        let file = std::fs::File::open(self.dir.join(req.digest.trim_start_matches("sha256:")))?;
        let size = file.metadata()?.len();
        let r = WireResponse::Described {
            repository: req.repository,
            kind: "blob".into(),
            digest: req.digest,
            media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into(),
            size,
            policy_revision: req.policy_revision,
            grant_id: req.grant.id,
            warm_root: None,
        };
        Ok((serde_json::to_vec(&r).unwrap(), Some(file)))
    }
    fn endpoint(&self) -> String {
        "in-process".into()
    }
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<String>>>);

impl Sink for Capture {
    fn write(&self, rows: Vec<Row>) -> Delivery {
        let mut g = self.0.lock().unwrap();
        for r in rows {
            g.push(format!("{r:?}"));
        }
        Delivery::default()
    }
}

/// `PlainHold` that accepts a relayed launch and drops the job's relay ends. No relay agent runs.
///
/// It also accepts a mounted launch: it RECORDS the `JobMounts` the server decided and starts the job in
/// the host's own root. It unshares nothing and mounts nothing, so it observes the server's decisions
/// (which tree, which binds, which mode, and that nothing ran before them) and never the kernel mount.
/// That is advisory evidence only. `mounts` switches the `mounts_job_root_and_volumes` claim off.
struct NoAgentHold {
    inner: PlainHold,
    mounts: Arc<std::sync::atomic::AtomicBool>,
    seen: Arc<Mutex<Vec<JobMounts>>>,
}

impl fastenv::launcher::barrier::HoldLauncher for NoAgentHold {
    fn name(&self) -> String {
        "no-agent-hold".into()
    }
    fn sentinel(&self, tag: &str) -> (String, PathBuf) {
        self.inner.sentinel(tag)
    }
    fn prepare(
        &self,
        argv: &[String],
        barrier: std::os::fd::OwnedFd,
    ) -> io::Result<fastenv::launcher::barrier::Held> {
        self.inner.prepare(argv, barrier)
    }
    fn prepare_relayed(
        &self,
        argv: &[String],
        barrier: std::os::fd::OwnedFd,
        job_ends: Vec<std::os::fd::OwnedFd>,
        _agent: &fastenv::relay::AgentSpec,
    ) -> io::Result<fastenv::launcher::barrier::Held> {
        drop(job_ends);
        self.inner.prepare(argv, barrier)
    }
    fn mounts_job_root_and_volumes(&self) -> bool {
        self.mounts.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn prepare_mounted(
        &self,
        argv: &[String],
        barrier: std::os::fd::OwnedFd,
        job_ends: Vec<std::os::fd::OwnedFd>,
        agent: &fastenv::relay::AgentSpec,
        mounts: &JobMounts,
    ) -> io::Result<fastenv::launcher::barrier::Held> {
        if !mounts.is_empty() {
            if !self.mounts_job_root_and_volumes() {
                return Err(io::Error::other("this launcher mounts nothing"));
            }
            self.seen.lock().unwrap().push(mounts.clone());
        }
        self.prepare_relayed(argv, barrier, job_ends, agent)
    }
}

struct Rig {
    _tmp: tempfile::TempDir,
    server: Arc<wire_server::Server>,
    job: PathBuf,
    registry: Registry,
    digest: String,
    images: Arc<fastenv::native_foundation::LiveImageAdmission<LiveRegistrySource<Registry>>>,
    cache_root: PathBuf,
    volumes: Arc<Volumes>,
    sink: Capture,
    launcher_mounts: Arc<std::sync::atomic::AtomicBool>,
    mounts_seen: Arc<Mutex<Vec<JobMounts>>>,
}

struct Want {
    images: bool,
    volumes: bool,
    telemetry: bool,
}

fn rig(tag: &str, want: Want) -> Rig {
    rig_with(tag, want, |_, _| {})
}

type Images = Arc<fastenv::native_foundation::LiveImageAdmission<LiveRegistrySource<Registry>>>;

fn rig_with(tag: &str, want: Want, tweak: impl FnOnce(&mut wire_server::Config, &Images)) -> Rig {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let tmp = tempfile::Builder::new()
        .prefix(&format!("fe-seam-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    let t = tmp.path();
    let host = fixture::Host::new(&t.join("host")).unwrap();
    let job = t.join("job");
    std::fs::create_dir_all(&job).unwrap();
    let blobs = t.join("blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    let registry = Registry {
        dir: blobs,
        reach: Default::default(),
    };
    let digest = registry.serve("acme/render", &layer());
    let authority = RegistryAuthority::new();
    authority
        .enroll(RegistryEnrollment::controller(PRINCIPAL, &["acme/render"]))
        .unwrap();
    let cache_root = t.join("cache");
    let images = Arc::new(fastenv::native_foundation::LiveImageAdmission::new(
        LayerCache::open(&cache_root).unwrap(),
        LiveRegistrySource::new(registry.clone()),
        authority,
        1,
        ExpansionLimits {
            max_bytes: 1 << 20,
            max_files: 100,
            max_time: Duration::from_secs(20),
        },
    ));
    let volumes = Arc::new(Volumes::open(&t.join("volumes")).unwrap());
    let sink = Capture::default();
    let mut cfg = wire_server::Config::new(
        t.join("state"),
        &host_boot_id().unwrap(),
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec![CORE_PROFILE.to_owned()];
    if want.telemetry {
        // A collector path is a declared relay endpoint, never automatic. The launcher below drops the
        // job's relay ends, so the relay is opened by the daemon and no agent runs: advisory wiring only.
        let port = |_: u8| {
            std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        };
        let table = json!([{
            "name": "collector",
            "class": "collector",
            "protocol": "tcp",
            "listen_port": port(0),
            "to": {"kind": "addr", "addr": "127.0.0.1", "port": port(1)},
            "slots": 2,
            "max_buffer_bytes": 65536,
        }])
        .to_string();
        cfg.relay = Some(Arc::new(
            fastenv::relay::Declarations::from_json(&table).unwrap(),
        ));
    }
    if want.images {
        cfg.images = Some(images.clone());
    }
    if want.volumes {
        cfg.volumes = Some(volumes.clone());
    }
    if want.telemetry {
        let s = sink.clone();
        cfg.telemetry = Some(wire_server::TelemetryConfig {
            policy: CollectorPolicy::new()
                .enroll("ops", "http://127.0.0.1:4318")
                .unwrap(),
            collector_id: "ops".into(),
            tenant: "acme".into(),
            project: "shop".into(),
            limits: Default::default(),
            sink: Some(Arc::new(move |_| Ok(Box::new(s.clone()) as Box<dyn Sink>))),
        });
    }
    tweak(&mut cfg, &images);
    let launcher_mounts = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mounts_seen = Arc::new(Mutex::new(Vec::new()));
    let launcher = Arc::new(NoAgentHold {
        inner: PlainHold {
            dir: job.clone(),
            defeat: None,
        },
        mounts: launcher_mounts.clone(),
        seen: mounts_seen.clone(),
    });
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe())).unwrap();
    Rig {
        _tmp: tmp,
        server,
        job,
        registry,
        digest,
        images,
        cache_root,
        volumes,
        sink,
        launcher_mounts,
        mounts_seen,
    }
}

impl Rig {
    fn who(&self, digests: &[&str]) -> AdmittedAuthority {
        AdmittedAuthority {
            token_id: "t1".into(),
            principal: PRINCIPAL.into(),
            incarnation: None,
            job: "job-1".into(),
            svc_gen: "1".into(),
            host_uid: unsafe { libc::getuid() },
            images: digests.iter().map(|d| d.to_string()).collect(),
            expires_ms: u64::MAX / 4,
        }
    }

    fn spec(&self, service: &str, egress: &[&str], volumes: Vec<VolumeMount>) -> ServiceSpec {
        ServiceSpec {
            image: ImageRef {
                repository: "acme/render".into(),
                digest: self.digest.clone(),
            },
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!(
                    "echo ran >> {}/ran-{service}; exec sleep 300",
                    self.job.display()
                ),
            ],
            env: BTreeMap::new(),
            network: NetworkSpec {
                egress: egress.iter().map(|e| e.to_string()).collect(),
                ..Default::default()
            },
            limits: Limits {
                memory_bytes: Some(256 << 20),
                cpus: Some(1.0),
                pids: Some(64),
                disk_bytes: Some(64 << 20),
                wall_clock_secs: Some(0),
            },
            tier: "grant".into(),
            profile: CORE_PROFILE.into(),
            credentials: Credentials {
                mode: "none".into(),
            },
            volumes,
            files: vec![],
            readiness: None,
            incarnation_env: None,
            image_user: None,
        }
    }

    fn call(
        &self,
        who: Option<&AdmittedAuthority>,
        service: &str,
        n: u64,
        generation: Option<u64>,
        inc: Option<&str>,
        body: Value,
    ) -> Value {
        let mut req = json!({
            "protocol": 1,
            "session": uuid(1),
            "request": uuid(n),
            "scope": {"deployment_id": "shop", "service_id": service},
            "body": body,
        });
        if let Some(g) = generation {
            req["expected_generation"] = json!(g);
        }
        if let Some(i) = inc {
            req["incarnation"] = json!(i);
        }
        self.server.answer_admitted(PRINCIPAL, who, &req)
    }

    fn create(&self, who: &AdmittedAuthority, service: &str, n: u64, spec: &ServiceSpec) {
        let r = self.call(
            Some(who),
            service,
            n,
            None,
            None,
            json!({"op": "create", "spec": spec}),
        );
        assert_eq!(r["ok"], json!(true), "{r}");
    }

    fn prepare(&self, who: Option<&AdmittedAuthority>, service: &str, n: u64, g: u64) -> Value {
        self.call(who, service, n, Some(g), None, json!({"op": "prepare"}))
    }
}

fn inc_of(r: &Value) -> String {
    r["result"]["result"]["incarnation"]
        .as_str()
        .unwrap_or_else(|| panic!("{r}"))
        .to_owned()
}

fn refused_text(r: &Value) -> String {
    r.to_string()
}

#[test]
fn image_admission_authorizes_pins_rechecks_and_releases_through_the_server() {
    let rig = rig(
        "img",
        Want {
            images: true,
            volumes: false,
            telemetry: false,
        },
    );
    let who = rig.who(&[&rig.digest]);
    rig.create(&who, "render", 10, &rig.spec("render", &[], vec![]));
    let r = rig.prepare(Some(&who), "render", 11, 1);
    assert_eq!(r["ok"], json!(true), "{r}");
    let inc = inc_of(&r);
    assert_eq!(
        rig.images.holders(),
        vec![inc.clone()],
        "the pin is held for the incarnation"
    );
    let hex = rig.digest.trim_start_matches("sha256:");
    assert_eq!(rig.images_pins(hex), 1);
    let a = rig.call(
        Some(&who),
        "render",
        12,
        Some(1),
        Some(&inc),
        json!({"op": "activate"}),
    );
    assert_eq!(a["ok"], json!(true), "{a}");
    let st = rig.call(
        Some(&who),
        "render",
        13,
        Some(1),
        Some(&inc),
        json!({"op": "stop", "grace_secs": 1}),
    );
    assert_eq!(st["ok"], json!(true), "{st}");
    assert!(
        rig.images.holders().is_empty(),
        "the pin is released when the job ends"
    );
    assert_eq!(rig.images_pins(hex), 0);
}

impl Rig {
    fn images_pins(&self, hex: &str) -> usize {
        LayerCache::open(&self.cache_root)
            .unwrap()
            .pins_of(&format!("sha256:{hex}"))
            .map(|p| p.len())
            .unwrap_or(0)
    }
}

#[test]
fn image_admission_refuses_an_ungranted_digest_a_withdrawn_repository_and_no_authority() {
    let rig = rig(
        "imgref",
        Want {
            images: true,
            volumes: false,
            telemetry: false,
        },
    );
    let granted = rig.who(&[&rig.digest]);
    let other = format!("sha256:{}", "d".repeat(64));
    let ungranted = rig.who(&[&other]);
    rig.create(&granted, "render", 20, &rig.spec("render", &[], vec![]));

    // A token whose grant does not name the image digest: refused, no process launched.
    let r = rig.prepare(Some(&ungranted), "render", 21, 1);
    assert_eq!(r["ok"], json!(false), "{r}");
    assert_eq!(r["error"]["operation"]["state"], json!("failed"), "{r}");
    assert!(refused_text(&r).contains("not-found"), "{r}");
    assert!(!rig.job.join("ran-render").exists());
    assert!(rig.images.holders().is_empty());

    // No verified authority at all: refused by name, never admitted by form.
    let r = rig.prepare(None, "render", 22, 1);
    assert!(refused_text(&r).contains("no-verified-authority"), "{r}");

    // A warm cache is not permission: withdraw the repository's reach after one success.
    let ok = rig.prepare(Some(&granted), "render", 23, 1);
    assert_eq!(ok["result"]["state"], json!("succeeded"), "{ok}");
    let inc = inc_of(&ok);
    rig.call(
        Some(&granted),
        "render",
        24,
        Some(1),
        Some(&inc),
        json!({"op": "stop", "grace_secs": 1}),
    );
    rig.call(
        Some(&granted),
        "render",
        25,
        Some(1),
        Some(&inc),
        json!({"op": "remove"}),
    );
    rig.registry.withdraw("acme/render", &rig.digest);
    let r = rig.prepare(Some(&granted), "render", 26, 1);
    assert!(refused_text(&r).contains("not-found"), "{r}");
    assert!(rig.images.holders().is_empty());
}

#[test]
fn a_tampered_pinned_tree_is_refused_at_activation_and_runs_no_code() {
    let rig = rig(
        "imgtamper",
        Want {
            images: true,
            volumes: false,
            telemetry: false,
        },
    );
    let who = rig.who(&[&rig.digest]);
    rig.create(&who, "render", 30, &rig.spec("render", &[], vec![]));
    let r = rig.prepare(Some(&who), "render", 31, 1);
    let inc = inc_of(&r);
    let hex = rig.digest.trim_start_matches("sha256:");
    let tree = std::fs::read_dir(&rig.cache_root)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.join("app").is_dir()
                || p.file_name()
                    .is_some_and(|n| n.to_string_lossy().contains(hex))
        });
    let run_sh = walk(&rig.cache_root, "run.sh").expect("the unpacked tree holds run.sh");
    let _ = tree;
    // The tree is made read-only by the cache; the same uid may still replace the file.
    let mut perms = std::fs::metadata(run_sh.parent().unwrap())
        .unwrap()
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(run_sh.parent().unwrap(), perms).unwrap();
    std::fs::remove_file(&run_sh).unwrap();
    std::fs::write(&run_sh, b"evil\n").unwrap();
    let a = rig.call(
        Some(&who),
        "render",
        32,
        Some(1),
        Some(&inc),
        json!({"op": "activate"}),
    );
    assert!(refused_text(&a).contains("image"), "{a}");
    assert_ne!(a["result"]["state"], json!("succeeded"), "{a}");
    assert!(!rig.job.join("ran-render").exists(), "no image code ran");
}

fn walk(dir: &Path, name: &str) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.filter_map(Result::ok) {
        let p = e.path();
        if p.file_name().is_some_and(|n| n == name) {
            return Some(p);
        }
        if p.is_dir() {
            if let Some(f) = walk(&p, name) {
                return Some(f);
            }
        }
    }
    None
}

fn mount(name: &str, read_only: bool) -> VolumeMount {
    VolumeMount {
        name: name.into(),
        path: format!("/{name}"),
        read_only,
        before_service: None,
    }
}

fn new_volume(id: &str) -> NewVolume {
    NewVolume {
        id: id.into(),
        owner: PRINCIPAL.into(),
        scope: "shop/render".into(),
        byte_budget: 1 << 20,
        inode_budget: 1000,
        retain: Retain::Retain,
        shared_readonly: false,
        guarantee: DiskGuarantee::Observed,
    }
}

#[test]
fn volumes_attach_as_a_fenced_exclusive_writer_through_prepare() {
    let rig = rig(
        "vol",
        Want {
            images: false,
            volumes: true,
            telemetry: false,
        },
    );
    let who = rig.who(&[&rig.digest]);
    rig.volumes
        .create(
            new_volume("data"),
            rig.server.ledger(),
            "grant-root",
            fastenv::quota::admission::StorageCapability::PROVEN_TODAY,
        )
        .unwrap();
    rig.create(
        &who,
        "render",
        40,
        &rig.spec("render", &[], vec![mount("data", false)]),
    );
    let r = rig.prepare(Some(&who), "render", 41, 1);
    assert_eq!(r["result"]["state"], json!("succeeded"), "{r}");
    let inc = inc_of(&r);
    let rec = rig.volumes.get("data").unwrap();
    assert_eq!(rec.generation, 1);
    assert_eq!(rec.attachments.len(), 1);
    assert_eq!(rec.attachments[0].incarnation, inc);

    // A second writer is refused while the first is live: the journal is the liveness proof.
    let life = JournalLiveness(rig.server.journal());
    let second = rig.volumes.attach(
        PRINCIPAL,
        "shop/render",
        "data",
        "other",
        Access::ExclusiveWrite,
        1,
        &life,
    );
    assert!(
        matches!(second, Err(VolumeError::WriterAttached { .. })),
        "{second:?}"
    );
    // Defeat run: with fencing off the same second writer is granted. The fence is load-bearing.
    rig.volumes.set_defeat(VolumeDefeat::NoFencing);
    let defeated = rig.volumes.attach(
        PRINCIPAL,
        "shop/render",
        "data",
        "other",
        Access::ExclusiveWrite,
        1,
        &life,
    );
    assert!(defeated.is_ok(), "{defeated:?}");
    rig.volumes.set_defeat(VolumeDefeat::None);
}

#[test]
fn a_spec_naming_an_unknown_volume_or_a_daemon_with_no_volumes_is_refused() {
    let rig = rig(
        "volref",
        Want {
            images: false,
            volumes: true,
            telemetry: false,
        },
    );
    let who = rig.who(&[&rig.digest]);
    rig.create(
        &who,
        "render",
        50,
        &rig.spec("render", &[], vec![mount("nope", false)]),
    );
    let r = rig.prepare(Some(&who), "render", 51, 1);
    assert!(refused_text(&r).contains("unknown-volume"), "{r}");
    assert!(!rig.job.join("ran-render").exists());

    let bare = rig_without_volumes();
    let who = bare.who(&[&bare.digest]);
    bare.create(
        &who,
        "render",
        52,
        &bare.spec("render", &[], vec![mount("data", false)]),
    );
    let r = bare.prepare(Some(&who), "render", 53, 1);
    assert!(refused_text(&r).contains("volumes-not-served"), "{r}");
}

fn rig_without_volumes() -> Rig {
    rig(
        "novol",
        Want {
            images: false,
            volumes: false,
            telemetry: false,
        },
    )
}

#[test]
fn telemetry_exports_only_when_the_spec_grants_the_collector() {
    let rig = rig(
        "tel",
        Want {
            images: false,
            volumes: false,
            telemetry: true,
        },
    );
    let who = rig.who(&[&rig.digest]);
    // Granted: the lifecycle reaches the operator's collector.
    rig.create(
        &who,
        "render",
        60,
        &rig.spec("render", &["collector"], vec![]),
    );
    let r = rig.prepare(Some(&who), "render", 61, 1);
    let inc = inc_of(&r);
    let a = rig.call(
        Some(&who),
        "render",
        62,
        Some(1),
        Some(&inc),
        json!({"op": "activate"}),
    );
    assert_eq!(a["ok"], json!(true), "{a}");
    rig.call(
        Some(&who),
        "render",
        63,
        Some(1),
        Some(&inc),
        json!({"op": "stop", "grace_secs": 1}),
    );
    let seen = rig.sink.0.lock().unwrap().join("\n");
    assert!(seen.contains("runtime.started"), "{seen}");
    assert!(seen.contains("runtime.stopped"), "{seen}");
    assert!(
        seen.contains(&inc),
        "attribution names the incarnation: {seen}"
    );

    // Not granted: nothing is exported for the second service, whatever the operator configured.
    let before = rig.sink.0.lock().unwrap().len();
    rig.create(&who, "other", 70, &rig.spec("other", &[], vec![]));
    let r = rig.prepare(Some(&who), "other", 71, 1);
    let inc2 = inc_of(&r);
    rig.call(
        Some(&who),
        "other",
        72,
        Some(1),
        Some(&inc2),
        json!({"op": "activate"}),
    );
    rig.call(
        Some(&who),
        "other",
        73,
        Some(1),
        Some(&inc2),
        json!({"op": "stop", "grace_secs": 1}),
    );
    assert_eq!(
        rig.sink.0.lock().unwrap().len(),
        before,
        "no collector grant, no export"
    );
}

#[test]
fn a_fully_configured_server_observes_every_integration_wired_and_still_never_passes_alone() {
    let rig = rig(
        "all",
        Want {
            images: true,
            volumes: true,
            telemetry: true,
        },
    );
    let o = observe(&rig.server);
    for i in [
        Integration::AuthorizedImages,
        Integration::FencedVolumes,
        Integration::Telemetry,
    ] {
        assert!(wiring(&o, i).is_wired(), "{i:?}");
    }
    // Wired is advisory: the run is still the journal fixture's, so acceptance refuses it.
    let f = fastenv::conformance::fixture::JournalFixture::new().advertising(MATRIX_PROFILE);
    let run = FoundationRun::from_report(&run_profile(&f, MATRIX_PROFILE), "unrecorded", "main");
    let r = accept(&NATIVE_FOUNDATION, &o, &run);
    assert!(r.iter().any(|x| matches!(
        x,
        AcceptanceRefusal::Run(FoundationRefusal::NotNativeProvider { .. })
    )));
    // Defeat run: take the configuration away again and the integration is refused.
    let bare = rig_without_volumes();
    assert!(!wiring(&observe(&bare.server), Integration::FencedVolumes).is_wired());
}

// ---- the job's root and volume mounts (fastenv-launcher-job-root-and-volume-mounts) ------------------
//
// ADVISORY. The launcher here is `NoAgentHold`: it records the `JobMounts` the real server decided and
// does not mount. Observed: which tree, which binds, which mode, and that every refusal happens before
// the entrypoint can run. NOT observed: the kernel mount, the pivot into the tree, a write through a
// read-only bind. Those need the unshared user namespace and the installed fastenv-ns on a grant host
// (`tests/grant_host.rs`, `grant_host_the_pinned_tree_is_the_root_and_a_volume_is_bound`).

fn mount_at(name: &str, path: &str, read_only: bool) -> VolumeMount {
    VolumeMount {
        name: name.into(),
        path: path.into(),
        read_only,
        before_service: None,
    }
}

fn data_volume(rig: &Rig) {
    rig.volumes
        .create(
            new_volume("data"),
            rig.server.ledger(),
            "grant-root",
            fastenv::quota::admission::StorageCapability::PROVEN_TODAY,
        )
        .unwrap();
}

const BOTH: Want = Want {
    images: true,
    volumes: true,
    telemetry: false,
};

/// Replace the pinned tree's `run.sh` the way an attacker with the daemon's uid could.
fn tamper(cache_root: &Path) {
    let run_sh = walk(cache_root, "run.sh").expect("the unpacked tree holds run.sh");
    let dir = run_sh.parent().unwrap();
    let mut perms = std::fs::metadata(dir).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(dir, perms).unwrap();
    std::fs::remove_file(&run_sh).unwrap();
    std::fs::write(&run_sh, b"evil\n").unwrap();
}

fn activate(rig: &Rig, who: &AdmittedAuthority, service: &str, n: u64, inc: &str) -> Value {
    rig.call(
        Some(who),
        service,
        n,
        Some(1),
        Some(inc),
        json!({"op": "activate"}),
    )
}

#[test]
fn the_pinned_tree_is_the_jobs_root_and_a_volume_is_bound_with_its_fence() {
    let rig = rig("jr-root", BOTH);
    data_volume(&rig);
    std::fs::write(rig.volumes.data_dir("data").join("keep"), b"data").unwrap();
    let who = rig.who(&[&rig.digest]);
    rig.create(
        &who,
        "render",
        60,
        &rig.spec("render", &[], vec![mount_at("data", "/app", false)]),
    );
    let r = rig.prepare(Some(&who), "render", 61, 1);
    assert_eq!(r["result"]["state"], json!("succeeded"), "{r}");
    let inc = inc_of(&r);
    let seen = rig.mounts_seen.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        1,
        "the launcher was asked for one mounted launch"
    );
    let root = seen[0].root.clone().expect("the pinned tree is the root");
    assert!(
        root.starts_with(&rig.cache_root) && root.join("app/run.sh").is_file(),
        "the root is the cache's pinned tree: {root:?}"
    );
    assert_eq!(
        seen[0].binds,
        vec![fastenv::ns::Bind {
            source: rig.volumes.data_dir("data"),
            target: PathBuf::from("/app"),
            read_only: false,
        }],
        "one writable bind of the operator's data directory"
    );
    let rec = rig.volumes.get("data").unwrap();
    assert_eq!(rec.attachments.len(), 1);
    assert_eq!(rec.attachments[0].access, Access::ExclusiveWrite);
    assert!(!rig.job.join("ran-render").exists(), "prepare ran no code");

    let a = activate(&rig, &who, "render", 62, &inc);
    assert_eq!(a["ok"], json!(true), "{a}");
    let st = rig.call(
        Some(&who),
        "render",
        63,
        Some(1),
        Some(&inc),
        json!({"op": "stop", "grace_secs": 1}),
    );
    assert_eq!(st["ok"], json!(true), "{st}");
    assert!(rig.images.holders().is_empty(), "stop releases the pin");
    assert!(
        rig.volumes.get("data").unwrap().attachments.is_empty(),
        "stop detaches the volume"
    );
    let rm = rig.call(
        Some(&who),
        "render",
        64,
        Some(1),
        Some(&inc),
        json!({"op": "remove"}),
    );
    assert_eq!(rm["ok"], json!(true), "{rm}");
    assert_eq!(
        std::fs::read(rig.volumes.data_dir("data").join("keep")).unwrap(),
        b"data",
        "data is never deleted"
    );
}

#[test]
fn a_read_only_volume_is_bound_read_only_as_a_reader() {
    let rig = rig("jr-ro", BOTH);
    data_volume(&rig);
    let who = rig.who(&[&rig.digest]);
    rig.create(
        &who,
        "render",
        65,
        &rig.spec("render", &[], vec![mount_at("data", "/app", true)]),
    );
    let r = rig.prepare(Some(&who), "render", 66, 1);
    assert_eq!(r["result"]["state"], json!("succeeded"), "{r}");
    let seen = rig.mounts_seen.lock().unwrap().clone();
    assert!(seen[0].binds[0].read_only, "{seen:?}");
    assert_eq!(
        rig.volumes.get("data").unwrap().attachments[0].access,
        Access::ReadOnly
    );
    assert_eq!(rig.volumes.get("data").unwrap().generation, 0);
}

#[test]
fn a_mount_point_missing_from_the_image_is_refused_and_nothing_is_held() {
    let rig = rig("jr-nopoint", BOTH);
    data_volume(&rig);
    let who = rig.who(&[&rig.digest]);
    rig.create(
        &who,
        "render",
        67,
        &rig.spec("render", &[], vec![mount_at("data", "/nope", false)]),
    );
    let r = rig.prepare(Some(&who), "render", 68, 1);
    assert!(refused_text(&r).contains("mount-refused"), "{r}");
    assert!(rig.mounts_seen.lock().unwrap().is_empty());
    assert!(rig.images.holders().is_empty(), "the pin is given back");
    assert!(rig.volumes.get("data").unwrap().attachments.is_empty());
    assert!(!rig.job.join("ran-render").exists());
}

#[test]
fn an_unfenced_volume_is_refused_after_the_hold_and_abandon_releases_pin_and_attachment() {
    let rig = rig("jr-foreign", BOTH);
    data_volume(&rig);
    let who = rig.who(&[&rig.digest]);
    // The volume belongs to scope shop/render. Another service may not write it.
    rig.create(
        &who,
        "intruder",
        69,
        &rig.spec("intruder", &[], vec![mount_at("data", "/app", false)]),
    );
    let r = rig.prepare(Some(&who), "intruder", 70, 1);
    assert_eq!(r["ok"], json!(false), "{r}");
    assert!(refused_text(&r).contains("foreign"), "{r}");
    assert!(!rig.job.join("ran-intruder").exists(), "no code ran");
    assert!(rig.images.holders().is_empty(), "abandon released the pin");
    assert!(
        rig.volumes.get("data").unwrap().attachments.is_empty(),
        "nothing stays attached"
    );
}

#[test]
fn a_revoked_writer_grant_refuses_activation_and_runs_no_code() {
    struct Proven;
    impl fastenv::quota::volume::Liveness for Proven {
        fn life(&self, _: &str) -> fastenv::quota::volume::Life {
            fastenv::quota::volume::Life::Terminated
        }
    }
    let rig = rig("jr-revoked", BOTH);
    data_volume(&rig);
    let who = rig.who(&[&rig.digest]);
    rig.create(
        &who,
        "render",
        71,
        &rig.spec("render", &[], vec![mount_at("data", "/app", false)]),
    );
    let r = rig.prepare(Some(&who), "render", 72, 1);
    let inc = inc_of(&r);
    // An operator hand-over with proof that the old writer is over: its grant is revoked.
    rig.volumes
        .attach(
            PRINCIPAL,
            "shop/render",
            "data",
            "successor",
            Access::ExclusiveWrite,
            1,
            &Proven,
        )
        .unwrap();
    let a = activate(&rig, &who, "render", 73, &inc);
    assert!(refused_text(&a).contains("grant-revoked"), "{a}");
    assert!(!rig.job.join("ran-render").exists(), "no image code ran");
}

#[test]
fn a_revoked_reader_grant_refuses_activation() {
    let rig = rig("jr-revoked-ro", BOTH);
    data_volume(&rig);
    let who = rig.who(&[&rig.digest]);
    rig.create(
        &who,
        "render",
        74,
        &rig.spec("render", &[], vec![mount_at("data", "/app", true)]),
    );
    let inc = inc_of(&rig.prepare(Some(&who), "render", 75, 1));
    let life = JournalLiveness(rig.server.journal());
    assert!(rig.volumes.detach(PRINCIPAL, "data", &inc, &life).unwrap());
    let a = activate(&rig, &who, "render", 76, &inc);
    assert!(refused_text(&a).contains("grant-revoked"), "{a}");
    assert!(!rig.job.join("ran-render").exists());
}

#[test]
fn a_launcher_that_mounts_nothing_is_refused_as_unsupported_before_any_launch() {
    let rig = rig("jr-nomount", BOTH);
    data_volume(&rig);
    rig.launcher_mounts
        .store(false, std::sync::atomic::Ordering::SeqCst);
    // The foundation no longer publishes the integrations the server cannot serve.
    let o = observe(&rig.server);
    assert!(!wiring(&o, Integration::AuthorizedImages).is_wired());
    assert!(!wiring(&o, Integration::FencedVolumes).is_wired());
    let who = rig.who(&[&rig.digest]);
    rig.create(&who, "render", 77, &rig.spec("render", &[], vec![]));
    let r = rig.prepare(Some(&who), "render", 78, 1);
    assert_eq!(r["ok"], json!(false), "{r}");
    assert!(
        refused_text(&r).contains("job-root-and-volume-mounts"),
        "{r}"
    );
    assert!(rig.images.holders().is_empty());
    assert!(!rig.job.join("ran-render").exists());
    // Control: the same server with a mounting launcher is wired.
    rig.launcher_mounts
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let o = observe(&rig.server);
    assert!(wiring(&o, Integration::AuthorizedImages).is_wired());
    assert!(wiring(&o, Integration::FencedVolumes).is_wired());
}

/// Admits through the real cache, then edits the pinned tree before the server asks for the root:
/// the window `job_root` verification exists to close.
struct TamperAfterAdmit {
    inner: Images,
    cache_root: PathBuf,
}

impl wire_server::ImageAdmission for TamperAfterAdmit {
    fn admit(
        &self,
        who: &AdmittedAuthority,
        image: &ImageRef,
        holder: &str,
        now_secs: u64,
    ) -> Result<(), String> {
        self.inner.admit(who, image, holder, now_secs)?;
        tamper(&self.cache_root);
        Ok(())
    }
    fn recheck(&self, holder: &str) -> Result<(), String> {
        self.inner.recheck(holder)
    }
    fn release(&self, holder: &str) {
        self.inner.release(holder)
    }
    fn job_root(&self, holder: &str, verify: bool) -> Result<Option<PathBuf>, String> {
        wire_server::ImageAdmission::job_root(&*self.inner, holder, verify)
    }
}

fn tampering_rig(tag: &str, defeat: bool) -> Rig {
    rig_with(tag, BOTH, |cfg, images| {
        let root = images.cache.root().to_path_buf();
        cfg.images = Some(Arc::new(TamperAfterAdmit {
            inner: images.clone(),
            cache_root: root,
        }));
        if defeat {
            cfg.defeat = wire_server::Defeat::NoMountVerification;
        }
    })
}

#[test]
fn a_tampered_tree_is_refused_before_the_mount_and_runs_no_code() {
    let rig = tampering_rig("jr-tamper", false);
    let who = rig.who(&[&rig.digest]);
    rig.create(&who, "render", 80, &rig.spec("render", &[], vec![]));
    let r = rig.prepare(Some(&who), "render", 81, 1);
    assert_eq!(r["ok"], json!(false), "{r}");
    assert!(refused_text(&r).contains("image"), "{r}");
    assert!(
        rig.mounts_seen.lock().unwrap().is_empty(),
        "no mount was asked for"
    );
    assert!(rig.images.holders().is_empty(), "the pin is given back");
    assert!(!rig.job.join("ran-render").exists());
}

#[test]
fn defeat_run_without_tree_verification_a_tampered_image_becomes_the_root() {
    let rig = tampering_rig("jr-tamper-defeat", true);
    let who = rig.who(&[&rig.digest]);
    rig.create(&who, "render", 82, &rig.spec("render", &[], vec![]));
    let r = rig.prepare(Some(&who), "render", 83, 1);
    // The mutation accepts the tampered tree and hands it to the launcher as the job's root. The
    // implementation (the test above) refuses the identical sequence.
    assert_eq!(r["result"]["state"], json!("succeeded"), "{r}");
    let seen = rig.mounts_seen.lock().unwrap().clone();
    let root = seen[0].root.clone().unwrap();
    assert_eq!(
        std::fs::read(root.join("app/run.sh")).unwrap(),
        b"evil\n",
        "the tampered file is what the job would run"
    );
}

#[test]
fn defeat_run_without_the_writer_fence_a_second_writer_is_accepted() {
    let rig = rig("jr-fence-defeat", BOTH);
    data_volume(&rig);
    let who = rig.who(&[&rig.digest]);
    rig.create(
        &who,
        "render",
        84,
        &rig.spec("render", &[], vec![mount_at("data", "/app", false)]),
    );
    let _inc = inc_of(&rig.prepare(Some(&who), "render", 85, 1));
    let life = JournalLiveness(rig.server.journal());
    let attempt = |who: &str| {
        rig.volumes.attach(
            PRINCIPAL,
            "shop/render",
            "data",
            who,
            Access::ExclusiveWrite,
            1,
            &life,
        )
    };
    assert!(
        matches!(attempt("second"), Err(VolumeError::WriterAttached { .. })),
        "the implementation refuses a second live writer"
    );
    rig.volumes.set_defeat(VolumeDefeat::NoFencing);
    assert!(attempt("second").is_ok(), "the mutation accepts it");
    rig.volumes.set_defeat(VolumeDefeat::None);
}

// ---- a setup job writes its service's volume (native-setup-job-writes-its-service-volume) ------------
//
// ADVISORY, as above: the launcher mounts nothing. Observed: the real server's admission, fence and
// detach. The write through the kernel bind is `melt-cli --test native_typical_real` on a grant host.

/// A live domain watchdog on the rig's state directory, which a timed job's `prepare` needs.
struct Dog(Arc<std::sync::atomic::AtomicBool>);

impl Drop for Dog {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

fn hand_over_rig(tag: &str) -> (Rig, Dog) {
    let rig = rig(tag, BOTH);
    data_volume(&rig);
    let t = rig._tmp.path();
    let host = fixture::Host::new(&t.join("host")).unwrap();
    let dog = fastenv::watchdog::Supervisor::open(
        &t.join("state").join(fastenv::watchdog::DIR),
        &host_boot_id().unwrap(),
        Box::new(host.probe()),
        Arc::new(fastenv::journal::SystemClock),
        Default::default(),
    )
    .unwrap();
    let keep = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let k = keep.clone();
    std::thread::spawn(move || dog.run_while(|| k.load(std::sync::atomic::Ordering::SeqCst)));
    (rig, Dog(keep))
}

/// A job's spec: a bounded workload that mounts `data` writable and ends before `before`.
fn job_spec(rig: &Rig, job: &str, before: Option<&str>) -> ServiceSpec {
    let mut m = mount_at("data", "/app", false);
    m.before_service = before.map(str::to_owned);
    let mut s = rig.spec(job, &[], vec![m]);
    s.limits.wall_clock_secs = Some(300);
    s
}

fn stop(rig: &Rig, who: &AdmittedAuthority, service: &str, n: u64, inc: &str) {
    let r = rig.call(
        Some(who),
        service,
        n,
        Some(1),
        Some(inc),
        json!({"op": "stop", "grace_secs": 1}),
    );
    assert_eq!(r["ok"], json!(true), "{r}");
}

#[test]
fn a_setup_job_writes_the_service_volume_ends_and_the_service_starts_on_it() {
    let (rig, _dog) = hand_over_rig("ho-ok");
    let who = rig.who(&[&rig.digest]);
    let mut spec = job_spec(&rig, "initdb", Some("render"));
    // The job ends by itself, as a setup job does.
    spec.command[2] = "exit 0".into();
    rig.create(&who, "initdb", 80, &spec);
    let r = rig.prepare(Some(&who), "initdb", 81, 1);
    assert_eq!(r["result"]["state"], json!("succeeded"), "{r}");
    let inc = inc_of(&r);
    let rec = rig.volumes.get("data").unwrap();
    assert_eq!(rec.scope, "shop/render");
    assert_eq!(rec.attachments.len(), 1);
    assert_eq!(rec.attachments[0].incarnation, inc);
    assert_eq!(rec.attachments[0].scope, "shop/initdb");
    assert_eq!(rec.attachments[0].access, Access::ExclusiveWrite);
    assert!(!rig.mounts_seen.lock().unwrap()[0].binds[0].read_only);
    let a = activate(&rig, &who, "initdb", 82, &inc);
    assert_eq!(a["ok"], json!(true), "{a}");
    let until = std::time::Instant::now() + Duration::from_secs(30);
    while !rig.volumes.get("data").unwrap().attachments.is_empty() {
        assert!(
            std::time::Instant::now() < until,
            "the ended job's write was not revoked"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    rig.create(
        &who,
        "render",
        83,
        &rig.spec("render", &[], vec![mount_at("data", "/app", false)]),
    );
    let r = rig.prepare(Some(&who), "render", 84, 1);
    assert_eq!(r["result"]["state"], json!("succeeded"), "{r}");
    let rec = rig.volumes.get("data").unwrap();
    assert_eq!(rec.generation, 2);
    assert_eq!(rec.attachments[0].scope, "shop/render");
}

#[test]
fn a_setup_job_volume_write_is_refused_while_the_service_runs() {
    // The service mounts the volume, then one that does not: either is a live incarnation.
    for (tag, mounted) in [("ho-run", true), ("ho-run-bare", false)] {
        let (rig, _dog) = hand_over_rig(tag);
        let who = rig.who(&[&rig.digest]);
        let volumes = mounted.then(|| mount_at("data", "/app", false));
        rig.create(
            &who,
            "render",
            85,
            &rig.spec("render", &[], volumes.into_iter().collect()),
        );
        let svc = inc_of(&rig.prepare(Some(&who), "render", 86, 1));
        let a = activate(&rig, &who, "render", 87, &svc);
        assert_eq!(a["ok"], json!(true), "{a}");
        rig.create(
            &who,
            "initdb",
            88,
            &job_spec(&rig, "initdb", Some("render")),
        );
        let r = rig.prepare(Some(&who), "initdb", 89, 1);
        assert_eq!(r["ok"], json!(false), "{r}");
        assert!(refused_text(&r).contains("service-live"), "{r}");
        assert!(!rig.job.join("ran-initdb").exists(), "no code ran");
        stop(&rig, &who, "render", 90, &svc);
    }
}

#[test]
fn a_setup_job_volume_write_with_no_ordering_before_the_service_is_refused() {
    let (rig, _dog) = hand_over_rig("ho-order");
    let who = rig.who(&[&rig.digest]);
    for (job, n, before, name) in [
        ("initdb", 91, None, "foreign"),
        ("seed", 93, Some("api"), "not-ordered"),
    ] {
        rig.create(&who, job, n, &job_spec(&rig, job, before));
        let r = rig.prepare(Some(&who), job, n + 1, 1);
        assert_eq!(r["ok"], json!(false), "{r}");
        assert!(refused_text(&r).contains(name), "{r}");
        assert!(!rig.job.join(format!("ran-{job}")).exists(), "no code ran");
    }
    assert!(rig.volumes.get("data").unwrap().attachments.is_empty());
}

#[test]
fn a_second_volume_writer_is_refused_while_a_setup_job_holds_it() {
    let (rig, _dog) = hand_over_rig("ho-two");
    let who = rig.who(&[&rig.digest]);
    rig.create(
        &who,
        "initdb",
        95,
        &job_spec(&rig, "initdb", Some("render")),
    );
    let r = rig.prepare(Some(&who), "initdb", 96, 1);
    assert_eq!(r["result"]["state"], json!("succeeded"), "{r}");
    let first = inc_of(&r);
    rig.create(&who, "seed", 97, &job_spec(&rig, "seed", Some("render")));
    let r = rig.prepare(Some(&who), "seed", 98, 1);
    assert!(refused_text(&r).contains("writer-attached"), "{r}");
    rig.create(
        &who,
        "render",
        99,
        &rig.spec("render", &[], vec![mount_at("data", "/app", false)]),
    );
    let r = rig.prepare(Some(&who), "render", 100, 1);
    assert!(refused_text(&r).contains("writer-attached"), "{r}");
    assert_eq!(rig.volumes.get("data").unwrap().attachments.len(), 1);
    stop(&rig, &who, "initdb", 101, &first);
}

#[test]
fn a_volume_hand_over_from_anything_but_a_bounded_writer_is_refused_at_create() {
    let (rig, _dog) = hand_over_rig("ho-shape");
    let who = rig.who(&[&rig.digest]);
    let mut unbounded = job_spec(&rig, "initdb", Some("render"));
    unbounded.limits.wall_clock_secs = Some(0);
    let mut reader = job_spec(&rig, "initdb", Some("render"));
    reader.volumes[0].read_only = true;
    let unnamed = job_spec(&rig, "initdb", Some("not a service"));
    for (n, spec) in [(102, unbounded), (103, reader), (104, unnamed)] {
        let r = rig.call(
            Some(&who),
            "initdb",
            n,
            None,
            None,
            json!({"op": "create", "spec": spec}),
        );
        assert_eq!(r["ok"], json!(false), "{r}");
        assert!(refused_text(&r).contains("volumes.before_service"), "{r}");
    }
}
