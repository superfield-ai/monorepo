//! `ccsd`: runs the core's local Unix socket daemon.
//!
//! ```text
//! ccsd --socket PATH --allow-uid UID [--allow-uid UID ...] [--frame-deadline-ms MS]
//!      [--profile development|hardened] [--service-uid UID]
//!      [--store DIR (--store-id HEX32 | --create-store) [--kek-dir DIR]
//!       [--admin UID ...] [--responder UID ...] [--pg-broker UID=PROVIDER ...]
//!       [--http-adapter FILE ...] [--pg-workload FILE ...] [--pg-broker-bin PATH]
//!       [--proxy-workload FILE ...] [--rotation-provider PROVIDER ...]
//!       [--proxy-bin PATH] [--fastenv FILE]
//!       [--monitor FILE ...] [--monitor-bin PATH] [--monitor-restart-ms MS]
//!       [--audit-shipper FILE [--audit-shipper-bin PATH] [--receipt-issuer-key HEX32:HEX64 ...]]
//!       [--mcp-peer UID ...]]
//!      [--typed-sign FILE]
//! ```
//!
//! `--profile` defaults to `development`. `hardened` is refused by name on
//! macOS (no isolation parity). On Linux it runs the isolation controls of
//! `ccsd_core::install` first, needs `--store` and `--service-uid`, and aborts
//! naming every control that fails (ADR 0030). It never falls back to development.
//! On macOS the daemon runs the development convenience mode only: it prints a
//! banner saying so, uses `LOCAL_PEERCRED` through `ccsd-peercred` and the
//! software-sealed development vault, and refuses `--pg-workload`,
//! `--proxy-workload`, `--monitor` and `--fastenv` by name
//! (`ccsd_core::platform`). That mode is built and tested on Linux with a fake
//! host and has not been run on a Mac.
//!
//! At least one `--allow-uid` is required; there is no default peer. The
//! daemon removes its socket file on SIGINT or SIGTERM.
//!
//! Without `--store` the daemon serves only `Ping` and the key messages, and
//! answers every control message `Unavailable`. With `--store` it attaches a
//! [`Runtime`] built from these flags and nothing else
//! (`ccsd/docs/architecture.md`, "The daemon's runtime configuration"):
//!
//! * `--store DIR` is the core-owned store directory: journal, denial latch
//!   and vault. It must be owned by this process's UID with no group or other
//!   access (ADR 0005, "core-only permissions").
//! * `--store-id HEX32` opens an existing store and must name it. A store
//!   that does not exist, or has another ID, refuses to start.
//! * `--create-store` creates a new store, with a store ID from the OS CSPRNG
//!   (ADR 0005, step 1), and prints the ID. It refuses when a store exists.
//!   Opening and creating are never implied, so a wrong path never becomes a
//!   fresh store with no denials (ADR 0010).
//! * `--checkpoint-socket SOCKET --checkpoint-key HEX64
//!   [--checkpoint-publisher-seed-file F] [--checkpoint-hardened]`
//!   (hardened needs the publisher seed: every publish is signed, ADR 0031)
//!   publishes a signed checkpoint to the external `ccsd-checkpoint-store`
//!   after every vault commit (ADR 0031). The key is the verifier's public
//!   key. A backup is refused while the last commit is unpublished.
//! * `--seal-service SOCKET` keeps the KEK in the separate `ccsd-seal-service`
//!   process (ADR 0022, profile `operator-seal-local`, not hardened). Core then
//!   holds no KEK and never falls back to a local key. Restore and migration
//!   import are refused under it.
//! * `--kek-dir DIR` holds the software-sealed development KEK (ADR 0005).
//!   The default is `DIR/kek`. `VaultInit` creates the KEK there.
//! * `--admin UID` may apply policy, initialize the vault and store secrets.
//! * `--responder UID` may deny and confirm reconciliation (ADR 0010).
//! * `--mcp-peer UID` is the UID of the optional MCP interface process
//!   (`ccsd-mcp`, ADR 0016). Core then answers that UID three messages only and
//!   audits every call. Off unless given. The UID may not be an `--admin`, a
//!   `--responder` or a broker.
//! * `--pg-broker UID=PROVIDER` trusts that kernel UID as the Postgres
//!   static-key broker of that one provider identity (ADR 0013).
//! * `--http-adapter FILE` registers one static-key HTTP adapter for an HTTP
//!   broker UID (ADR 0008, ADR 0009; `ccsd_core::http_adapter`). FILE is a JSON
//!   document: `broker_uid`, `provider`, `name`, `methods`, `auth_header`,
//!   optional `auth_prefix` and `max_body`. The daemon trusts `broker_uid` as
//!   the HTTP broker of that one provider identity (`cfg.brokers`) and
//!   declares the adapter for it (`cfg.adapters`), never as a Postgres
//!   provider. Core authorizes an HTTP proxy request only for such a broker.
//!   Its `name` must equal the `adapter` of any `--proxy-workload` that runs
//!   as that UID. The file has no field for a credential: the proxy gets it
//!   from core over `ReleaseToBroker`. A broker UID that is root, is not an
//!   `--allow-uid`, is also a `--pg-broker` or another `--http-adapter` UID,
//!   or a provider that is also a `--pg-broker` provider, an invalid adapter
//!   spec, or a repeated adapter name is refused at start.
//! * `--pg-workload FILE` configures one workload whose `ccsd-pg-broker` this
//!   daemon starts and supervises (ADR 0013, "Broker supervision";
//!   `ccsd_core::broker_supervisor`). FILE is a JSON document with the
//!   broker's flags: `workload`, `workload_uid`, `broker_uid`, optional
//!   `broker_gid`, `socket_dir`, `socket_number`, `upstream`, `path`,
//!   `database`, `role`, optional `scopes`, `upstream_tls_ca`,
//!   `upstream_tls_name` and `channel_binding`. Its `broker_uid` must be a
//!   `--pg-broker` UID. The broker starts when core binds a session for the
//!   workload's UID and the service ID `ccsd-ctl session bind --workload`
//!   derives from its name, and restarts when it exits. The daemon starts it
//!   as the broker UID only when it runs as that UID or holds `CAP_SETUID` and
//!   `CAP_SETGID`; otherwise it refuses to start, naming the capabilities.
//!   An optional `fastenv_service` names the fastenv service label the
//!   workload runs as. Then only a `WatcherSessionBind` of that fastenv
//!   service starts the broker, and it needs `--fastenv`.
//! * `--rotation-provider PROVIDER` allows the manual rotation job (ADR 0007,
//!   wire types 102 to 110) for secrets of that provider identity. It fills
//!   `Config::rotation_providers`. Repeatable. PROVIDER must be the provider of
//!   a `--pg-broker` or an `--http-adapter` UID, the broker that carries the
//!   rotation's provider effects, or the daemon refuses to start. Without it
//!   every rotation is refused `Unsupported`. Starting, advancing and
//!   aborting a job also needs an `--admin` UID and a typed `Rotate` policy
//!   rule. Only the provider's broker UID polls orders and reports.
//! * `--rotation-adapter PROVIDER=NAME` names the adapter of a
//!   `--rotation-provider` by its coverage-list name. Unknown names are
//!   refused. A schedule runs only for an adapter with stage, canary, retire.
//! * `--rotation-schedule FILE` is one scheduled rotation (ADR 0007), JSON:
//!   `id`, `path`, `actor_uid` (an `--admin`), `anchor`, `interval_secs`,
//!   `window_secs`, `max_retries`, `job_deadline_secs`, `overlap_secs`.
//!   Repeatable. The daemon ticks them every `--rotation-tick-ms` (default
//!   30000, at least 50) under typed policy. See `ccsd-ctl rotation schedules`.
//! * `--pg-broker-bin PATH` is the broker program. The default is
//!   `ccsd-pg-broker` next to this executable.
//! * `--proxy-workload FILE` configures one workload whose `ccsd-proxy` this
//!   daemon starts and supervises, one per bound session, as `--pg-workload`
//!   does for the broker (ADR 0009; `ccsd_core::broker_supervisor`,
//!   `ccsd_core::proxy_workload`). FILE is a JSON document with the proxy's
//!   flags: `workload`, `workload_uid`, `broker_uid`, optional `broker_gid`,
//!   `listen` (IP:PORT, a fixed port), `ca_out`, `upstream_ca`, `path`,
//!   `adapter`, `auth_header`, optional `auth_prefix`, `methods`,
//!   `allowed_destinations`, optional `scopes`, `max_body`, `read_deadline_ms`,
//!   `monitor_socket` and `fastenv_service`. It has no field for a credential:
//!   the proxy gets it from core over `ReleaseToBroker`. Its `broker_uid` must
//!   be a `--pg-broker UID=PROVIDER` UID, the daemon's one list of brokers by
//!   provider identity. A broker UID the daemon cannot start a process as is
//!   refused at start, naming the UID.
//! * `--proxy-bin PATH` is the proxy program. The default is `ccsd-proxy` next
//!   to this executable.
//! * `--monitor FILE` registers one mandatory monitored source and has this
//!   daemon start and supervise its `ccsd-monitor` process under the monitor
//!   UID (ADR 0006; `ccsd_core::monitor_supervisor`). FILE is a JSON document:
//!   `source`, `uid`, optional `gid`, `kind` (`file` or `spool`), `path`,
//!   `fingerprint_key_file`, and optional `known_secrets_file` and `poll_ms`.
//!   Its `uid` becomes a monitor UID core authorizes and must be an
//!   `--allow-uid`. The source is mandatory: until its monitor has reported
//!   healthy, and whenever the monitor is down, a new activation is refused.
//!   A monitor that exits is started again after `--monitor-restart-ms`
//!   (default 250, doubling to 10000), and the daemon reports the source
//!   unavailable the moment it sees the exit. The daemon starts the monitor
//!   as that UID only when it runs as it or holds `CAP_SETUID` and
//!   `CAP_SETGID` (and `gid` is given); otherwise it refuses to start.
//! * `--monitor-bin PATH` is the monitor program. The default is
//!   `ccsd-monitor` next to this executable.
//! * `--audit-shipper FILE` starts and supervises `ccsd-audit-shipper` under the
//!   UID in FILE (JSON: `uid`, `gid`, `sink_socket`, `verifier_socket`,
//!   `poll_ms`; ADR 0024). `--receipt-issuer-key KEYID:PUBKEY` pins a receipt
//!   issuer. With one, only a verified signed receipt advances the
//!   acknowledged sequence, and `--profile hardened` needs one. Without one the
//!   shipper's own acknowledgement is trusted, declared in the audit stream.
//!   After 60 s without a valid receipt new grants and proxy use are refused.
//! * `--fastenv FILE` enrolls fastenv's socket, the watcher's token and the
//!   receipt issuer key (`ccsd_core::fastenv_watch`, feature
//!   `ccsd-daemon-renews-from-fastenv`). FILE is a JSON document with
//!   `socket`, `peer_uid`, `token_file`, `receipt_key_file`, `domain`,
//!   `audience`, `issuer_id` and `key_epoch`. A missing or foreign socket,
//!   token or key is refused by name before the store opens. With it the
//!   daemon serves `WatcherSessionBind` and runs a renewal thread that renews
//!   every session the watcher bound, every 20 seconds, while fastenv shows
//!   its exact incarnation running and core allows it. The daemon rereads
//!   `token_file` every second and adopts a changed token only when it grants
//!   the watcher's three ops and nothing else and fastenv admits it from this
//!   process (feature `ccsd-refreshes-fastenv-token-end-to-end`): the
//!   operator issues it to this pid after start, and again before it ends.
//!   Each adoption, refusal and end is one stderr line.
//!
//! No flag has a default that grants anything. A new store has no policy, no
//! vault and no secret, and every grant needs a policy an `--admin` applied.
//! Without `--http-adapter` no HTTP adapter is registered, so an HTTP proxy
//! request is refused `NoAdapter`. Without `--monitor` no source is registered and no monitor
//! runs. A role UID must also be an `--allow-uid`. Every
//! refusal to start names the flag it is about and exits with status 2.
//!
//! On SIGINT or SIGTERM the daemon stops accepting, ends its connections and
//! writes the store's clean-shutdown marker. A store left unclean starts in
//! `ReconcileRequired` next time, and a responder must confirm it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use ccsd_core::binding::BindingIntent;
use ccsd_core::broker_supervisor::{
    launch_path, valid_workload_name, Programs, Supervisor, Target, WorkloadBroker,
};
use ccsd_core::daemon::{BoundSession, Config, Daemon, DEFAULT_FRAME_DEADLINE};
use ccsd_core::fastenv_watch;
use ccsd_core::http_adapter::{http_adapter_from_file, HttpAdapter};
use ccsd_core::monitor_supervisor::{
    launch_path as monitor_launch_path, spec_from_file, MonitorSpec, MonitorSupervisor,
    RESTART_BACKOFF_MIN,
};
use ccsd_core::platform::{self, check_store_dir, Host, Profile};
use ccsd_core::proxy_workload::{proxy_workload_from_file, ProxyWorkload};
use ccsd_core::rotation_timer::{
    rotation_adapter_arg, rotation_schedules_from, rotation_tick_arg, RotationTimer,
    DEFAULT_TICK_PERIOD,
};
use ccsd_core::runtime::{
    system_clock, Config as RuntimeConfig, Refusal, RotationSchedule, Runtime, State,
    STATIC_RELEASE_PROVIDER,
};
use ccsd_core::shipper::{sibling_bin, AuditShipArgs, ShipperSupervisor};
use serde::Deserialize;
use tokio::signal::unix::{signal, SignalKind};
#[path = "ccsd/args.rs"]
mod args;
use args::*;

fn refusal_name(r: &Refusal) -> String {
    match r {
        Refusal::WrongStore => "--store-id does not name the store in --store".into(),
        Refusal::Unavailable => {
            "its journal, latch, vault or KEK could not be read or created".into()
        }
        other => format!("{other:?}"),
    }
}

/// Builds the runtime the flags describe, or the reason it cannot start.
fn open_runtime(
    mut s: StoreArgs,
) -> Result<(Runtime, Vec<WorkloadBroker>, Option<PathBuf>), String> {
    let workloads = std::mem::take(&mut s.workloads);
    let bin = s.broker_bin.take();
    s.fastenv = None;
    open_store(s).map(|rt| (rt, workloads, bin))
}

/// Fills the broker table and the adapter table from the flags. Each HTTP
/// broker UID is a configured broker of its provider, and its adapter is
/// declared for that provider. It is never a Postgres provider.
fn fill_brokers(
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

fn open_store(s: StoreArgs) -> Result<Runtime, String> {
    let create = s.mode == StoreMode::Create;
    check_store_dir(&s.dir, create)?;
    let store_id = match s.mode {
        StoreMode::Open(id) => id,
        StoreMode::Create => {
            let mut id = [0u8; 16];
            getrandom::fill(&mut id).map_err(|e| format!("no CSPRNG for a store ID: {e}"))?;
            id
        }
    };
    let mut cfg = RuntimeConfig::new(&s.dir, store_id);
    if let Some(k) = s.kek_dir {
        cfg.kek_dir = k;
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
        let mut remote = ccsd_core::checkpoint::RemoteCheckpointStore::new(&sock);
        if let Some(p) = seed {
            remote = remote.with_publisher(std::sync::Arc::new(
                ccsd_core::checkpoint::load_publisher_signer(&p)?,
            ));
        }
        cfg.checkpoint = Some(ccsd_core::checkpoint::CheckpointSetup {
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
             a responder must send ConfirmReconcile",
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
fn default_broker_bin() -> Result<PathBuf, String> {
    sibling_bin("ccsd-pg-broker", "--pg-broker-bin")
}

fn default_proxy_bin() -> Result<PathBuf, String> {
    sibling_bin("ccsd-proxy", "--proxy-bin")
}

fn default_monitor_bin() -> Result<PathBuf, String> {
    sibling_bin("ccsd-monitor", "--monitor-bin")
}

/// Serves until a signal or an accept error. Returns whether it ended on a signal.
async fn serve(daemon: Daemon) -> bool {
    let (mut sigint, mut sigterm) = match (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) {
        (Ok(i), Ok(t)) => (i, t),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("ccsd: cannot install signal handlers: {e}");
            return false;
        }
    };
    tokio::select! {
        result = daemon.run() => {
            if let Err(e) = result {
                eprintln!("ccsd: accept failed: {e}");
            }
            false
        }
        _ = sigint.recv() => true,
        _ = sigterm.recv() => true,
    }
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("ccsd: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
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
        .map(|p| ccsd_core::identity_gateway::GatewayConfig::load(std::path::Path::new(p)));
    eprintln!(
        "ccsd: {}",
        ccsd_core::identity_gateway::status_line(remote.as_ref())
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
    let mut proxy_plan: Option<(Vec<ProxyWorkload>, PathBuf)> = None;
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
    let mut monitor_plan: Option<(Vec<MonitorSpec>, PathBuf, Duration)> = None;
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
    let enrolled = match args.store.as_ref().and_then(|s| s.fastenv.clone()) {
        Some(f) => match fastenv_watch::enroll(&f, system_clock()) {
            Ok(e) => {
                if !e.has_token() {
                    eprintln!(
                        "ccsd: --fastenv: token_file holds no fastenv token yet; the watcher \
                         binds nothing until the operator writes one issued to pid {}",
                        std::process::id()
                    );
                }
                Some(e.with_log(Arc::new(|l: &str| eprintln!("ccsd: {l}"))))
            }
            Err(e) => {
                eprintln!("ccsd: {e}");
                return ExitCode::from(2);
            }
        },
        None => None,
    };
    let tick_plan = args
        .store
        .as_ref()
        .filter(|s| !s.rotation_schedules.is_empty())
        .map(|s| s.rotation_tick);
    let (runtime, workloads, _) = match args.store.map(open_runtime).transpose() {
        Ok(Some((rt, w, b))) => (Some(Arc::new(rt)), w, b),
        Ok(None) => (None, Vec::new(), None),
        Err(e) => {
            eprintln!("ccsd: {e}");
            return ExitCode::from(2);
        }
    };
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
    let socket_path = args.daemon.socket_path.clone();
    let typed_sign = match args.typed_sign.as_deref() {
        None => None,
        Some(file) => match ccsd_core::typed_sign::TypedSigner::from_file(file) {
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
    let daemon = match typed_sign {
        Some(t) => daemon.with_typed_signer(Arc::new(t)),
        None => daemon,
    };
    let daemon = match &runtime {
        Some(rt) => daemon.with_runtime(Arc::clone(rt)),
        None => daemon,
    };
    // The renewal thread starts with the runtime, before the first bind.
    let watch = match (enrolled, &runtime) {
        (Some(e), Some(rt)) => match e.start(Arc::clone(rt), fastenv_watch::RENEW_PERIOD) {
            Ok(w) => Some(Arc::new(w)),
            Err(e) => {
                eprintln!("ccsd: --fastenv: cannot start the renewal thread: {e}");
                let _ = std::fs::remove_file(&socket_path);
                return ExitCode::FAILURE;
            }
        },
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
    let signalled = tokio_rt.block_on(serve(daemon));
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
    let mut code = if signalled {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    };
    if let Some(rt) = runtime {
        match Arc::try_unwrap(rt) {
            Ok(rt) => match rt.shutdown_clean() {
                Ok(()) => eprintln!("ccsd: store closed cleanly"),
                Err(refused) => eprintln!("ccsd: store left for reconciliation: {:?}", refused.why),
            },
            Err(_) => {
                eprintln!("ccsd: a connection still held the store; it is left unclean");
                code = ExitCode::FAILURE;
            }
        }
    }
    code
}

#[cfg(test)]
#[path = "ccsd/tests.rs"]
mod tests;
