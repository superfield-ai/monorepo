//! The environment release on the wire (feature `ccsd-env-release-wire-message`).
//!
//! ccsd ADR 0012, "Environment delivery", the lower-security opt-in: CCSD sets
//! a static secret as an environment variable in the authorized workload at
//! its activation. Brokers stay the default (owner decision, 6 November 2026).
//! These tests prove the wire half end to end: a caller sends
//! `WatcherSessionBindEnv` (type 72) to the real daemon, the daemon's watcher
//! reads the prepared record from fastenv itself, core releases the variable
//! under typed policy and audits it by name digest, and the daemon presents the
//! receipt and the variable to fastenv as one `ActivationReceiptEnv` (type 71)
//! in fastenv's `present_receipt` frame. fastenv sets the variable only at that
//! incarnation's barrier release.
//!
//! REAL: a `fastenv::wire_server::Server` in this process on a real journal,
//! serving its real Unix socket behind the real socket grant gate, with a job
//! that is a real process held at the real prepare barrier. The launcher is
//! the installed fastenv-ns named by `FASTENV_THROWAWAY_NS` (`NsHold`, the
//! production launcher) when its probe says `ok` and it lists `release-env`,
//! and otherwise `PlainHold`, a forked child running the same barrier code.
//! Each test prints which one ran. The ccsd daemon (`Daemon`) on its real Unix
//! socket with a real store, its watcher enrolled by `fastenv_watch::enroll`
//! from real files, exactly as `ccsd --fastenv` does.
//!
//! FIXTURE: fastenv's cgroup host is its fixture host, and the job lifecycle
//! requests (create, prepare, activate) go to the server in process. The
//! daemon runs in this process, because fastenv binds the watcher's token to
//! the process it was issued to. Advisory, development host, one UID for
//! every role.
//!
//! - `an_opted_in_workload_sees_its_variable_after_activation_and_never_before`
//! - `a_workload_without_the_opt_in_gets_no_release_and_sees_no_variable`
//! - `defeat_run_a_variable_released_before_the_barrier_fails_the_before_activation_check`
//!
//! The SCRAM verifier at activation (wire type 75, ADR 0013 step 10, feature
//! `ccsd-watcher-bind-releases-scram-verifier-at-activation`) rides the same
//! type 71 hand-off. The no-copy scan: after the release reached the job,
//! no file under the CCSD store or fastenv's state directory (`specs/`
//! included), no daemon log line, and neither fastenv's prepared record nor
//! its `attest` answer holds the verifier or the password.
//!
//! - `a_verifier_reaches_only_the_activation_environment_and_no_file_or_log_holds_it`
//! - `defeat_run_a_verifier_carried_in_the_spec_fails_the_specs_scan`

use std::collections::{BTreeMap, BTreeSet};

use fastenv::launcher::barrier::conformance::Defeat as HoldDefeat;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ccsd_core::audit::{Action as AuditAction, AuditRecord, OUTCOME_ALLOWED_WEAK_PATH};
use ccsd_core::binding::{ActivationReceipt, BindingIntent, LifecycleSource, ReceiptSigner};
use ccsd_core::daemon::{Config as DaemonConfig, Daemon, LogSink};
use ccsd_core::fastenv_source::FastenvSource;
use ccsd_core::fastenv_watch::{self, FastenvWatch, RENEW_PERIOD};
use ccsd_core::policy::{
    Action, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{secret_name_digest, system_clock, Config as RuntimeConfig, Runtime};
use ccsd_protocol::{read_frame, write_frame, EnvBinding, Frame, Message};
use fastenv::activation::{ActivationConfig, Enrollment as FastenvEnrollment};
use fastenv::backend::{Credentials, ImageRef, IncarnationId, Limits, NetworkSpec, ServiceSpec};
use fastenv::launcher::barrier::conformance::PlainHold;
use fastenv::launcher::barrier::{host_boot_id, HoldLauncher};
use fastenv::socket_grant::{Enrollment as GrantEnrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture};
use serde_json::{json, Value};

const STORE: [u8; 16] = [0x7e; 16];
const WATCHER: &str = "ccsd-watcher";
const AUDIENCE: &str = "fastenv-dom";
const DOMAIN: &str = "dom";
const ISSUER: [u8; 16] = [7; 16];
const JOBS: &str = "jobs";
/// The proxy session's own secret path and scope: the session every bind needs.
const SESSION_PATH: &str = "/app/db";
const SCOPE: &str = "connect";
const UPSTREAM: &str = "127.0.0.1:1";
/// The static secret CCSD sets in the variable.
const ENV_PATH: &str = "/melt/db-env/app_rw";
const VAR: &str = "MELT_DB_PASSWORD";
const SECRET: &[u8] = b"SYNTHETIC-DB-PASSWORD-wire-71-5be2c0-do-not-leak";
/// The Postgres provider's admin entry CCSD computes a verifier of.
const PG_PROVIDER: &str = "melt-pg";
const PG_PATH: &str = "/melt/db/postgres";
const PG_PASSWORD: &[u8] = b"SYNTHETIC-PG-ADMIN-PASSWORD-wire-75-0d9a41";
/// The variable the verifier is set in.
const VERIFIER_VAR: &str = "MELT_PG_ADMIN_VERIFIER";
/// What every SCRAM-SHA-256 verifier starts with.
const VERIFIER_PREFIX: &[u8] = b"SCRAM-SHA-256$";

fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012x}")
}

/// A private directory under `~/tmp`, never `/tmp`, with a short name: the
/// sockets inside must fit in 107 bytes.
fn private_dir(tag: &str) -> tempfile::TempDir {
    let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
    std::fs::create_dir_all(&base).unwrap();
    let d = tempfile::Builder::new()
        .prefix(&format!("erw-{tag}-"))
        .tempdir_in(&base)
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn private_write(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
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

// ---- the launcher ---------------------------------------------------------------

/// The installed fastenv-ns at `FASTENV_THROWAWAY_NS`, when its probe says
/// `ok` and it lists `release-env`.
fn throwaway_ns(job: &Path, scratch: &Path) -> Option<fastenv::launcher::ns_hold::NsHold> {
    let path = PathBuf::from(std::env::var_os("FASTENV_THROWAWAY_NS")?);
    let said = std::process::Command::new(&path)
        .arg("probe")
        .env_clear()
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    if said != "ok" {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "FASTENV_THROWAWAY_NS {}: probe said {said:?}",
                path.display()
            ),
        );
        return None;
    }
    let mut ns = fastenv::launcher::ns_hold::NsHold::observe(
        &path,
        job.to_path_buf(),
        scratch.to_path_buf(),
    );
    if !ns.delivers_release_env() {
        fastenv::conformance::record_skip(
            env!("CARGO_CRATE_NAME"),
            &format!(
                "FASTENV_THROWAWAY_NS {}: does not list release-env",
                path.display()
            ),
        );
        return None;
    }
    ns.host_binds = ["/usr", "/bin", "/lib", "/lib64"]
        .iter()
        .filter(|p| Path::new(p).exists())
        .map(|p| fastenv::ns::Bind {
            source: PathBuf::from(p),
            target: PathBuf::from(p),
            read_only: true,
        })
        .collect();
    Some(ns)
}

// ---- fastenv, in process ----------------------------------------------------------

struct Fastenv {
    root: tempfile::TempDir,
    server: Arc<wire_server::Server>,
    sock: PathBuf,
    token: String,
    enrollment: PathBuf,
    /// The host directory the probe writes to.
    job: PathBuf,
    /// The same directory as the job sees it.
    inside: PathBuf,
    launcher: String,
}

/// A fastenv server with CCSD's receipt key enrolled and the watcher's token
/// issued to this process. `ns` asks for the throwaway fastenv-ns.
/// Which launcher holds the job.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Launch {
    /// The throwaway fastenv-ns when usable, else `PlainHold`.
    Ns,
    /// The defeat run: `PlainHold` that releases its barrier at once, before
    /// any receipt or variable.
    ReleaseBeforeBarrier,
}

fn fastenv(tag: &str, launch: Launch) -> Fastenv {
    let root = private_dir(&format!("fe-{tag}"));
    let signer = ReceiptSigner::generate().unwrap();
    let key_file = root.path().join("receipt.key");
    private_write(&key_file, &signer.to_key_text());

    let host = fixture::Host::new(&root.path().join("host")).unwrap();
    let job = root.path().join("job");
    let scratch = root.path().join("scratch");
    std::fs::create_dir_all(&job).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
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
            issuer_id: ISSUER,
            key_epoch: 3,
            audience: AUDIENCE.into(),
            domain: DOMAIN.into(),
            public_key: signer.public_key(),
        },
        policy_epoch: 1,
        slots: vec![],
        resources: Default::default(),
        prepare_ttl_ms: 600_000,
    });
    let (launcher, inside): (Arc<dyn HoldLauncher>, PathBuf) = match (launch == Launch::Ns)
        .then(|| throwaway_ns(&job, &scratch))
        .flatten()
    {
        Some(n) => (Arc::new(n), PathBuf::from("/workspace")),
        None => (
            Arc::new(PlainHold {
                dir: job.clone(),
                defeat: (launch == Launch::ReleaseBeforeBarrier)
                    .then_some(HoldDefeat::ReleaseBeforeAuthorization),
            }),
            job.clone(),
        ),
    };
    let launcher_name = launcher.name();
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe())).unwrap();

    let pid = std::process::id();
    let seen = fastenv::recovery::observe_proc(Path::new("/proc"), pid)
        .unwrap()
        .unwrap();
    let peer = Peer {
        uid: me(),
        pid,
        start_time: seen.start_time,
        cgroup: seen.cgroup,
    };
    server
        .authority()
        .enroll(GrantEnrollment::controller(WATCHER, &peer, &boot))
        .unwrap();
    let grant = Grant {
        ops: ["attest", "attest_snapshot", "present_receipt"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        ..Default::default()
    };
    let token = server
        .authority()
        .issue_root(WATCHER, "job-ccsd-watcher", grant, None, None)
        .expect("issue the watcher's token")
        .token
        .expose()
        .to_owned();
    let token_file = root.path().join("fastenv.token");
    private_write(&token_file, &format!("{token}\n"));

    let sock = root.path().join("fe.sock");
    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });

    let enrollment = root.path().join("fastenv.json");
    std::fs::write(
        &enrollment,
        json!({
            "socket": sock,
            "peer_uid": me(),
            "token_file": token_file,
            "receipt_key_file": key_file,
            "domain": DOMAIN,
            "audience": AUDIENCE,
            "issuer_id": hex(&ISSUER),
            "key_epoch": 3,
        })
        .to_string(),
    )
    .unwrap();
    println!("launcher: {launcher_name}");
    Fastenv {
        root,
        server,
        sock,
        token,
        enrollment,
        job,
        inside,
        launcher: launcher_name,
    }
}

impl Fastenv {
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
        if body["op"] == json!("create") {
            req.as_object_mut().unwrap().remove("expected_generation");
        }
        self.server.answer(JOBS, &req)
    }

    /// Creates and prepares one `ccsd-proxy` service whose entrypoint records
    /// `$MELT_DB_PASSWORD` the moment it runs.
    fn prepare(&self, service: &str, base: u64) -> IncarnationId {
        self.prepare_with(service, base, VAR, BTreeMap::new(), "")
    }

    /// As [`Self::prepare`], recording `$var`, with `env` in the spec and
    /// `word` as a quoted no-op word in its command line.
    fn prepare_with(
        &self,
        service: &str,
        base: u64,
        var: &str,
        env: BTreeMap<String, String>,
        word: &str,
    ) -> IncarnationId {
        let spec = ServiceSpec {
            image: ImageRef {
                repository: "acme/render".into(),
                digest: format!("sha256:{}", "c".repeat(64)),
            },
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!(
                    ": '{word}'; printf '%s' \"${{{var}-<none>}}\" > {dir}/env-{service}.tmp; \
                     mv {dir}/env-{service}.tmp {dir}/env-{service}; exec sleep 300",
                    dir = self.inside.display()
                ),
            ],
            env,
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
            credentials: Credentials {
                mode: "ccsd-proxy".into(),
            },
            volumes: vec![],
            files: vec![],
            readiness: None,
            incarnation_env: None,
            image_user: None,
        };
        let r = self.call(service, base, None, json!({"op": "create", "spec": spec}));
        assert_eq!(r["ok"], json!(true), "create: {r}");
        let r = self.call(service, base + 1, None, json!({"op": "prepare"}));
        assert_eq!(r["ok"], json!(true), "prepare: {r}");
        IncarnationId::parse(r["result"]["result"]["incarnation"].as_str().unwrap()).unwrap()
    }

    /// Stops the job of `inc`, so no test leaves a process behind.
    fn stop(&self, service: &str, n: u64, inc: &IncarnationId) {
        let _ = self.call(
            service,
            n,
            Some(inc.as_str()),
            json!({"op": "stop", "grace_secs": 1}),
        );
    }

    fn activate(&self, service: &str, n: u64, inc: &IncarnationId) -> Value {
        self.call(service, n, Some(inc.as_str()), json!({"op": "activate"}))
    }

    /// What the probe recorded, without waiting.
    fn seen_now(&self, service: &str) -> Option<Vec<u8>> {
        std::fs::read(self.job.join(format!("env-{service}"))).ok()
    }

    /// What the probe recorded, once it ran.
    fn seen(&self, service: &str) -> Option<Vec<u8>> {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            if let Some(b) = self.seen_now(service) {
                return Some(b);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// The held job's pid and its ancestors up to, not including, this
    /// process: every environment the job's own comes from.
    fn held_chain(&self, inc: &IncarnationId) -> Vec<u32> {
        let mut pid = self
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

    /// The check before activation: the entrypoint has not run, and no
    /// environment in the held chain the host can read holds the value.
    fn nothing_has_the_value_before_activation(
        &self,
        service: &str,
        inc: &IncarnationId,
    ) -> Result<(), String> {
        self.nothing_has_before_activation(service, inc, SECRET)
    }

    /// As [`Self::nothing_has_the_value_before_activation`], for `value`.
    fn nothing_has_before_activation(
        &self,
        service: &str,
        inc: &IncarnationId,
        value: &[u8],
    ) -> Result<(), String> {
        std::thread::sleep(Duration::from_millis(200));
        if self.seen_now(service).is_some() {
            return Err("code ran before activation".into());
        }
        let chain = self.held_chain(inc);
        if chain.is_empty() {
            return Err("no held process".into());
        }
        for pid in chain {
            let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
            if contains(&environ, value) {
                return Err(format!(
                    "held process {pid} had the value before its release"
                ));
            }
        }
        Ok(())
    }
}

// ---- the daemon, in process -------------------------------------------------------

struct Core {
    store: tempfile::TempDir,
    _sock_dir: tempfile::TempDir,
    socket: PathBuf,
    watch: Arc<FastenvWatch>,
    tokio: Option<tokio::runtime::Runtime>,
    /// Every line the daemon logged.
    lines: Arc<Mutex<Vec<String>>>,
}

impl Drop for Core {
    fn drop(&mut self) {
        self.watch.stop_renewal();
        if let Some(t) = self.tokio.take() {
            t.shutdown_background();
        }
    }
}

/// A store whose policy lets this UID hold a proxy session and, with
/// `opt_in`, names the `Environment` delivery mode for the static secret at
/// [`ENV_PATH`]. The daemon serves it with fastenv enrolled from its file, as
/// `ccsd --fastenv FILE` does.
fn core(tag: &str, fe: &Fastenv, opt_in: bool) -> Core {
    let mut extra = Vec::new();
    // The opt-in names the mode explicitly. Without it no release rule exists.
    if opt_in {
        extra.push(Rule {
            id: "app-env".into(),
            kind: RuleKind::Allow,
            selectors: Selectors {
                actions: BTreeSet::from([Action::Release]),
                uids: BTreeSet::from([me()]),
                paths: BTreeSet::from([ENV_PATH.to_string()]),
                tiers: BTreeSet::from([0]),
            },
            constraints: Constraints {
                delivery_modes: Some(BTreeSet::from([DeliveryMode::Environment])),
                ..Default::default()
            },
        });
    }
    core_with(tag, fe, extra)
}

/// The two rules a SCRAM verifier at activation needs (ADR 0013 step 10):
/// session prepare's `Authorize` for the admin entry's exact path and tier,
/// which grants no release, and the `Release` rule naming `scram-verifier`.
fn verifier_rules() -> Vec<Rule> {
    let selectors = |action| Selectors {
        actions: BTreeSet::from([action]),
        uids: BTreeSet::from([me()]),
        paths: BTreeSet::from([PG_PATH.to_string()]),
        tiers: BTreeSet::from([1]),
    };
    vec![
        Rule {
            id: "pg-session".into(),
            kind: RuleKind::Allow,
            selectors: selectors(Action::Authorize),
            constraints: Constraints {
                max_local_lifetime_secs: Some(60),
                delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
                ..Default::default()
            },
        },
        Rule {
            id: "pg-boot".into(),
            kind: RuleKind::Allow,
            selectors: selectors(Action::Release),
            constraints: Constraints {
                delivery_modes: Some(BTreeSet::from([DeliveryMode::ScramVerifier])),
                ..Default::default()
            },
        },
    ]
}

/// As [`core`], with `extra` rules after the proxy session's rule. The store
/// also holds the Postgres provider's admin entry at [`PG_PATH`] for this
/// UID, and the daemon serves type 75 too.
fn core_with(tag: &str, fe: &Fastenv, extra: Vec<Rule>) -> Core {
    let store = private_dir(&format!("st-{tag}"));
    let sock_dir = private_dir(&format!("so-{tag}"));
    let mut cfg = RuntimeConfig::new(store.path(), STORE);
    cfg.admins = BTreeSet::from([me()]);
    cfg.pg_providers = BTreeSet::from([PG_PROVIDER.to_string()]);
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    let mut rules = vec![Rule {
        id: "app-session".into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([Action::Authorize]),
            uids: BTreeSet::from([me()]),
            paths: BTreeSet::from(["/app/**".to_string()]),
            tiers: BTreeSet::from([1]),
        },
        constraints: Constraints {
            max_local_lifetime_secs: Some(60),
            scopes: Some(BTreeSet::from([SCOPE.to_string()])),
            destinations: Some(BTreeSet::from([UPSTREAM.to_string()])),
            delivery_modes: Some(BTreeSet::from([DeliveryMode::CcsdProxy])),
            ..Default::default()
        },
    }];
    rules.extend(extra);
    let policy = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules,
        sources: Default::default(),
    };
    rt.apply_policy(me(), &policy.encode()).unwrap();
    rt.init_vault(me()).unwrap();
    rt.store_static_secret(
        me(),
        me(),
        ENV_PATH,
        zeroize::Zeroizing::new(SECRET.to_vec()),
    )
    .unwrap();
    rt.import_secret(
        me(),
        me(),
        PG_PATH,
        1,
        PG_PROVIDER,
        zeroize::Zeroizing::new(PG_PASSWORD.to_vec()),
    )
    .unwrap();
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink: LogSink = {
        let lines = Arc::clone(&lines);
        Arc::new(move |args| lines.lock().unwrap().push(args.to_string()))
    };

    let socket = sock_dir.path().join("core.sock");
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let daemon = {
        let _g = tokio.enter();
        Daemon::bind(DaemonConfig {
            socket_path: socket.clone(),
            allowed_uids: BTreeSet::from([me()]),
            frame_deadline: Duration::from_secs(5),
        })
        .unwrap()
    }
    .with_runtime(Arc::clone(&rt))
    .with_log_sink(sink);
    let enrolled = fastenv_watch::enroll(&fe.enrollment, system_clock()).expect("enroll");
    let watch = Arc::new(enrolled.start(Arc::clone(&rt), RENEW_PERIOD).unwrap());
    let (w1, w2, w3) = (Arc::clone(&watch), Arc::clone(&watch), Arc::clone(&watch));
    let daemon = daemon
        .with_watcher(Arc::new(move |rt: &Runtime, i: &BindingIntent| {
            w1.bind(rt, i)
        }))
        .with_env_watcher(Arc::new(
            move |rt: &Runtime, i: &BindingIntent, env: &[(String, String)]| {
                w2.bind_with_env(rt, i, env)
            },
        ))
        .with_verifier_watcher(Arc::new(
            move |rt: &Runtime, i: &BindingIntent, variable: &str, path: &str| {
                w3.bind_with_verifier(rt, i, variable, path)
            },
        ));
    tokio.spawn(daemon.run());
    Core {
        store,
        _sock_dir: sock_dir,
        socket,
        watch,
        tokio: Some(tokio),
        lines,
    }
}

impl Core {
    fn call(&self, message: Message) -> Message {
        let mut s = UnixStream::connect(&self.socket).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(300))).unwrap();
        let mut request_id = [0u8; 16];
        getrandom::fill(&mut request_id).unwrap();
        write_frame(
            &mut s,
            &Frame {
                request_id,
                message,
            },
        )
        .unwrap();
        read_frame(&mut s).unwrap().message
    }

    /// The workload principal prepares its session for the incarnation
    /// fastenv prepared, over the wire.
    fn prepare(&self, rec: &fastenv::activation::PreparedRecord) -> [u8; 16] {
        match self.call(Message::SessionPrepare {
            service_id: rec.service_id,
            incarnation_id: rec.incarnation_id,
            nonce: rec.nonce,
            digest: rec.digest,
            job_deadline: None,
            path: SESSION_PATH.into(),
            tier: 1,
            assurance: 0,
            local_lifetime_secs: 60,
            upstream_lifetime_secs: None,
            scopes: vec![SCOPE.into()],
            destination: Some(UPSTREAM.into()),
            delivery_mode: DeliveryMode::CcsdProxy as u8,
        }) {
            Message::SessionPrepared { session_id } => session_id,
            other => panic!("prepare: {other:?}"),
        }
    }

    /// `WatcherSessionBindEnv` (type 72) for `rec`, asking for [`VAR`] from
    /// [`ENV_PATH`].
    fn bind_env(&self, session: [u8; 16], rec: &fastenv::activation::PreparedRecord) -> Message {
        self.call(Message::WatcherSessionBindEnv {
            session_id: session,
            domain: rec.domain.clone(),
            deployment: rec.deployment.clone(),
            service_id: rec.service_id,
            generation: rec.generation,
            incarnation_id: rec.incarnation_id,
            digest: rec.digest,
            nonce: rec.nonce,
            env: vec![EnvBinding {
                name: VAR.into(),
                path: ENV_PATH.into(),
            }],
        })
    }

    /// The admin's session for `rec`, prepared over the wire as melt-cred's
    /// `session_prepare` sends it: `Authorize` on [`PG_PATH`] at its tier.
    fn prepare_pg(&self, rec: &fastenv::activation::PreparedRecord) -> [u8; 16] {
        match self.call(Message::SessionPrepare {
            service_id: rec.service_id,
            incarnation_id: rec.incarnation_id,
            nonce: rec.nonce,
            digest: rec.digest,
            job_deadline: None,
            path: PG_PATH.into(),
            tier: 1,
            assurance: 0,
            local_lifetime_secs: 60,
            upstream_lifetime_secs: None,
            scopes: vec![],
            destination: None,
            delivery_mode: DeliveryMode::CcsdProxy as u8,
        }) {
            Message::SessionPrepared { session_id } => session_id,
            other => panic!("prepare: {other:?}"),
        }
    }

    /// `WatcherSessionBindScramVerifier` (type 75) for `rec`, asking for a
    /// verifier of [`PG_PATH`] in [`VERIFIER_VAR`].
    fn bind_verifier(
        &self,
        session: [u8; 16],
        rec: &fastenv::activation::PreparedRecord,
    ) -> Message {
        self.call(Message::WatcherSessionBindScramVerifier {
            session_id: session,
            domain: rec.domain.clone(),
            deployment: rec.deployment.clone(),
            service_id: rec.service_id,
            generation: rec.generation,
            incarnation_id: rec.incarnation_id,
            digest: rec.digest,
            nonce: rec.nonce,
            variable: VERIFIER_VAR.into(),
            path: PG_PATH.into(),
        })
    }

    /// `WatcherSessionBind` (type 67) for `rec`: the receipt alone.
    fn bind(&self, session: [u8; 16], rec: &fastenv::activation::PreparedRecord) -> Message {
        self.call(Message::WatcherSessionBind {
            session_id: session,
            domain: rec.domain.clone(),
            deployment: rec.deployment.clone(),
            service_id: rec.service_id,
            generation: rec.generation,
            incarnation_id: rec.incarnation_id,
            digest: rec.digest,
            nonce: rec.nonce,
        })
    }

    fn releases(&self) -> Vec<AuditRecord> {
        let mut out = Vec::new();
        ccsd_core::journal::replay_readonly(&self.store.path().join("journal.log"), |_, a| {
            if let Some(sa) = a {
                out.push(AuditRecord::decode(&sa.bytes).unwrap());
            }
            Ok(())
        })
        .unwrap();
        out.into_iter()
            .filter(|r| r.action == AuditAction::SecretRelease as u8)
            .collect()
    }
}

/// fastenv prepares `service`, and the workload's session is prepared in core.
fn prepared(
    fe: &Fastenv,
    c: &Core,
    service: &str,
    base: u64,
) -> (IncarnationId, fastenv::activation::PreparedRecord, [u8; 16]) {
    let inc = fe.prepare(service, base);
    let rec = fe
        .server
        .prepared_activation(&inc)
        .expect("a prepared record");
    let session = c.prepare(&rec);
    (inc, rec, session)
}

// ---- tests ------------------------------------------------------------------------

#[test]
fn an_opted_in_workload_sees_its_variable_after_activation_and_never_before() {
    let fe = fastenv("in", Launch::Ns);
    let c = core("in", &fe, true);
    let (inc, rec, session) = prepared(&fe, &c, "db-app", 10);

    // Type 72: the daemon binds, releases and presents type 71 to fastenv
    // itself. The caller gets `ControlOk`, never the value.
    let reply = c.bind_env(session, &rec);
    assert_eq!(reply, Message::ControlOk, "bind with environment");
    assert!(!contains(format!("{reply:?}").as_bytes(), SECRET));

    // Presented, held, and not yet released: nothing has the value.
    fe.nothing_has_the_value_before_activation("db-app", &inc)
        .unwrap();

    let a = fe.activate("db-app", 20, &inc);
    assert_eq!(a["ok"], json!(true), "activate: {a}");
    assert_eq!(a["result"]["state"], json!("succeeded"), "{a}");
    assert_eq!(fe.seen("db-app").as_deref(), Some(SECRET));
    // The activate result names the variable and its lower security, never
    // the value.
    let rec_env = &a["result"]["result"]["release_env"];
    assert_eq!(rec_env["names"], json!([VAR]), "{a}");
    assert_eq!(rec_env["security"], json!("lower"), "{a}");
    assert!(!contains(a.to_string().as_bytes(), SECRET));

    // Audited by name digest only: one weak-path release for this session.
    let ok: Vec<_> = c
        .releases()
        .into_iter()
        .filter(|r| r.outcome == OUTCOME_ALLOWED_WEAK_PATH)
        .collect();
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0].detail, secret_name_digest(ENV_PATH));
    assert_eq!(ok[0].session_id, session);
    assert!(!contains(&ok[0].encode(), SECRET));
    // No file either side wrote holds the value.
    for dir in [c.store.path(), &fe.root.path().join("state")] {
        for f in files_under(dir) {
            assert!(
                !contains(&std::fs::read(&f).unwrap_or_default(), SECRET),
                "{} holds the value",
                f.display()
            );
        }
    }
    fe.stop("db-app", 21, &inc);
    println!("ran: type 72 to type 71 under {}", fe.launcher);
}

#[test]
fn a_workload_without_the_opt_in_gets_no_release_and_sees_no_variable() {
    let fe = fastenv("out", Launch::Ns);
    let c = core("out", &fe, false);

    // Asking for the variable without a rule that names the mode is refused
    // by core's policy, and nothing is presented: the job cannot activate.
    let (inc, rec, session) = prepared(&fe, &c, "db-app", 10);
    match c.bind_env(session, &rec) {
        Message::RuntimeRefused { code, reason } => {
            assert_eq!(code, 4, "{reason}");
            assert!(reason.contains("NoApplicableAllow"), "{reason}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    let a = fe.activate("db-app", 20, &inc);
    assert_eq!(a["ok"], json!(false), "{a}");
    assert!(a.to_string().contains("activation-receipt-required"), "{a}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(fe.seen_now("db-app").is_none(), "the job ran");
    // The refusal is audited by the same name digest.
    assert!(c.releases().iter().all(
        |r| r.detail == secret_name_digest(ENV_PATH) && r.outcome != OUTCOME_ALLOWED_WEAK_PATH
    ));

    // A workload bound with the receipt alone (type 67) runs and sees none.
    let (inc, rec, session) = prepared(&fe, &c, "plain-app", 30);
    let receipt = match c.bind(session, &rec) {
        Message::ActivationReceipt(w) => ActivationReceipt::from_wire(&w),
        other => panic!("watcher bind: {other:?}"),
    };
    FastenvSource::new(fe.sock.clone(), fe.token.clone(), system_clock())
        .present_receipt(&receipt)
        .expect("present the receipt");
    let a = fe.activate("plain-app", 40, &inc);
    assert_eq!(a["ok"], json!(true), "{a}");
    assert_eq!(fe.seen("plain-app").as_deref(), Some(&b"<none>"[..]));
    assert!(a["result"]["result"].get("release_env").is_none(), "{a}");
    fe.stop("plain-app", 41, &inc);
    println!("ran: no opt-in under {}", fe.launcher);
}

#[test]
fn defeat_run_a_variable_released_before_the_barrier_fails_the_before_activation_check() {
    // The launcher releases the job at once, before the barrier is released
    // by an activation. The same check the opted-in test passes must fail.
    let fe = fastenv("early", Launch::ReleaseBeforeBarrier);
    let c = core("early", &fe, true);
    let (inc, rec, session) = prepared(&fe, &c, "db-app", 10);
    assert_eq!(c.bind_env(session, &rec), Message::ControlOk);
    let caught = fe.nothing_has_the_value_before_activation("db-app", &inc);
    assert!(
        caught
            .as_ref()
            .is_err_and(|e| e.contains("before activation")),
        "the defeat must be caught: {caught:?}"
    );
    fe.stop("db-app", 20, &inc);
}

// ---- the SCRAM verifier at activation (type 75) ---------------------------------

/// The no-copy scan: every file under the CCSD store and fastenv's state
/// directory (its `specs/` included), and every daemon log line, for each of
/// `needles`. The job's own directory is not scanned: the probe there records
/// what the workload saw. Names every holder it finds.
fn no_copy_scan(fe: &Fastenv, c: &Core, needles: &[&[u8]]) -> Result<(), String> {
    let mut found = Vec::new();
    for dir in [c.store.path(), &fe.root.path().join("state")] {
        for f in files_under(dir) {
            let bytes = std::fs::read(&f).unwrap_or_default();
            if needles.iter().any(|n| contains(&bytes, n)) {
                found.push(f.display().to_string());
            }
        }
    }
    for l in c.lines.lock().unwrap().iter() {
        if needles.iter().any(|n| contains(l.as_bytes(), n)) {
            found.push(format!("log line {l:?}"));
        }
    }
    if found.is_empty() {
        Ok(())
    } else {
        Err(format!("held by {found:?}"))
    }
}

/// The spec files fastenv wrote.
fn spec_files(fe: &Fastenv) -> Vec<PathBuf> {
    files_under(&fe.root.path().join("state").join("specs"))
}

#[test]
fn a_verifier_reaches_only_the_activation_environment_and_no_file_or_log_holds_it() {
    let fe = fastenv("sv", Launch::Ns);
    let c = core_with("sv", &fe, verifier_rules());
    let inc = fe.prepare_with("pg-init", 10, VERIFIER_VAR, BTreeMap::new(), "");
    let rec = fe
        .server
        .prepared_activation(&inc)
        .expect("a prepared record");
    let session = c.prepare_pg(&rec);

    // Type 75: the daemon binds, releases the verifier and presents type 71
    // to fastenv itself. The caller gets `ControlOk`, never the verifier.
    let reply = c.bind_verifier(session, &rec);
    assert_eq!(reply, Message::ControlOk, "bind with a verifier");
    assert!(!contains(format!("{reply:?}").as_bytes(), VERIFIER_PREFIX));

    // Presented and held: the job has not run, no held environment has it,
    // and neither fastenv's prepared record nor its attest answer holds it.
    fe.nothing_has_before_activation("pg-init", &inc, VERIFIER_PREFIX)
        .unwrap();
    let held = fe.server.prepared_activation(&inc).expect("still prepared");
    assert!(!contains(format!("{held:?}").as_bytes(), VERIFIER_PREFIX));
    let attested = FastenvSource::new(fe.sock.clone(), fe.token.clone(), system_clock())
        .attest(&rec.incarnation_id)
        .expect("attest");
    assert!(!contains(
        format!("{attested:?}").as_bytes(),
        VERIFIER_PREFIX
    ));

    let a = fe.activate("pg-init", 20, &inc);
    assert_eq!(a["ok"], json!(true), "activate: {a}");
    let verifier = fe.seen("pg-init").expect("the job ran");
    assert!(verifier.starts_with(b"SCRAM-SHA-256$4096:"), "{verifier:?}");
    assert!(!contains(&verifier, PG_PASSWORD));
    // The activate result names the variable, never the value.
    let rec_env = &a["result"]["result"]["release_env"];
    assert_eq!(rec_env["names"], json!([VERIFIER_VAR]), "{a}");
    assert!(!contains(a.to_string().as_bytes(), VERIFIER_PREFIX));

    // Audited by name digest only, against this session.
    let mut audits = Vec::new();
    ccsd_core::journal::replay_readonly(&c.store.path().join("journal.log"), |_, x| {
        if let Some(sa) = x {
            audits.push(AuditRecord::decode(&sa.bytes).unwrap());
        }
        Ok(())
    })
    .unwrap();
    let ok: Vec<_> = audits
        .iter()
        .filter(|r| r.action == AuditAction::ScramVerifierRelease as u8)
        .collect();
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0].detail, secret_name_digest(PG_PATH));
    assert_eq!(ok[0].session_id, session);

    // The no-copy scan: fastenv did write its spec, and no file or log line
    // holds the verifier or the password.
    assert!(!spec_files(&fe).is_empty(), "fastenv wrote no spec");
    let stored_key = verifier.split(|b| *b == b'$').nth(2).unwrap().to_vec();
    no_copy_scan(&fe, &c, &[&stored_key, VERIFIER_PREFIX, PG_PASSWORD]).unwrap();
    fe.stop("pg-init", 21, &inc);
    println!("ran: type 75 to type 71 under {}", fe.launcher);
}

#[test]
fn defeat_run_a_verifier_carried_in_the_spec_fails_the_specs_scan() {
    // What the type 75 hand-off avoids: a caller that fetched the verifier
    // (type 68) and put it in the service's own spec, as a native provider
    // without type 75 would have to. The same scan the test above passes
    // must find it in fastenv's specs/.
    let fe = fastenv("svd", Launch::Ns);
    let c = core_with("svd", &fe, verifier_rules());
    let verifier = match c.call(Message::ScramVerifierRelease {
        path: PG_PATH.into(),
    }) {
        Message::ScramVerifierReleased { verifier, .. } => {
            String::from_utf8(verifier.expose().to_vec()).unwrap()
        }
        other => panic!("type 68: {other:?}"),
    };
    // The spec's env when the launcher delivers one (the throwaway
    // fastenv-ns); `PlainHold` refuses a spec env at create, so there the
    // verifier rides in the spec's command line, the other spec field a
    // caller could carry it in.
    let inc = if fe.launcher == "plain-hold" {
        println!("defeat: the verifier in the spec's command line");
        fe.prepare_with("pg-init", 10, VERIFIER_VAR, BTreeMap::new(), &verifier)
    } else {
        println!("defeat: the verifier in the spec's env");
        fe.prepare_with(
            "pg-init",
            10,
            VERIFIER_VAR,
            BTreeMap::from([(VERIFIER_VAR.to_string(), verifier.clone())]),
            "",
        )
    };
    let stored_key = verifier.split('$').nth(2).unwrap().as_bytes().to_vec();
    let caught = no_copy_scan(&fe, &c, &[&stored_key, VERIFIER_PREFIX, PG_PASSWORD]);
    assert!(
        caught.as_ref().is_err_and(|e| e.contains("specs")),
        "the defeat must be caught in specs/: {caught:?}"
    );
    fe.stop("pg-init", 20, &inc);
}
