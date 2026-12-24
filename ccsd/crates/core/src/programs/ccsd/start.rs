//! The `ccsd` daemon's start sequence: the checks made before the store is
//! touched, opening the store, binding the socket, starting the watcher and the
//! supervisors, serving until a signal, and the shutdown order. The flags are
//! documented in `../ccsd.rs` and parsed in `args.rs`. The stop signals are
//! taken over first, in `stop.rs`.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use crate::binding::BindingIntent;
use crate::broker_supervisor::{
    launch_path, ChildCommand, Programs, Supervisor, Target, WorkloadBroker,
};
use crate::daemon::{BoundSession, Daemon};
use crate::fastenv_watch;
use crate::http_adapter::HttpAdapter;
use crate::monitor_supervisor::{
    launch_path as monitor_launch_path, MonitorSpec, MonitorSupervisor,
};
use crate::platform::{check_store_dir, Host};
use crate::proxy_workload::ProxyWorkload;
use crate::rotation_timer::RotationTimer;
use crate::runtime::{system_clock, Config as RuntimeConfig, Refusal, Runtime, State};
use crate::shipper::{sibling_bin, ShipperSupervisor};

use super::args::*;
use super::stop::{self, Stop};

pub(super) fn refusal_name(r: &Refusal) -> String {
    match r {
        Refusal::WrongStore => "--store-id does not name the store in --store".into(),
        Refusal::Unavailable | Refusal::JournalFault => {
            "its journal, latch, vault or KEK could not be read or created".into()
        }
        other => format!("{other:?}"),
    }
}

/// Builds the runtime the flags describe, or the reason it cannot start.
fn open_runtime(
    mut s: StoreArgs,
) -> Result<(Runtime, Vec<WorkloadBroker>, Option<ChildCommand>), String> {
    let workloads = std::mem::take(&mut s.workloads);
    let bin = s.broker_bin.take();
    s.fastenv.clear();
    open_store(s).map(|rt| (rt, workloads, bin))
}

/// Fills the broker table and the adapter table from the flags. Each HTTP
/// broker UID is a configured broker of its provider, and its adapter is
/// declared for that provider. It is never a Postgres provider.
pub(crate) fn fill_brokers(
    cfg: &mut RuntimeConfig,
    pg_brokers: BTreeMap<u32, String>,
    http_adapters: Vec<HttpAdapter>,
) {
    cfg.pg_providers = pg_brokers.values().cloned().collect();
    cfg.brokers = pg_brokers;
    for a in http_adapters {
        cfg.brokers.insert(a.broker_uid, a.provider.clone());
        cfg.adapters.insert(a.provider, a.spec);
    }
}

/// A seal socket held by another UID than the one core accepts is named by
/// its flag before the store is touched. A forwarded socket (an ssh `-R` on
/// this host) belongs to the ssh login user, and that UID is what
/// `--seal-service-uid` must name (feature `ccsd-operator-seal-remote-over-ssh`).
/// A socket that cannot be reached is left to the open, which refuses it.
fn check_seal_socket_owner(s: &StoreArgs) -> Result<(), String> {
    let Some(sock) = &s.seal_service else {
        return Ok(());
    };
    let Ok(stream) = std::os::unix::net::UnixStream::connect(sock) else {
        return Ok(());
    };
    match ccsd_peercred::peer_credentials(&stream) {
        Ok(p) if p.uid != s.seal_peer.uid => Err(format!(
            "--seal-service-uid: the seal socket {} is held by UID {}, and core accepts only \
             UID {} (--seal-service-uid, or --service-uid under --profile hardened): \
             ServiceNotAuthenticated",
            sock.display(),
            p.uid,
            s.seal_peer.uid
        )),
        _ => Ok(()),
    }
}

fn open_store(s: StoreArgs) -> Result<Runtime, String> {
    let create = s.mode == StoreMode::Create;
    // The seal was chosen at parse, so a start that names none never gets here
    // and writes nothing. This line names the seal in use.
    eprintln!("ccsd: {}", s.seal.start_line());
    check_store_dir(&s.dir, create)?;
    check_seal_socket_owner(&s)?;
    let store_id = match s.mode {
        StoreMode::Open(id) => id,
        StoreMode::Create => {
            let mut id = [0u8; 16];
            getrandom::fill(&mut id).map_err(|e| format!("no CSPRNG for a store ID: {e}"))?;
            id
        }
    };
    let mut cfg = RuntimeConfig::new(&s.dir, store_id);
    if s.seal == SealChoice::MigrateFromSoftwareKek {
        let k = s.kek_dir.clone().expect("parse names the KEK directory");
        // The way out is one way: once the software KEK is erased, the store
        // opens under --seal-service only.
        if !crate::seal::SoftwareSeal::exists(&k) {
            return Err(format!(
                "--migrate-from-software-kek: {} holds no software KEK: it was erased or never \
                 made. Start the store with --seal-service",
                k.display()
            ));
        }
        cfg.kek_dir = k;
        cfg.migrate_only = true;
    }
    cfg.seal_service = s.seal_service;
    cfg.seal_peer = s.seal_peer;
    cfg.admins = s.admins;
    cfg.responders = s.responders;
    cfg.mcp_peers = s.mcp_peers;
    cfg.receipts = s.audit.receipt_setup();
    fill_brokers(&mut cfg, s.pg_brokers, s.http_adapters);
    cfg.rotation_providers = s.rotation_providers;
    cfg.rotation_adapters = s.rotation_adapters;
    cfg.rotation_schedules = s.rotation_schedules;
    #[cfg(feature = "test-defeat-schedule-window")]
    {
        cfg.defeat_schedule_window = s.defeat_schedule_window;
    }
    #[cfg(feature = "test-defeat-rotation-policy")]
    {
        cfg.defeat_rotation_policy = s.defeat_rotation_policy;
    }
    // Test-only: the clock runs ahead by the seconds the named file holds,
    // read on every call, so a process test can move a daemon past a window
    // (the sync offer of ADR 0041) without waiting.
    #[cfg(feature = "test-sync-knobs")]
    if let Some(file) = std::env::var_os("CCSD_TEST_CLOCK_SKEW_FILE") {
        let base = system_clock();
        cfg.clock = std::sync::Arc::new(move || {
            let skew = std::fs::read_to_string(&file)
                .ok()
                .and_then(|t| t.trim().parse::<u64>().ok())
                .unwrap_or(0);
            base().saturating_add(skew)
        });
    }
    #[cfg(feature = "test-sync-knobs")]
    {
        let cap = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<usize>().ok())
        };
        cfg.sync_caps = crate::runtime::SyncCaps {
            vault_entries: cap("CCSD_TEST_SYNC_VAULT_CAP"),
            set_entries: cap("CCSD_TEST_SYNC_MAX_ENTRIES"),
            set_bytes: cap("CCSD_TEST_SYNC_MAX_BYTES"),
        };
    }
    #[cfg(feature = "test-unopenable-signing-key")]
    {
        cfg.unopenable_signing_key = std::env::var_os("CCSD_TEST_UNOPENABLE_SIGNING_KEY").is_some();
    }
    #[cfg(feature = "test-defeat-rotation-vault-flip")]
    {
        cfg.defeat_rotation_vault_flip = s.defeat_rotation_vault_flip;
    }
    #[cfg(feature = "test-defeat-rotation-log")]
    {
        cfg.defeat_rotation_log = s.defeat_rotation_log;
    }
    cfg.fencing = s.fencing;
    if let Some((sock, key, hardened, seed)) = s.checkpoint {
        let mut remote = crate::checkpoint::RemoteCheckpointStore::new(&sock);
        if let Some(p) = seed {
            remote = remote.with_publisher(std::sync::Arc::new(
                crate::checkpoint::load_publisher_signer(&p)?,
            ));
        }
        cfg.checkpoint = Some(crate::checkpoint::CheckpointSetup {
            store: std::sync::Arc::new(remote),
            verifier_key: key,
            hardened,
        });
    }
    #[cfg(feature = "test-defeat-fence-gate")]
    {
        cfg.defeat_fence_gate = s.defeat_fence_gate;
    }
    #[cfg(feature = "test-defeat-seal-erase-quorum")]
    {
        cfg.defeat_seal_erase_quorum = s.defeat_seal_erase_quorum;
    }
    #[cfg(feature = "test-defeat-seal-fallback")]
    {
        cfg.defeat_seal_fallback = s.defeat_seal_fallback;
    }
    // A configured source is mandatory, and its UID is a monitor UID core
    // authorizes. No other path registers one from the binary.
    for m in &s.monitors {
        cfg.monitors.insert(m.uid);
        cfg.mandatory_sources.insert(m.source.clone());
    }
    let journal = s.dir.join("journal.log");
    if create {
        if journal.exists() {
            return Err(format!(
                "--create-store: {} already holds a store; open it with --store-id",
                s.dir.display()
            ));
        }
        let rt = Runtime::bootstrap(cfg).map_err(|r| {
            format!(
                "--create-store: cannot create a store in {}: {}",
                s.dir.display(),
                refusal_name(&r)
            )
        })?;
        eprintln!(
            "ccsd: created store {} with store id {}",
            s.dir.display(),
            hex(&store_id)
        );
        return Ok(rt);
    }
    if !journal.exists() {
        return Err(format!(
            "--store: {} holds no store (use --create-store for a new store)",
            s.dir.display()
        ));
    }
    let responders = !cfg.responders.is_empty();
    let (rt, report) = Runtime::open(cfg).map_err(|r| {
        format!(
            "--store: cannot open {}: {}",
            s.dir.display(),
            refusal_name(&r)
        )
    })?;
    if report.state != State::Normal {
        if !responders {
            return Err(format!(
                "--responder: the store in {} needs reconciliation and no responder is \
                 configured to confirm it",
                s.dir.display()
            ));
        }
        eprintln!(
            "ccsd: store {} is {:?} (unclean shutdown: {}, latch newer: {}, latch unreadable: {}); \
             a responder must run ccsd-ctl reconcile confirm",
            s.dir.display(),
            report.state,
            report.unclean_shutdown,
            report.latch_newer_than_journal,
            report.latch_unreadable
        );
    }
    eprintln!(
        "ccsd: opened store {} with store id {}",
        s.dir.display(),
        hex(&store_id)
    );
    Ok(rt)
}

/// The broker, proxy and monitor programs next to this executable.
fn default_broker_bin() -> Result<ChildCommand, String> {
    sibling_bin(PG_BROKER_PROGRAM, "--pg-broker-bin").map(ChildCommand::from)
}

fn default_proxy_bin() -> Result<ChildCommand, String> {
    sibling_bin(PROXY_PROGRAM, "--proxy-bin").map(ChildCommand::from)
}

fn default_monitor_bin() -> Result<ChildCommand, String> {
    sibling_bin(MONITOR_PROGRAM, "--monitor-bin").map(ChildCommand::from)
}

/// Serves until a signal or a fatal accept error. A transient accept error, such
/// as EMFILE, does not end it: `Daemon::run` waits and accepts again. Returns
/// whether it ended on a signal.
async fn serve(daemon: Daemon, stop: &Stop) -> bool {
    tokio::select! {
        biased;
        () = stop.wait() => true,
        result = daemon.run() => {
            if let Err(e) = result {
                eprintln!("ccsd: accept failed: {e}");
            }
            false
        }
    }
}

/// Writes the store's clean-shutdown marker, once everything else that holds the
/// runtime has ended, and returns the daemon's exit status.
fn close_store(runtime: Option<Arc<Runtime>>, signalled: bool) -> ExitCode {
    let mut code = if signalled {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    };
    if let Some(rt) = runtime {
        match Arc::try_unwrap(rt) {
            Ok(rt) => match rt.shutdown_clean() {
                Ok(()) => eprintln!("ccsd: store closed cleanly"),
                // The next start reconciles. The pending refusal counts are
                // kept for it.
                Err(refused) => {
                    eprintln!("ccsd: store left for reconciliation: {:?}", refused.why);
                    code = ExitCode::FAILURE;
                }
            },
            Err(held) => {
                held.keep_pending_refusals();
                eprintln!("ccsd: a connection still held the store; it is left unclean");
                code = ExitCode::FAILURE;
            }
        }
    }
    code
}

/// Starts the daemon the parsed flags describe and serves until it ends.
pub(crate) fn run(args: Args) -> ExitCode {
    // The stop signals are handled before the store is opened or the socket
    // bound: from there a default kill would leave the store unclean.
    let tokio_rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(t) => t,
        Err(e) => {
            eprintln!("ccsd: cannot start the async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let stop = Stop::new();
    if !stop::install_late() {
        if let Err(e) = stop.install(&tokio_rt) {
            eprintln!("ccsd: cannot install signal handlers: {e}");
            return ExitCode::FAILURE;
        }
    }
    // Only the test pause: nothing is open yet, and the next check decides.
    stop.reached(stop::CHECKING_FLAGS);
    let host = Host::current();
    if let Err(e) = check_host(host, &args) {
        eprintln!("ccsd: {e}");
        return ExitCode::from(2);
    }
    if let Some(b) = host.banner() {
        eprintln!("ccsd: {b}");
    }
    let remote = args
        .remote_identity
        .as_deref()
        .map(|p| crate::identity_gateway::GatewayConfig::load(std::path::Path::new(p)));
    eprintln!(
        "ccsd: {}",
        crate::identity_gateway::status_line(remote.as_ref())
    );
    // Every supervised broker must be startable before the store is touched.
    let mut program = None;
    if let Some(s) = args.store.as_ref().filter(|s| !s.workloads.is_empty()) {
        for w in &s.workloads {
            if let Err(why) = launch_path(w.broker_uid, w.broker_gid) {
                eprintln!("ccsd: --pg-workload {:?}: {why}", w.workload);
                return ExitCode::from(2);
            }
        }
        match s.broker_bin.clone().map_or_else(default_broker_bin, Ok) {
            Ok(p) => program = Some(p),
            Err(e) => {
                eprintln!("ccsd: {e}");
                return ExitCode::from(2);
            }
        }
    }
    // Every supervised proxy must be startable under its broker UID before the
    // store is touched: never as root, never as another UID.
    let mut proxy_plan: Option<(Vec<ProxyWorkload>, ChildCommand)> = None;
    if let Some(s) = args
        .store
        .as_ref()
        .filter(|s| !s.proxy_workloads.is_empty())
    {
        for w in &s.proxy_workloads {
            if let Err(why) = launch_path(w.broker_uid, w.broker_gid) {
                eprintln!("ccsd: --proxy-workload {:?}: {why}", w.workload);
                return ExitCode::from(2);
            }
        }
        match s.proxy_bin.clone().map_or_else(default_proxy_bin, Ok) {
            Ok(p) => proxy_plan = Some((s.proxy_workloads.clone(), p)),
            Err(e) => {
                eprintln!("ccsd: {e}");
                return ExitCode::from(2);
            }
        }
    }
    // Every supervised monitor must be startable before the store is touched.
    let mut monitor_plan: Option<(Vec<MonitorSpec>, ChildCommand, Duration)> = None;
    if let Some(s) = args.store.as_ref().filter(|s| !s.monitors.is_empty()) {
        for m in &s.monitors {
            if let Err(why) = monitor_launch_path(m.uid, m.gid) {
                eprintln!("ccsd: --monitor {:?}: {why}", m.source);
                return ExitCode::from(2);
            }
        }
        match s.monitor_bin.clone().map_or_else(default_monitor_bin, Ok) {
            Ok(p) => monitor_plan = Some((s.monitors.clone(), p, s.monitor_restart)),
            Err(e) => {
                eprintln!("ccsd: {e}");
                return ExitCode::from(2);
            }
        }
    }
    let ship_plan = match args.store.as_ref().map(|s| s.audit.plan()).transpose() {
        Ok(p) => p.flatten(),
        Err(e) => {
            eprintln!("ccsd: {e}");
            return ExitCode::from(2);
        }
    };
    // fastenv's socket, token and receipt key are checked before the store is
    // touched too. The watcher reads the runtime's clock, the system clock.
    let files = args
        .store
        .as_ref()
        .map(|s| s.fastenv.clone())
        .unwrap_or_default();
    let mut enrolled = Vec::with_capacity(files.len());
    for f in &files {
        match fastenv_watch::enroll(f, system_clock()) {
            Ok(e) => {
                if !e.has_token() {
                    eprintln!(
                        "ccsd: --fastenv {:?}: token_file holds no fastenv token yet; the watcher \
                         binds nothing through it until the operator writes one issued to pid {}",
                        f.display().to_string(),
                        std::process::id()
                    );
                }
                enrolled.push(e.with_log(Arc::new(|l: &str| eprintln!("ccsd: {l}"))));
            }
            Err(e) => {
                eprintln!("ccsd: {e}");
                return ExitCode::from(2);
            }
        }
    }
    // Several servers, one per workload account, each name their account.
    if let Err(e) = fastenv_watch::check_set(&enrolled) {
        eprintln!("ccsd: {e}");
        return ExitCode::from(2);
    }
    let tick_plan = args
        .store
        .as_ref()
        .filter(|s| !s.rotation_schedules.is_empty())
        .map(|s| s.rotation_tick);
    if stop.reached(stop::OPENING_STORE) {
        eprintln!("ccsd: stopped before the store was opened");
        return ExitCode::SUCCESS;
    }
    let (runtime, workloads, _) = match args.store.map(open_runtime).transpose() {
        Ok(Some((rt, w, b))) => (Some(Arc::new(rt)), w, b),
        Ok(None) => (None, Vec::new(), None),
        Err(e) => {
            eprintln!("ccsd: {e}");
            return ExitCode::from(2);
        }
    };
    if stop.reached(stop::BINDING_SOCKET) {
        tokio_rt.shutdown_timeout(Duration::from_secs(5));
        return close_store(runtime, true);
    }
    let socket_path = args.daemon.socket_path.clone();
    let typed_sign = match args.typed_sign.as_deref() {
        None => None,
        Some(file) => match crate::typed_sign::TypedSigner::from_file(file) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("ccsd: --typed-sign {file:?}: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    let daemon = {
        let _g = tokio_rt.enter();
        match Daemon::bind(args.daemon) {
            Ok(daemon) => daemon,
            Err(e) => {
                eprintln!("ccsd: cannot bind {}: {e}", socket_path.display());
                return ExitCode::FAILURE;
            }
        }
    };
    if stop::install_late() {
        if let Err(e) = stop.install(&tokio_rt) {
            eprintln!("ccsd: cannot install signal handlers: {e}");
            return ExitCode::FAILURE;
        }
    }
    let daemon = match typed_sign {
        Some(t) => daemon.with_typed_signer(Arc::new(t)),
        None => daemon,
    };
    let daemon = match &runtime {
        Some(rt) => daemon.with_runtime(Arc::clone(rt)),
        None => daemon,
    };
    if stop.reached(stop::LOADING_SIGNING_KEYS) {
        drop(daemon);
        let _ = std::fs::remove_file(&socket_path);
        tokio_rt.shutdown_timeout(Duration::from_secs(5));
        return close_store(runtime, true);
    }
    // Every durable code-signing key is loaded before anything is served
    // (ADR 0040). One that cannot be opened stops the start.
    if let Err(r) = daemon.load_signing_keys() {
        eprintln!(
            "ccsd: cannot load the code-signing keys: {}",
            refusal_name(&r)
        );
        let _ = std::fs::remove_file(&socket_path);
        return ExitCode::FAILURE;
    }
    if stop.reached(stop::STARTING_SERVICES) {
        drop(daemon);
        let _ = std::fs::remove_file(&socket_path);
        tokio_rt.shutdown_timeout(Duration::from_secs(5));
        return close_store(runtime, true);
    }
    // The renewal thread starts with the runtime, before the first bind.
    let watch = match (enrolled.is_empty(), &runtime) {
        (false, Some(rt)) => {
            match fastenv_watch::start_all(enrolled, Arc::clone(rt), fastenv_watch::RENEW_PERIOD) {
                Ok(w) => Some(Arc::new(w)),
                Err(e) => {
                    eprintln!("ccsd: --fastenv: cannot start the renewal thread: {e}");
                    let _ = std::fs::remove_file(&socket_path);
                    return ExitCode::FAILURE;
                }
            }
        }
        _ => None,
    };
    let daemon = match &watch {
        Some(w) => {
            let w1 = Arc::clone(w);
            let w2 = Arc::clone(w);
            let w3 = Arc::clone(w);
            daemon
                .with_watcher(Arc::new(move |rt: &Runtime, intent: &BindingIntent| {
                    w1.bind(rt, intent)
                }))
                .with_env_watcher(Arc::new(
                    move |rt: &Runtime, intent: &BindingIntent, env: &[(String, String)]| {
                        w2.bind_with_env(rt, intent, env)
                    },
                ))
                .with_verifier_watcher(Arc::new(
                    move |rt: &Runtime, intent: &BindingIntent, variable: &str, path: &str| {
                        w3.bind_with_verifier(rt, intent, variable, path)
                    },
                ))
        }
        None => daemon,
    };
    let supervisor = if workloads.is_empty() && proxy_plan.is_none() {
        None
    } else {
        let pg_broker = program.unwrap_or_default();
        let (proxies, proxy) = proxy_plan.unwrap_or_default();
        let core_socket = std::path::absolute(&socket_path).unwrap_or(socket_path.clone());
        let targets = workloads
            .into_iter()
            .map(Target::Pg)
            .chain(proxies.into_iter().map(Target::Proxy))
            .collect();
        match Supervisor::start_targets(
            core_socket,
            Programs { pg_broker, proxy },
            targets,
            Arc::new(|l: &str| eprintln!("ccsd: {l}")),
        ) {
            Ok(s) => Some(Arc::new(s)),
            Err((name, why)) => {
                // Checked before the store opened, so only a changed
                // capability set reaches this. The store is left unclean.
                eprintln!("ccsd: --pg-workload or --proxy-workload {name:?}: {why}");
                let _ = std::fs::remove_file(&socket_path);
                return ExitCode::from(2);
            }
        }
    };
    let daemon = match &supervisor {
        Some(sup) => {
            let sup = Arc::clone(sup);
            daemon.with_bind_hook(Arc::new(move |b: BoundSession| {
                sup.bound(b.owner_uid, b.service_id, b.session_id, b.incarnation_id);
            }))
        }
        None => daemon,
    };
    // A monitor that is gone is a source that is unavailable: the daemon says
    // so to core as the monitor's own UID, which pauses activation at once.
    let monitor_sup = match (monitor_plan, &runtime) {
        (Some((specs, program, restart)), Some(rt)) => {
            let rt = Arc::clone(rt);
            let core_socket = std::path::absolute(&socket_path).unwrap_or(socket_path.clone());
            match MonitorSupervisor::start(
                core_socket,
                program,
                specs,
                restart,
                Arc::new(move |m: &MonitorSpec| {
                    match rt.report_source_health(m.uid, &m.source, false) {
                        Ok(()) => eprintln!(
                            "ccsd: monitor {:?} is down: source reported unavailable",
                            m.source
                        ),
                        Err(r) => eprintln!(
                            "ccsd: monitor {:?} is down, and core refused the report: {r:?}",
                            m.source
                        ),
                    }
                }),
                Arc::new(|l: &str| eprintln!("ccsd: {l}")),
            ) {
                Ok(s) => Some(s),
                Err((name, why)) => {
                    eprintln!("ccsd: --monitor {name:?}: {why}");
                    let _ = std::fs::remove_file(&socket_path);
                    return ExitCode::from(2);
                }
            }
        }
        _ => None,
    };
    // The audit shipper is a separate process under its own UID. The thread
    // that supervises it also audits the retention alert and the denial.
    let ship_sup = match (ship_plan, &runtime) {
        (Some((spec, bin)), Some(rt)) => {
            let core = std::path::absolute(&socket_path).unwrap_or(socket_path.clone());
            let log = Arc::new(|l: &str| eprintln!("ccsd: {l}"));
            match ShipperSupervisor::start(core, bin, spec, Arc::clone(rt), log) {
                Ok(s) => Some(s),
                Err(why) => {
                    eprintln!("ccsd: --audit-shipper: {why}");
                    let _ = std::fs::remove_file(&socket_path);
                    return ExitCode::from(2);
                }
            }
        }
        _ => None,
    };
    // The timer only calls the library tick. It starts after the monitors.
    let mut rotation_timer = match (tick_plan, &runtime) {
        (Some(period), Some(rt)) => match RotationTimer::start(
            Arc::clone(rt),
            period,
            Arc::new(|l: &str| eprintln!("ccsd: {l}")),
        ) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("ccsd: --rotation-schedule: cannot start the timer: {e}");
                let _ = std::fs::remove_file(&socket_path);
                return ExitCode::FAILURE;
            }
        },
        _ => None,
    };
    eprintln!(
        "ccsd: listening on {}{}{}",
        socket_path.display(),
        if runtime.is_some() {
            " with a runtime"
        } else {
            " without a runtime"
        },
        if watch.is_some() {
            " and an enrolled fastenv watcher"
        } else {
            ""
        }
    );
    // A stop found here ends through the shutdown below: `serve` sees it first.
    if !stop.reached(stop::LISTENING) {
        stop.serving();
    }
    let signalled = tokio_rt.block_on(serve(daemon, &stop));
    if let Some(t) = rotation_timer.as_mut() {
        // No tick after this, and the timer lets go of the store.
        t.stop();
    }
    drop(rotation_timer);
    if let Some(sup) = &supervisor {
        // Every broker ends before the store closes.
        sup.stop();
    }
    if let Some(sup) = ship_sup {
        sup.stop();
        drop(sup);
    }
    if let Some(sup) = monitor_sup {
        // Every monitor ends before the store closes, and the hook's runtime
        // reference goes with the supervisor.
        sup.stop();
        drop(sup);
    }
    if let Some(w) = &watch {
        // No renewal after this point. The renewer lets go of the store.
        w.stop_renewal();
    }
    let _ = std::fs::remove_file(&socket_path);
    // End every connection task, so this is the runtime's last reference.
    tokio_rt.shutdown_timeout(Duration::from_secs(5));
    drop(watch);
    close_store(runtime, signalled)
}
