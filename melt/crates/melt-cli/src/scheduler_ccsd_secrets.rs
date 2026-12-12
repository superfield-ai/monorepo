//! A scaled service's secret released from CCSD (feature `melt-scheduler-scaled-secrets-from-ccsd`,
//! `docs/design/deploy.md`, "Secrets of a scaled service").
//!
//! Evidence class: ADVISORY. The shipped `ccsd` and `ccsd-ctl` over a scratch store under a Development policy, the
//! provider double behind a recorder, the stub queue API, the production authority and the production
//! `QueueReplicaCredentials` with real melt-cred lease sockets. The test acts as each replica. Nothing here skips: a
//! `ccsd` that cannot be built or started fails the test.

use super::tests::{
    fast, files_holding, scaled_spec, stub, test_deps, tmp, workers, Dbl, Deadline, Dir, Pki, Stub,
    TestDeps, Watch,
};
use super::*;
use crate::deploy::Spec;
use fastenv::backend::{DeploymentId, Generation, IncarnationId, Scope, ServiceId, ServiceSpec};
use fastenv::reservations::{Replica, ReplicaState};
use melt_cred::ccsd::CcsdClient;
use melt_worker::replica_lease::ReplicaLease;
use serde_json::json;
use std::collections::BTreeMap;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

/// The CCSD path of the one secret.
const SECRET_PATH: &str = "/carbonext/model-key";
/// Two versions of it. Plain text, so a leak into a file, a record or a line is found by its bytes.
const V1: &str = "sk-ccsd-canary-v1-8c41f0ad2b9e7356";
const V2: &str = "sk-ccsd-canary-v2-1f7d93b04ae62c58";
/// The variable that names the secret's scope in a replica's environment.
const SCOPE_ENV: &str = "MELT_SECRET_SCOPE_MODEL_KEY";

/// A real `ccsd` on a new store, with this UID as its administrator and the one allowed peer.
pub(super) struct Ccsd {
    child: Child,
    pub(super) socket: PathBuf,
    pub(super) uid: u32,
    /// The store, the policy and the daemon's log.
    pub(super) dir: Dir,
    /// The seal service that holds the store's KEK (feature `ccsd-software-seal-retired`).
    _seal: crate::dev_ccsd::tests::TestSeal,
}

impl Ccsd {
    /// Start the daemon, apply a Development policy and make the vault. With `release_rule`, the policy's one rule
    /// lets this UID release [`SECRET_PATH`]. Without it the policy has no rule.
    fn start(release_rule: bool) -> Ccsd {
        Ccsd::start_releasing(release_rule.then_some(SECRET_PATH))
    }

    /// As [`Ccsd::start`], with the one release rule on `path`, and none without it.
    pub(super) fn start_releasing(path: Option<&str>) -> Ccsd {
        let bins = crate::dev_ccsd::tests::ccsd_bins();
        let dir = tmp("mccsd");
        let socket = dir.0.join("ccsd.sock");
        let uid = std::fs::metadata("/proc/self").unwrap().uid();
        let log = dir.0.join("ccsd.log");
        let out = std::fs::File::create(&log).unwrap();
        let seal = crate::dev_ccsd::tests::TestSeal::start(&dir.0);
        let child = Command::new(bins.join("ccsd"))
            .arg("--socket")
            .arg(&socket)
            .args(["--allow-uid", &uid.to_string(), "--admin", &uid.to_string()])
            .arg("--create-store")
            .arg("--store")
            .arg(dir.0.join("store"))
            .args(&seal.flags)
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .spawn()
            .expect("start ccsd");
        let mut ccsd = Ccsd {
            child,
            socket,
            uid,
            dir,
            _seal: seal,
        };
        let started = std::time::Instant::now();
        let text = loop {
            let text = std::fs::read_to_string(&log).unwrap();
            if text.contains("ccsd: listening on ") {
                break text;
            }
            let ended = ccsd.child.try_wait().unwrap();
            assert!(ended.is_none(), "ccsd ended {ended:?}: {text}");
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "ccsd did not listen: {text}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let store_id = text
            .lines()
            .find(|l| l.contains("created store "))
            .and_then(|l| l.split_whitespace().next_back())
            .unwrap_or_else(|| panic!("ccsd printed no store id: {text}"));
        let rules = match path {
            Some(path) => {
                json!([{"id": "release-one-path", "kind": "allow", "actions": ["release"], "uids": [uid],
                        "paths": [path], "tiers": [0], "delivery_modes": ["socket-release"]}])
            }
            None => json!([]),
        };
        let policy = ccsd.dir.0.join("policy.json");
        std::fs::write(
            &policy,
            json!({"mode": "development", "store_id": store_id, "policy_epoch": 1, "roster_epoch": 1,
                   "rules": rules})
            .to_string(),
        )
        .unwrap();
        let applied = Command::new(bins.join("ccsd-ctl"))
            .arg("--socket")
            .arg(&ccsd.socket)
            .args(["policy", "apply"])
            .arg(&policy)
            .env_clear()
            .output()
            .expect("run ccsd-ctl");
        assert!(
            applied.status.success(),
            "ccsd-ctl policy apply: {}",
            String::from_utf8_lossy(&applied.stderr)
        );
        ccsd.client().vault_init().expect("vault init");
        ccsd
    }

    pub(super) fn client(&self) -> CcsdClient {
        CcsdClient::connect(&self.socket, Duration::from_secs(30)).expect("connect to ccsd")
    }

    /// Store `value` as the next version of [`SECRET_PATH`], owned by this UID.
    fn store(&self, value: &str) {
        self.client()
            .secret_store(self.uid, SECRET_PATH, value.as_bytes())
            .expect("secret store");
    }
}

impl Drop for Ccsd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The spec's one scaled service, `render`, with `model-key` from the CCSD static secret `path` over `socket`.
fn ccsd_spec(root: &Path, path: &str, socket: &Path) -> Spec {
    scaled_spec(
        root,
        &format!(
            "    scale: {{min: 1, max: 1}}\n    secrets: {{model-key: {{ccsd: {path}, ccsd_socket: {}}}}}\n",
            socket.display()
        ),
    )
}

/// A scheduler over the doubles for one spec that names `ccsd`.
struct Harness {
    stb: Stub,
    dbl: Dbl,
    watch: Arc<Watch>,
    deps: TestDeps,
    /// The runtime root.
    root: Dir,
    spec: Spec,
    _pki: Pki,
}

impl Harness {
    fn new(ccsd: &Ccsd) -> Harness {
        let pki = Pki::new();
        let (server_id, ctrl) = (pki.issue("server"), pki.issue("controller"));
        let stb = stub(&pki, &ctrl, &server_id);
        let dbl = Dbl::default();
        let watch = Arc::new(Watch {
            inner: dbl.clone(),
            stub: Some(Arc::clone(&stb.state)),
            log: Mutex::new(Vec::new()),
            created: Mutex::new(Vec::new()),
        });
        let mut deps = test_deps(&dbl, stb.server.local_addr(), ctrl, &pki);
        deps.watch = Some(Arc::clone(&watch));
        let root = tmp("mccsd-root");
        let spec = ccsd_spec(&root.0, SECRET_PATH, &ccsd.socket);
        Harness {
            stb,
            dbl,
            watch,
            deps,
            root,
            spec,
            _pki: pki,
        }
    }

    /// Run the scheduler. Each replica, once ready, reads its secret as a worker does. `after` is told how many have
    /// read and the last one's incarnation, and answers whether the run is over.
    fn run(&self, after: impl Fn(usize, &IncarnationId) -> bool + Sync) -> Ran {
        let stop = Arc::new(AtomicBool::new(false));
        let w = workers(
            Arc::clone(&self.stb.state),
            self.dbl.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&stop),
        );
        let replicas: Mutex<Vec<ReplicaRead>> = Mutex::new(Vec::new());
        let lines: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let observe = |svc: &str, r: &TickReport, _: &[OrphanFinding]| {
            lines.lock().unwrap().extend(event_lines(svc, r));
            for (id, inc) in self.dbl.running() {
                let known = replicas.lock().unwrap().iter().any(|x| x.inc == inc);
                if !r.ready.contains(&id) || known {
                    continue;
                }
                let env = self.dbl.env_of(&inc);
                let lease = ReplicaLease::from_lookup(|k| env.get(k).cloned())
                    .expect("the replica's environment names its lease socket");
                let read = lease
                    .read_secret(&env[SCOPE_ENV])
                    .map(|s| s.expose().to_vec());
                let n = {
                    let mut g = replicas.lock().unwrap();
                    g.push(ReplicaRead {
                        inc: inc.clone(),
                        env,
                        created_env: self.dbl.created_env_of(&inc),
                        read,
                    });
                    g.len()
                };
                if after(n, &inc) {
                    stop.store(true, Ordering::SeqCst);
                }
            }
            self.deps.clock.pass();
        };
        let deadline = Deadline::arm(&stop);
        let out = crate::native_deploy::run_scaled(&self.spec, &self.deps, &stop, &observe, fast);
        deadline.check("each replica to become ready");
        stop.store(true, Ordering::SeqCst);
        w.join().unwrap();
        let summary = out.unwrap_or_else(|e| {
            panic!(
                "the scheduler did not run: {e}; replicas created: {}",
                self.watch.created.lock().unwrap().len()
            )
        });
        let mut lines = lines.into_inner().unwrap();
        lines.extend(summary);
        lines.extend(self.deps.reported.lock().unwrap().clone());
        Ran {
            replicas: replicas.into_inner().unwrap(),
            lines,
        }
    }

    fn fingerprint(&self, spec: &Spec) -> String {
        crate::native_deploy::wire_configs(spec).unwrap()[0]
            .fingerprint
            .clone()
    }
}

/// What one replica saw.
struct ReplicaRead {
    inc: IncarnationId,
    /// Its environment as its process resolves it, and as its create named it.
    env: BTreeMap<String, String>,
    created_env: BTreeMap<String, String>,
    /// What `ReplicaLease::read_secret` returned for the secret's scope.
    read: Result<Vec<u8>, String>,
}

struct Ran {
    replicas: Vec<ReplicaRead>,
    /// Every event line, reported line and summary line of the run.
    lines: Vec<String>,
}

/// Every place that holds `needle`: a create as the provider receives it, a replica's environment, a line the
/// scheduler printed, or a file under `root`.
fn holders(
    needle: &str,
    creates: &[ServiceSpec],
    envs: &[&BTreeMap<String, String>],
    lines: &[String],
    root: &Path,
) -> Vec<String> {
    let mut out = Vec::new();
    for (i, create) in creates.iter().enumerate() {
        if serde_json::to_string(create).unwrap().contains(needle) {
            out.push(format!("create {i}"));
        }
    }
    for (i, env) in envs.iter().enumerate() {
        if env
            .iter()
            .any(|(k, v)| k.contains(needle) || v.contains(needle))
        {
            out.push(format!("environment {i}"));
        }
    }
    for (i, line) in lines.iter().enumerate() {
        if line.contains(needle) {
            out.push(format!("line {i}"));
        }
    }
    for p in files_holding(root, needle.as_bytes()) {
        out.push(format!("file {}", p.display()));
    }
    out
}

#[test]
fn a_scaled_worker_leases_a_ccsd_secret_and_no_host_file_holds_it() {
    let ccsd = Ccsd::start(true);
    ccsd.store(V1);
    let h = Harness::new(&ccsd);
    let ran = h.run(|_, _| true);

    assert_eq!(ran.replicas.len(), 1);
    let replica = &ran.replicas[0];
    assert_eq!(replica.read.as_deref(), Ok(V1.as_bytes()));
    assert_eq!(replica.env[SCOPE_ENV], "secret/model-key");

    let creates = h.watch.created.lock().unwrap().clone();
    assert_eq!(creates.len(), 1, "{:?}", ran.lines);
    assert!(creates[0].files.is_empty(), "{:?}", creates[0].files);
    assert!(!ran.lines.is_empty());
    let envs = [&replica.env, &replica.created_env];
    assert_eq!(
        holders(V1, &creates, &envs, &ran.lines, &h.root.0),
        Vec::<String>::new()
    );
    // No host file holds it outside the runtime root either: CCSD's store, policy and log are encrypted or name it.
    assert_eq!(
        files_holding(&ccsd.dir.0, V1.as_bytes()),
        Vec::<PathBuf>::new()
    );

    // The scan finds a leak in each of the four places, so its empty answer above means something.
    let mut leaked_create = creates[0].clone();
    leaked_create.env.insert("LEAK".into(), V1.into());
    let leaked_env = BTreeMap::from([("LEAK".to_owned(), V1.to_owned())]);
    let leaked_file = h.root.0.join("leak");
    std::fs::write(&leaked_file, format!("before {V1} after")).unwrap();
    assert_eq!(
        holders(
            V1,
            &[leaked_create],
            &[&leaked_env],
            &[format!("render: {V1}")],
            &h.root.0
        ),
        [
            "create 0".to_owned(),
            "environment 0".to_owned(),
            "line 0".to_owned(),
            format!("file {}", leaked_file.display()),
        ]
    );
}

/// The same scheduler under a policy with no `release` rule: the wiring asks CCSD once, is refused, and no replica
/// starts.
#[test]
fn a_scaled_worker_leases_a_ccsd_secret_and_no_host_file_holds_it_defeat_run_without_the_release_rule(
) {
    let ccsd = Ccsd::start(false);
    ccsd.store(V1);
    let h = Harness::new(&ccsd);
    let stop = Arc::new(AtomicBool::new(false));
    let w = workers(
        Arc::clone(&h.stb.state),
        h.dbl.clone(),
        Arc::new(AtomicBool::new(false)),
        Arc::clone(&stop),
    );
    // Were the wiring to pass, a loop's passes ask the run to stop, so the assertions below fail by name.
    let passes = std::sync::atomic::AtomicUsize::new(0);
    let observe = |_: &str, _: &TickReport, _: &[OrphanFinding]| {
        passes.fetch_add(1, Ordering::SeqCst);
        let _ = std::fs::write(
            crate::native_deploy::stop_request(&h.spec),
            b"the wiring passed",
        );
        h.deps.clock.pass();
    };
    let report = scheduler_with(
        &h.spec,
        begin_run(&h.spec).unwrap(),
        &h.deps,
        &observe,
        fast,
    )
    .unwrap();
    stop.store(true, Ordering::SeqCst);
    w.join().unwrap();

    assert_eq!(report.code, 1, "{:?}", report.lines);
    assert!(
        report.lines.iter().any(|l| l.contains(
            "services.render.secrets.model-key: ccsd /carbonext/model-key: unauthorized peer"
        )),
        "{:?}",
        report.lines
    );
    assert!(
        !h.deps.ready.load(Ordering::SeqCst),
        "the wiring reached the ready line"
    );
    assert_eq!(passes.load(Ordering::SeqCst), 0, "a loop ran");
    assert!(h.watch.created.lock().unwrap().is_empty());
    assert!(h.dbl.running().is_empty(), "a replica started");
    assert!(report.lines.iter().all(|l| !l.contains(V1)));
}

#[test]
fn a_new_ccsd_version_reaches_the_next_replica_without_a_restart() {
    let ccsd = Ccsd::start(true);
    ccsd.store(V1);
    let h = Harness::new(&ccsd);
    let before = h.fingerprint(&h.spec);
    // One scheduler run. After the first replica read, CCSD gets a new version and the replica dies.
    let ran = h.run(|n, inc| {
        if n == 1 {
            ccsd.store(V2);
            h.dbl.crash(inc);
        }
        n == 2
    });
    assert_eq!(ran.replicas.len(), 2, "{:?}", ran.lines);
    assert_ne!(ran.replicas[0].inc, ran.replicas[1].inc);
    assert_eq!(ran.replicas[0].read.as_deref(), Ok(V1.as_bytes()));
    assert_eq!(ran.replicas[1].read.as_deref(), Ok(V2.as_bytes()));
    assert_eq!(h.fingerprint(&h.spec), before, "a new version moved it");

    // The fingerprint covers the path and the socket.
    let other_path = ccsd_spec(&h.root.0, "/carbonext/other-key", &ccsd.socket);
    assert_ne!(h.fingerprint(&other_path), before);
    let other_socket = ccsd_spec(&h.root.0, SECRET_PATH, &ccsd.dir.0.join("other.sock"));
    assert_ne!(h.fingerprint(&other_socket), before);
    // A host file whose contents spell the CCSD entry is another secret.
    let host = ccsd.dir.0.join("spelled");
    std::fs::write(
        &host,
        json!(["model-key", SECRET_PATH, ccsd.socket]).to_string(),
    )
    .unwrap();
    let file = scaled_spec(
        &h.root.0,
        &format!(
            "    scale: {{min: 1, max: 1}}\n    secrets: {{model-key: {}}}\n",
            host.display()
        ),
    );
    assert_ne!(h.fingerprint(&file), before);
}

/// A replica's start releases the secret again. When CCSD will not release it, the start fails with the refusal by
/// name and the replica gets no socket.
#[test]
fn a_replica_start_fails_by_name_when_ccsd_will_not_release_the_secret() {
    // Nothing is stored at the path.
    let ccsd = Ccsd::start(true);
    let h = Harness::new(&ccsd);
    let cfg = crate::native_deploy::wire_configs(&h.spec)
        .unwrap()
        .remove(0);
    let credentials = h.deps.credentials(&cfg).unwrap();
    let replica = Replica {
        id: "shop/render/1".into(),
        scope: Scope {
            deployment_id: DeploymentId::parse("shop").unwrap(),
            service_id: ServiceId::parse("render").unwrap(),
        },
        generation: Generation::new(1).unwrap(),
        epoch: 1,
        state: ReplicaState::Running,
        incarnation: None,
        memory_bytes: 0,
        pids: 0,
    };
    let inc = IncarnationId::parse("00000000-0000-4000-8000-000000000001").unwrap();
    assert_eq!(
        credentials.enroll(&replica, &inc),
        Err("services.render.secrets.model-key: ccsd /carbonext/model-key: unknown secret".into())
    );
    let served = h.deps.creds.lock().unwrap().clone().unwrap();
    assert!(!served.socket_for(&replica).unwrap().exists());
}

#[test]
fn a_ccsd_secret_on_an_unscaled_service_or_a_bad_ccsd_entry_is_refused_by_name() {
    const GOOD: &str = "{ccsd: /carbonext/model-key, ccsd_socket: /run/ccsd/core.sock}";
    // One native spec: a job `seed`, an unscaled service `api` and a scaled service `render`, each with `secrets`.
    let parse = |job: &str, api: &str, render: &str| {
        Spec::parse(&format!(
            "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop}}\nqueue_api: {{address: '127.0.0.1:1', server_name: localhost, tenant: tenant_a, ca_file: /srv/ca.pem, cert_file: /srv/c.pem, key_file: /srv/c.key, worker_ca_file: /srv/ca.pem, worker_ca_key_file: /srv/ca.key}}\nruntime: {{root: /srv/melt, cgroup: /sys/fs/cgroup/melt}}\njobs:\n  - {{name: seed, image: 'acme/app:1@sha256:{d}', entrypoint: [/seed], profile: native-service{job}}}\nservices:\n  - {{name: api, image: 'acme/app:1@sha256:{d}', entrypoint: [/api], profile: native-service, health: {{kind: tcp, port: 8080}}{api}}}\n  - {{name: render, image: 'acme/worker:1@sha256:{d}', entrypoint: [/worker], profile: native-worker, scale: {{max: 1}}{render}}}\n",
            d = "a".repeat(64)
        ))
    };
    let secrets = |entry: &str| format!(", secrets: {{model-key: {entry}}}");

    let ok = parse("", "", &secrets(GOOD)).expect("a scaled service may name a CCSD secret");
    assert_eq!(
        ok.services[1].secrets["model-key"],
        crate::deploy::SecretSource::Ccsd {
            path: "/carbonext/model-key".into(),
            socket: "/run/ccsd/core.sock".into(),
        }
    );

    let refusal = |job: &str, api: &str, render: &str| {
        parse(job, api, render).map(|_| ()).expect_err("refused")
    };
    assert_eq!(
        refusal("", &secrets(GOOD), ""),
        "services.api.secrets.model-key: a CCSD secret is served only to a scaled service"
    );
    assert_eq!(
        refusal(&secrets(GOOD), "", ""),
        "jobs.seed.secrets.model-key: a CCSD secret is served only to a scaled service"
    );
    for (entry, field) in [
        (
            "{ccsd: /carbonext/model-key, ccsd_socket: run/ccsd/core.sock}",
            "ccsd_socket must be the absolute path",
        ),
        (
            "{ccsd: carbonext/model-key, ccsd_socket: /run/ccsd/core.sock}",
            "ccsd must be a CCSD static secret path that starts with /",
        ),
        (
            "{ccsd: /carbonext/model-key, ccsd_socket: /run/ccsd/core.sock, mode: env}",
            "unknown field mode",
        ),
        ("{ccsd: /carbonext/model-key}", "ccsd_socket is required"),
        ("{ccsd_socket: /run/ccsd/core.sock}", "ccsd is required"),
    ] {
        let why = refusal("", "", &secrets(entry));
        assert!(
            why.starts_with(&format!("services.render.secrets.model-key: {field}")),
            "{entry}: {why}"
        );
    }
}

#[test]
fn a_plan_with_a_dead_ccsd_socket_exits_2_naming_the_secret() {
    let dir = tmp("mccsd-plan");
    let missing = dir.0.join("missing.sock");
    // A socket file nothing listens on, as a stopped daemon leaves it.
    let stale = dir.0.join("stale.sock");
    drop(UnixListener::bind(&stale).unwrap());
    for socket in [&missing, &stale] {
        let spec = ccsd_spec(&dir.0, SECRET_PATH, socket);
        let named = format!(
            "refused: services.render.secrets.model-key.ccsd_socket: no CCSD daemon accepts a connection at {}: ",
            socket.display()
        );
        for report in [
            crate::deploy::plan::plan(&spec).unwrap(),
            crate::deploy::deploy(&spec).unwrap(),
        ] {
            assert_eq!(report.code, 2, "{:?}", report.lines);
            assert!(
                report.lines.iter().any(|l| l.starts_with(&named)),
                "{:?}",
                report.lines
            );
        }
    }
    // A socket that accepts a connection is not refused, and the check sends nothing on it. The plan goes on to
    // the next step, the provider, which no process serves here.
    let live = dir.0.join("live.sock");
    let listener = UnixListener::bind(&live).unwrap();
    let spec = ccsd_spec(&dir.0, SECRET_PATH, &live);
    assert_eq!(
        crate::native_deploy::ccsd_secret_socket_refusals(&spec),
        Vec::<String>::new()
    );
    let mut sent = Vec::new();
    listener.accept().unwrap().0.read_to_end(&mut sent).unwrap();
    assert!(sent.is_empty(), "the check sent {} bytes", sent.len());
    let next = match crate::deploy::plan::plan(&spec) {
        Err(e) => e,
        Ok(report) => panic!("a plan with no provider ran: {:?}", report.lines),
    };
    assert!(
        next.starts_with("cannot reach the fastenv service at /srv/fastenv.sock")
            || next.starts_with("cannot read the job token /srv/fastenv.token"),
        "{next}"
    );
}
