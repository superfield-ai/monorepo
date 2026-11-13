//! `melt deploy` accepts the lower-security environment opt-in on the native provider (feature
//! `melt-deploy-accepts-env-opt-in`, `docs/design/deploy.md`, "Database passwords").
//!
//! The mapping tests read the spec only. The deploy tests run `deploy` itself, in this process, against:
//!
//! - REAL: a `fastenv::wire_server::Server` on a real journal, serving its real Unix socket behind the real socket
//!   grant gate, with CCSD's receipt key enrolled. The launcher is the installed fastenv-ns named by
//!   `FASTENV_THROWAWAY_NS` (`NsHold`, the production launcher), which must list `barrier`, `relay` and
//!   `release-env`: the spec's `MELT_DB_*` settings reach the job only through a launcher that delivers a job
//!   environment, and the readiness probe only through the relay. With `FASTENV_THROWAWAY_NS` unset each deploy test
//!   prints `not run:` with the reason and returns, as fastenv's `grant_host_*` tests do, and `ci/not-run-in-ci.tsv`
//!   names it. With it set to a launcher that cannot serve, the test fails by name. The
//!   ccsd daemon (`Daemon`) on its real Unix socket with a real store, its watcher enrolled by
//!   `fastenv_watch::enroll` from real files, exactly as `ccsd --fastenv` does. `melt deploy` talks to both
//!   through its own clients, as the binary does.
//! - FIXTURE: fastenv's cgroup host is its fixture host. Everything runs in this process, because fastenv binds a
//!   token to the process it was issued to: the deploy and CCSD's watcher are two principals of one process, and
//!   one UID is administrator, deployer and workload. Advisory, development host.
//!
//! The check before activation runs at the one moment between the bind and the activate (`before_activate`'s
//! test hook): the job's entrypoint has not run, and no environment in the held process chain holds the value.
//!
//! - `an_opted_in_workload_in_a_development_profile_sees_its_variable_only_after_activation`
//! - `a_production_profile_is_refused_by_name_and_the_held_job_never_runs`
//! - `defeat_run_a_release_sent_before_prepare_fails_the_before_activation_check`
//! - the legacy launcher's refusal by name: `deploy.rs`,
//!   `the_lower_security_opt_in_is_named_in_the_spec_and_refused_before_any_change_with_the_reason`

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ccsd_core::binding::BindFault;
use ccsd_core::binding::ReceiptSigner;
use ccsd_core::daemon::{Config as DaemonConfig, Daemon};
use ccsd_core::fastenv_watch::{self, FastenvWatch, RENEW_PERIOD};
use ccsd_core::policy::{
    Action as PolicyAction, Constraints, DeliveryMode, Mode, Policy, Rule, RuleKind, Selectors,
};
use ccsd_core::runtime::{system_clock, Config as RuntimeConfig, Refusal, Runtime};
use fastenv::activation::{ActivationConfig, Enrollment as FastenvEnrollment};
use fastenv::launcher::barrier::{host_boot_id, HoldLauncher};
use fastenv::socket_grant::{Enrollment as GrantEnrollment, Grant, Peer};
use fastenv::wire_server::{self, fixture};
use serde_json::json;

use super::*;

/// The check run before activation, given the workload and its prepared incarnation.
pub(super) type Check = Box<dyn Fn(&str, &IncarnationId) -> Result<(), String>>;
/// What each check found, by workload.
pub(super) type Checked = Vec<(String, Result<(), String>)>;

thread_local! {
    /// DEFEAT (test build only): the pair `map_as` puts in the spec's environment at create, before prepare.
    pub(super) static RELEASE_BEFORE_PREPARE: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
    /// The check `before_activate` runs between the bind and the activate, and what it found.
    pub(super) static CHECK: RefCell<Option<Check>> =
        const { RefCell::new(None) };
    pub(super) static CHECKED: RefCell<Checked> = const { RefCell::new(Vec::new()) };
}

/// Called by `before_activate` once the bind was sent and before the activate.
pub(super) fn observe_before_activation(name: &str, inc: &IncarnationId) {
    let found = CHECK.with(|c| c.borrow().as_ref().map(|f| f(name, inc)));
    if let Some(r) = found {
        CHECKED.with(|c| c.borrow_mut().push((name.to_owned(), r)));
    }
}

pub(super) const DIGEST: &str =
    "sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
const SECRET: &[u8] = b"SYNTHETIC-DB-PASSWORD-melt-env-opt-in-7c41-do-not-leak";
const ROLE: &str = "app_rw";
const ENV_PATH: &str = "/melt/db-env/app_rw";
pub(super) const DEPLOYMENT: &str = "dep";
const SERVICE: &str = "web";
/// The one principal this process is enrolled as.
pub(super) const PRINCIPAL: &str = "melt-env-test";
const AUDIENCE: &str = "fastenv-dom";
const DOMAIN: &str = "dom";
const ISSUER: [u8; 16] = [7; 16];
const STORE: [u8; 16] = [0x5e; 16];
pub(super) const PORT: u16 = 8080;

pub(super) fn me() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

pub(super) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub(super) fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// A private 0700 directory under `~/tmp`, never `/tmp`, with a short name: the sockets inside fit in 107 bytes.
pub(super) struct Dir(pub(super) PathBuf);

impl Dir {
    pub(super) fn new(tag: &str) -> Dir {
        let base = PathBuf::from(std::env::var_os("HOME").expect("HOME")).join("tmp");
        let mut rnd = [0u8; 4];
        getrandom::fill(&mut rnd).unwrap();
        let d = base.join(format!("eo-{tag}-{}", hex(&rnd)));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn private_write(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

pub(super) fn files_under(dir: &Path) -> Vec<PathBuf> {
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

// ---- the mapping ---------------------------------------------------------------------

const NATIVE_TOP: &str = "provider: fastenv\ntier: grant\nfastenv: {socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop}\n";

fn opt_in_spec(top: &str, extra: &str, db: &str) -> String {
    format!(
        "release: r1\n{top}runtime:\n  root: /srv/melt\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: web\n    image: registry.example/web:1@{DIGEST}\n    entrypoint: [/web]\n    health: {{kind: tcp, port: 8080}}\n    profile: native-service\n    limits: {{cpu_millis: 500, disk_mb: 256}}\n{extra}    database: {{role: app_rw, name: app, credentials: ccsd-env-lower-security, host: 127.0.0.1, port: 6543{db}}}\n"
    )
}

#[test]
fn the_native_provider_maps_the_opt_in_as_ccsd_proxy_with_its_settings_and_no_password() {
    let spec = Spec::parse(&opt_in_spec(
        NATIVE_TOP,
        "",
        ", ccsd_socket: /run/ccsd/core.sock",
    ))
    .unwrap();
    let d = desired(&spec).unwrap();
    let s = &d.services[0].spec;
    // fastenv holds a ccsd-proxy job at its barrier until CCSD's receipt.
    assert_eq!(s.credentials.mode, "ccsd-proxy");
    assert_eq!(s.env["MELT_DB_CREDENTIALS"], "ccsd-env-lower-security");
    assert_eq!(s.env["MELT_DB_HOST"], "127.0.0.1");
    assert_eq!(s.env["MELT_DB_PORT"], "6543");
    assert_eq!(s.env["MELT_DB_USER"], ROLE);
    assert_eq!(s.env["MELT_DB_NAME"], "app");
    // The spec never carries the password: CCSD sets it at activation.
    assert!(!s.env.contains_key(DB_PASSWORD_ENV));
    assert!(s.files.is_empty());
    let opts = env_opt_ins(&spec);
    assert_eq!(
        opts.get("web"),
        Some(&EnvOptIn {
            ccsd_socket: PathBuf::from("/run/ccsd/core.sock"),
            variable: DB_PASSWORD_ENV.into(),
            path: ENV_PATH.into(),
        })
    );
    // A workload without the opt-in is bound by nothing.
    let plain = Spec::parse(&opt_in_spec(NATIVE_TOP, "", ", ccsd_socket: /run/ccsd/core.sock").replace(
        "    database: {role: app_rw, name: app, credentials: ccsd-env-lower-security, host: 127.0.0.1, port: 6543, ccsd_socket: /run/ccsd/core.sock}\n",
        "",
    ))
    .unwrap();
    assert!(env_opt_ins(&plain).is_empty());
    assert_eq!(
        desired(&plain).unwrap().services[0].spec.credentials.mode,
        "none"
    );
}

#[test]
fn an_opt_in_the_native_provider_cannot_bind_is_refused_by_field() {
    for (extra, db, field) in [
        ("", "", "services.web.database.ccsd_socket"),
        (
            "    credentials: {mode: none}\n",
            ", ccsd_socket: /run/ccsd/core.sock",
            "services.web.credentials.mode",
        ),
    ] {
        let spec = Spec::parse(&opt_in_spec(NATIVE_TOP, extra, db)).unwrap();
        let e = desired(&spec).unwrap_err();
        assert!(e.iter().any(|r| r.starts_with(field)), "{field}: {e:?}");
    }
    // One session bind delivers one entry's variable: two opt-in entries are refused by field. One entry with an
    // `env_prefix` gets its variable under that prefix.
    let two = opt_in_spec(NATIVE_TOP, "", "").replace(
        "    database: {role: app_rw, name: app, credentials: ccsd-env-lower-security, host: 127.0.0.1, port: 6543}\n",
        "    databases:\n      - {role: app_rw, name: app, credentials: ccsd-env-lower-security, host: 127.0.0.1, port: 6543, ccsd_socket: /run/ccsd/core.sock}\n      - {role: audit_w, name: audit, credentials: ccsd-env-lower-security, host: 127.0.0.1, port: 6543, ccsd_socket: /run/ccsd/core.sock, env_prefix: AUDIT_}\n",
    );
    let e = desired(&Spec::parse(&two).unwrap()).unwrap_err();
    assert!(
        e.iter().any(|r| r.starts_with("services.web.databases")),
        "{e:?}"
    );
    let prefixed = opt_in_spec(
        NATIVE_TOP,
        "",
        ", ccsd_socket: /run/ccsd/core.sock, env_prefix: AUDIT_",
    );
    let opts = env_opt_ins(&Spec::parse(&prefixed).unwrap());
    assert_eq!(opts["web"].variable, "AUDIT_MELT_DB_PASSWORD");
    // A relative socket is refused when the spec parses.
    let e = Spec::parse(&opt_in_spec(NATIVE_TOP, "", ", ccsd_socket: run/core.sock")).unwrap_err();
    assert!(e.contains("ccsd_socket must be the absolute path"), "{e}");
    // The broker mode maps on the native provider through its provider volume (`broker_entry_tests`), and an entry
    // that names none is refused by field.
    let broker = opt_in_spec(NATIVE_TOP, "", "").replace(
        "credentials: ccsd-env-lower-security, host: 127.0.0.1, port: 6543",
        "endpoint: /var/lib/ccsd/app/pg/web, socket: 6543",
    );
    let e = desired(&Spec::parse(&broker).unwrap()).unwrap_err();
    assert!(
        e.iter()
            .any(|r| r.starts_with("services.web.database.volume:")),
        "{e:?}"
    );
}

// ---- fastenv, in process ---------------------------------------------------------------

/// Whether the deploy tests run: `FASTENV_THROWAWAY_NS` names the launcher. Prints "not run" and why otherwise.
pub(super) fn grant_host(test: &str) -> bool {
    if std::env::var_os("FASTENV_THROWAWAY_NS").is_some() {
        return true;
    }
    eprintln!(
        "not run: {test}: FASTENV_THROWAWAY_NS is not set; the deploy tests need the installed fastenv-ns, such as /usr/local/libexec/fastenv/fastenv-ns, with barrier, relay and release-env"
    );
    false
}

/// The installed fastenv-ns at `FASTENV_THROWAWAY_NS`, when its probe says `ok` and it lists every feature the
/// deploy needs. `Err` names what is missing.
fn throwaway_ns(job: &Path, scratch: &Path) -> Result<fastenv::launcher::ns_hold::NsHold, String> {
    let path = PathBuf::from(std::env::var_os("FASTENV_THROWAWAY_NS").ok_or(
        "FASTENV_THROWAWAY_NS is not set: these deploy tests need the installed fastenv-ns, such as /usr/local/libexec/fastenv/fastenv-ns",
    )?);
    let said = std::process::Command::new(&path)
        .arg("probe")
        .env_clear()
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    if said != "ok" {
        return Err(format!(
            "FASTENV_THROWAWAY_NS {}: probe said {said:?}",
            path.display()
        ));
    }
    let features = std::process::Command::new(&path)
        .arg("features")
        .env_clear()
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    for want in ["barrier", "relay", "release-env"] {
        if !features.split_whitespace().any(|f| f == want) {
            return Err(format!(
                "FASTENV_THROWAWAY_NS {}: does not list {want}",
                path.display()
            ));
        }
    }
    let mut ns = fastenv::launcher::ns_hold::NsHold::observe(
        &path,
        job.to_path_buf(),
        scratch.to_path_buf(),
    );
    ns.host_binds = ["/usr", "/bin", "/lib", "/lib64"]
        .iter()
        .filter(|p| Path::new(p).exists())
        .map(|p| fastenv::ns::Bind {
            source: PathBuf::from(p),
            target: PathBuf::from(p),
            read_only: true,
        })
        .collect();
    Ok(ns)
}

pub(super) struct Fastenv {
    pub(super) server: Arc<wire_server::Server>,
    pub(super) sock: PathBuf,
    pub(super) deploy_token: PathBuf,
    pub(super) enrollment: PathBuf,
    /// The host directory the job writes to, `/workspace` inside it.
    pub(super) job: PathBuf,
    pub(super) state: PathBuf,
    /// The deploy's `runtime.root`: its deployment record.
    pub(super) melt_root: PathBuf,
}

fn fastenv(dir: &Path) -> Fastenv {
    fastenv_for(dir, &[SERVICE])
}

/// A fastenv server whose deploy token may run each of `services` (jobs included) in [`DEPLOYMENT`].
pub(super) fn fastenv_for(dir: &Path, services: &[&str]) -> Fastenv {
    let signer = ReceiptSigner::generate().unwrap();
    let key_file = dir.join("receipt.key");
    private_write(&key_file, &signer.to_key_text());
    let host = fixture::Host::new(&dir.join("host")).unwrap();
    let job = dir.join("job");
    let scratch = dir.join("scratch");
    std::fs::create_dir_all(&job).unwrap();
    std::fs::create_dir_all(&scratch).unwrap();
    let boot = host_boot_id().unwrap();
    let state = dir.join("state");
    let mut cfg = wire_server::Config::new(
        state.clone(),
        &boot,
        host.cgroup_root().to_path_buf(),
        &host.reported_root(),
    );
    cfg.profiles = vec![fastenv::conformance::CORE_PROFILE.to_owned()];
    // The service's readiness probe reaches it through a declared health endpoint and nothing else.
    let table = json!([{
        "name": "web-health",
        "class": "health",
        "protocol": "tcp",
        "to": {"kind": "job_port", "port": PORT},
        "slots": 8,
        "max_buffer_bytes": 4096,
    }])
    .to_string();
    cfg.relay = Some(Arc::new(
        fastenv::relay::Declarations::from_json(&table).unwrap(),
    ));
    cfg.readiness_wait_ms = 20_000;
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
    let launcher: Arc<dyn HoldLauncher> = match throwaway_ns(&job, &scratch) {
        Ok(ns) => Arc::new(ns),
        Err(why) => panic!("FASTENV_THROWAWAY_NS is set, yet the launcher cannot serve: {why}"),
    };
    let server = wire_server::Server::open(cfg, launcher, Box::new(host.probe())).unwrap();
    // The domain watchdog, which a job's deadline (`limits.wall_clock_secs`, every native job's `timeout_secs`) needs
    // before fastenv admits it. It runs in this process on its own thread, as the one holder of the domain, and stops
    // once the test's directory is gone.
    let dog = fastenv::watchdog::Supervisor::open(
        &state.join(fastenv::watchdog::DIR),
        &boot,
        Box::new(host.probe()),
        Arc::new(fastenv::journal::SystemClock),
        fastenv::watchdog::Settings::default(),
    )
    .expect("hold the domain watchdog");
    let held = state.clone();
    std::thread::spawn(move || dog.run_while(|| held.exists()));
    // `host` must outlive the server: its directory is the cgroup root.
    std::mem::forget(host);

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
    let auth = server.authority();
    // fastenv enrolls one principal per peer process, and the watcher and the deploy share this one. Each still gets
    // its own token with its own grant.
    auth.enroll(GrantEnrollment::controller(PRINCIPAL, &peer, &boot))
        .unwrap();
    // CCSD's lifecycle watcher: the three attest frames and nothing else.
    let watcher = Grant {
        ops: ["attest", "attest_snapshot", "present_receipt"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        ..Default::default()
    };
    let watcher_token = auth
        .issue_root(PRINCIPAL, "job-ccsd-watcher", watcher, None, None)
        .expect("issue the watcher's token")
        .token
        .expose()
        .to_owned();
    let watcher_token_file = dir.join("watcher.token");
    private_write(&watcher_token_file, &format!("{watcher_token}\n"));
    // The deploy: the lifecycle ops of its one service, and `attest` to read the nonce it binds the session to.
    let set = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
    let deploy = Grant {
        ops: set(&[
            "capabilities",
            "status",
            "operation",
            "create",
            "prepare",
            "activate",
            "replace",
            "stop",
            "remove",
            "attest",
        ]),
        deployments: set(&[DEPLOYMENT]),
        services: set(services),
        images: set(&[DIGEST]),
        endpoints: set(&["web-health"]),
        mounts: BTreeSet::new(),
        tiers: set(&["grant"]),
        profiles: set(&[fastenv::conformance::CORE_PROFILE]),
        ceilings: [
            ("memory_bytes", 1u64 << 34),
            ("cpus", 64_000),
            ("pids", 65_536),
            ("disk_bytes", 1 << 34),
            ("wall_clock_secs", 86_400),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect(),
        mutation_budget: None,
        // SCOUT(fastenv-one-verb-reader-for-gate-and-server) REMOVE: drop this `delegate` field when Grant.delegate is deleted (melt builds fastenv's Grant).
        delegate: false,
    };
    let token = auth
        .issue_root(PRINCIPAL, "job-melt-deploy", deploy, None, None)
        .expect("issue the deploy's token")
        .token
        .expose()
        .to_owned();
    let deploy_token = dir.join("deploy.token");
    private_write(&deploy_token, &format!("{token}\n"));

    let sock = dir.join("fe.sock");
    let listener = fastenv::service::bind(&sock).expect("bind the socket");
    let serving = Arc::clone(&server);
    std::thread::spawn(move || {
        let _ = serving.serve(listener);
    });
    let enrollment = dir.join("fastenv.json");
    std::fs::write(
        &enrollment,
        json!({
            "socket": sock,
            "peer_uid": me(),
            "token_file": watcher_token_file,
            "receipt_key_file": key_file,
            "domain": DOMAIN,
            "audience": AUDIENCE,
            "issuer_id": hex(&ISSUER),
            "key_epoch": 3,
        })
        .to_string(),
    )
    .unwrap();
    Fastenv {
        server,
        sock,
        deploy_token,
        enrollment,
        job,
        state,
        melt_root: dir.join("melt"),
    }
}

impl Fastenv {
    /// What the job recorded, without waiting.
    fn seen_now(&self) -> Option<Vec<u8>> {
        std::fs::read(self.job.join("env-web")).ok()
    }

    /// The held job's pid and its ancestors up to, not including, this process.
    pub(super) fn held_chain(&self, inc: &IncarnationId) -> Vec<u32> {
        let mut pid = self
            .server
            .journal()
            .incarnation(inc)
            .and_then(|v| v.identity)
            .map(|i| i.pid)
            .unwrap_or(0);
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

    /// The check before activation: the entrypoint has not run, no environment in the held chain the host can read
    /// holds the value, and no file fastenv or the deploy wrote holds it.
    fn nothing_has_the_value(&self, inc: &IncarnationId) -> Result<(), String> {
        std::thread::sleep(Duration::from_millis(200));
        if self.seen_now().is_some() {
            return Err("code ran before activation".into());
        }
        let chain = self.held_chain(inc);
        if chain.is_empty() {
            return Err("no held process".into());
        }
        for pid in chain {
            let environ = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
            if contains(&environ, SECRET) {
                return Err(format!(
                    "held process {pid} had the value before its activation"
                ));
            }
        }
        for d in [&self.state, &self.melt_root] {
            for f in files_under(d) {
                if contains(&std::fs::read(&f).unwrap_or_default(), SECRET) {
                    return Err(format!(
                        "{} held the value before its activation",
                        f.display()
                    ));
                }
            }
        }
        Ok(())
    }
}

// ---- the daemon, in process -------------------------------------------------------------

struct Core {
    store: PathBuf,
    socket: PathBuf,
    watch: Arc<FastenvWatch>,
    tokio: Option<tokio::runtime::Runtime>,
}

impl Drop for Core {
    fn drop(&mut self) {
        self.watch.stop_renewal();
        if let Some(t) = self.tokio.take() {
            t.shutdown_background();
        }
    }
}

/// The CCSD policy profile a test runs under.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Profile {
    Development,
    /// Any profile that is not Development. CCSD core refuses `apply_policy` of `Team` with `QuorumRequired` today
    /// (quorum is not implemented), so no store can hold one. The daemon's watcher bind with environment then
    /// answers what core answers under `Team`, `BindFault::Runtime(Refusal::DevelopmentOnly)`, which ccsd's own
    /// `a_policy_not_in_development_mode_never_releases_to_the_environment_and_names_why` proves core gives. The
    /// daemon, its wire reply and `melt deploy` are real. FIXTURE: that one closure.
    NotDevelopment,
}

/// A store whose policy lets this UID prepare a session on [`ENV_PATH`] and names the `Environment` delivery mode
/// for that static secret. The daemon serves it with fastenv enrolled from its file, as `ccsd --fastenv FILE` does.
fn core(dir: &Path, fe: &Fastenv, profile: Profile) -> Core {
    let store = dir.join("store");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut cfg = RuntimeConfig::new(&store, STORE);
    cfg.admins = BTreeSet::from([me()]);
    let rt = Arc::new(Runtime::bootstrap(cfg).unwrap());
    let rule = |id: &str, action: PolicyAction, modes: DeliveryMode| Rule {
        id: id.into(),
        kind: RuleKind::Allow,
        selectors: Selectors {
            actions: BTreeSet::from([action]),
            uids: BTreeSet::from([me()]),
            paths: BTreeSet::from([ENV_PATH.to_string()]),
            tiers: BTreeSet::from([0]),
        },
        constraints: Constraints {
            max_local_lifetime_secs: Some(60),
            delivery_modes: Some(BTreeSet::from([modes])),
            ..Default::default()
        },
    };
    let policy = Policy {
        store_id: STORE,
        policy_epoch: 1,
        roster_epoch: 1,
        mode: Mode::Development,
        rules: vec![
            // The activation session `melt deploy` prepares for the one prepared incarnation.
            rule(
                "app-session",
                PolicyAction::Authorize,
                DeliveryMode::CcsdProxy,
            ),
            // The opt-in names the mode explicitly.
            rule("app-env", PolicyAction::Release, DeliveryMode::Environment),
        ],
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

    let socket = dir.join("core.sock");
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let daemon = {
        let _g = tokio.enter();
        Daemon::bind(DaemonConfig {
            socket_path: socket.clone(),
            allowed_uids: BTreeSet::from([me()]),
            // SCOUT(ccsd-key-store-quota-delete-and-durability) EDIT: add `key_store_dir: None` if DaemonConfig gains the
            // field.
            frame_deadline: Duration::from_secs(5),
        })
        .unwrap()
    }
    .with_runtime(Arc::clone(&rt));
    let enrolled = fastenv_watch::enroll(&fe.enrollment, system_clock()).expect("enroll");
    let watch = Arc::new(enrolled.start(Arc::clone(&rt), RENEW_PERIOD).unwrap());
    let (w1, w2) = (Arc::clone(&watch), Arc::clone(&watch));
    let daemon = daemon
        .with_watcher(Arc::new(move |rt: &Runtime, i: &_| w1.bind(rt, i)))
        .with_env_watcher(Arc::new(
            move |rt: &Runtime, i: &_, env: &[(String, String)]| match profile {
                Profile::Development => w2.bind_with_env(rt, i, env),
                Profile::NotDevelopment => Err(BindFault::Runtime(Refusal::DevelopmentOnly)),
            },
        ));
    tokio.spawn(daemon.run());
    Core {
        store,
        socket,
        watch,
        tokio: Some(tokio),
    }
}

// ---- the deploy ------------------------------------------------------------------------

/// The opted-in service's spec. Its entrypoint records `$MELT_DB_PASSWORD` the moment it runs, then serves the
/// readiness port.
fn deploy_spec(dir: &Path, fe: &Fastenv, c: &Core) -> Spec {
    std::fs::write(
        fe.job.join("run.sh"),
        format!(
            "printf '%s' \"${{{DB_PASSWORD_ENV}-<none>}}\" > /workspace/env-web.tmp\nmv /workspace/env-web.tmp /workspace/env-web\nexec python3 -c 'import socket\ns = socket.socket()\ns.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\ns.bind((\"0.0.0.0\", {PORT}))\ns.listen(16)\nwhile True:\n    c, _ = s.accept()\n    c.close()\n'\n"
        ),
    )
    .unwrap();
    let text = format!(
        "release: r1\nprovider: fastenv\ntier: grant\nfastenv: {{socket: {}, token_file: {}, deployment: {DEPLOYMENT}}}\nruntime:\n  root: {}\n  cgroup: /sys/fs/cgroup/melt\nservices:\n  - name: {SERVICE}\n    image: registry.example/web:1@{DIGEST}\n    entrypoint: [/bin/sh, /workspace/run.sh]\n    health: {{kind: tcp, port: {PORT}, deadline_secs: 60}}\n    profile: {}\n    stop_grace_secs: 1\n    limits: {{cpu_millis: 1000, disk_mb: 64, memory_mb: 256, pids: 64}}\n    database: {{role: {ROLE}, name: app, credentials: ccsd-env-lower-security, host: 127.0.0.1, port: 6543, ccsd_socket: {}}}\n",
        fe.sock.display(),
        fe.deploy_token.display(),
        dir.join("melt").display(),
        fastenv::conformance::CORE_PROFILE,
        c.socket.display(),
    );
    Spec::parse(&text).unwrap()
}

/// Run the deploy with the before-activation check armed. Returns its report and what the check found.
fn deploy_checked(fe: &Fastenv, spec: &Spec) -> (Report, Checked) {
    let server = Arc::clone(&fe.server);
    let job = fe.job.clone();
    let probe = Fastenv {
        server,
        sock: fe.sock.clone(),
        deploy_token: fe.deploy_token.clone(),
        enrollment: fe.enrollment.clone(),
        job,
        state: fe.state.clone(),
        melt_root: fe.melt_root.clone(),
    };
    CHECK.with(|c| {
        *c.borrow_mut() = Some(Box::new(move |_: &str, inc: &IncarnationId| {
            probe.nothing_has_the_value(inc)
        }))
    });
    CHECKED.with(|c| c.borrow_mut().clear());
    let report = deploy(spec).expect("the deploy runs");
    CHECK.with(|c| *c.borrow_mut() = None);
    (report, CHECKED.with(|c| c.borrow_mut().drain(..).collect()))
}

/// What the job recorded, once it ran.
fn seen(fe: &Fastenv) -> Option<Vec<u8>> {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if let Some(b) = fe.seen_now() {
            return Some(b);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

/// Stop every incarnation of the service, so no test leaves a process behind.
fn stop_all(spec: &Spec) {
    let _ = super::stop(spec);
}

#[test]
fn an_opted_in_workload_in_a_development_profile_sees_its_variable_only_after_activation() {
    if !grant_host(
        "an_opted_in_workload_in_a_development_profile_sees_its_variable_only_after_activation",
    ) {
        return;
    }
    let dir = Dir::new("dev");
    let fe = fastenv(&dir.0);
    let c = core(&dir.0, &fe, Profile::Development);
    let spec = deploy_spec(&dir.0, &fe, &c);
    let (report, checked) = deploy_checked(&fe, &spec);
    stop_all(&spec);
    assert_eq!(report.code, 0, "{:?}", report.lines);
    // Bound between prepare and activate, and nothing had the value then.
    assert_eq!(checked.len(), 1, "{checked:?}");
    assert_eq!(checked[0], (SERVICE.to_owned(), Ok(())));
    // After activation the workload has it.
    assert_eq!(seen(&fe).as_deref(), Some(SECRET));
    // No report line, deployment record, store or fastenv state file holds the value.
    assert!(!contains(format!("{:?}", report.lines).as_bytes(), SECRET));
    for d in [&c.store, &fe.state, &dir.0.join("melt")] {
        for f in files_under(d) {
            assert!(
                !contains(&std::fs::read(&f).unwrap_or_default(), SECRET),
                "{} holds the value",
                f.display()
            );
        }
    }
}

#[test]
fn a_production_profile_is_refused_by_name_and_the_held_job_never_runs() {
    if !grant_host("a_production_profile_is_refused_by_name_and_the_held_job_never_runs") {
        return;
    }
    let dir = Dir::new("team");
    let fe = fastenv(&dir.0);
    // `Team` is the first profile that is not Development; every production profile after it is refused the same way.
    let c = core(&dir.0, &fe, Profile::NotDevelopment);
    let spec = deploy_spec(&dir.0, &fe, &c);
    let (report, _) = deploy_checked(&fe, &spec);
    stop_all(&spec);
    assert_ne!(report.code, 0, "{:?}", report.lines);
    let all = report.lines.join("\n");
    assert!(
        all.contains("database credentials ccsd-env-lower-security is development-only"),
        "{all}"
    );
    assert!(all.contains("DevelopmentOnly"), "{all}");
    // The prepared job was stopped at its barrier: its entrypoint never ran.
    std::thread::sleep(Duration::from_millis(500));
    assert!(fe.seen_now().is_none(), "the held job ran");
}

#[test]
fn defeat_run_a_release_sent_before_prepare_fails_the_before_activation_check() {
    if !grant_host("defeat_run_a_release_sent_before_prepare_fails_the_before_activation_check") {
        return;
    }
    let dir = Dir::new("early");
    let fe = fastenv(&dir.0);
    let c = core(&dir.0, &fe, Profile::Development);
    let spec = deploy_spec(&dir.0, &fe, &c);
    // The value goes to the workload with its spec, at create, before prepare: the same check must fail.
    RELEASE_BEFORE_PREPARE.with(|d| {
        *d.borrow_mut() = Some((
            DB_PASSWORD_ENV.to_owned(),
            String::from_utf8(SECRET.to_vec()).unwrap(),
        ))
    });
    let (_, checked) = deploy_checked(&fe, &spec);
    RELEASE_BEFORE_PREPARE.with(|d| *d.borrow_mut() = None);
    stop_all(&spec);
    assert_eq!(checked.len(), 1, "{checked:?}");
    assert!(
        checked[0]
            .1
            .as_ref()
            .is_err_and(|e| e.contains("before its activation")),
        "the defeat must be caught: {checked:?}"
    );
}
