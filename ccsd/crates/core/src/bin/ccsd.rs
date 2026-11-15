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

const USAGE: &str = "usage: ccsd --socket PATH --allow-uid UID [--allow-uid UID ...] \
[--frame-deadline-ms MS] [--profile development|hardened] [--store DIR (--store-id HEX32 | --create-store) [--kek-dir DIR] [--seal-service SOCKET [--seal-service-uid UID] [--seal-service-key HEX64]] \
[--admin UID ...] [--responder UID ...] [--pg-broker UID=PROVIDER ...] \
[--pg-workload FILE ...] [--pg-broker-bin PATH] [--proxy-workload FILE ...] [--rotation-provider PROVIDER ...] \
[--proxy-bin PATH] [--fastenv FILE] [--monitor FILE ...] [--monitor-bin PATH] [--monitor-restart-ms MS] \
[--audit-shipper FILE [--audit-shipper-bin PATH] [--receipt-issuer-key HEX32:HEX64 ...]] \
[--checkpoint-socket SOCKET --checkpoint-key HEX64 [--checkpoint-publisher-seed-file F] [--checkpoint-hardened]] \
[--mcp-peer UID ...]] [--typed-sign FILE] [--remote-identity FILE]";

/// Longest provider identity accepted on the command line.
const MAX_PROVIDER_LEN: usize = 128;

/// How the store is reached: an existing one by its ID, or a new one.
#[derive(Debug, PartialEq, Eq)]
enum StoreMode {
    Open([u8; 16]),
    Create,
}

/// The runtime half of the configuration, present only with `--store`.
#[derive(Debug, PartialEq, Eq)]
struct StoreArgs {
    dir: PathBuf,
    mode: StoreMode,
    kek_dir: Option<PathBuf>,
    /// The operator seal service's socket (ADR 0022).
    seal_service: Option<PathBuf>,
    /// Who core accepts behind the seal socket (ADR 0038).
    seal_peer: ccsd_core::operator_seal::SealPeer,
    admins: BTreeSet<u32>,
    responders: BTreeSet<u32>,
    /// UIDs of the optional MCP interface (ADR 0016).
    mcp_peers: BTreeSet<u32>,
    /// Broker UID to the one Postgres provider identity it serves.
    pg_brokers: BTreeMap<u32, String>,
    /// Static-key HTTP adapters, one per HTTP broker UID.
    http_adapters: Vec<HttpAdapter>,
    /// Provider identities whose rotation job is allowed (ADR 0007).
    rotation_providers: BTreeSet<String>,
    rotation_adapters: BTreeMap<String, String>,
    /// Scheduled rotations and their tick period.
    rotation_schedules: Vec<RotationSchedule>,
    rotation_tick: Duration,
    #[cfg(feature = "test-defeat-schedule-window")]
    defeat_schedule_window: bool,
    /// Test-only: skip the administrator and `Rotate` check of `RotationStart`.
    #[cfg(feature = "test-defeat-rotation-policy")]
    defeat_rotation_policy: bool,
    #[cfg(feature = "test-defeat-rotation-vault-flip")]
    defeat_rotation_vault_flip: bool,
    #[cfg(feature = "test-defeat-rotation-log")]
    defeat_rotation_log: bool,
    /// Writer fencing of a recovered store (ADR 0027).
    fencing: Option<ccsd_core::runtime::FencingSetup>,
    /// The external checkpoint store socket, the verifier's public key and
    /// whether a restore takes freshness from the store only (ADR 0031).
    checkpoint: Option<(PathBuf, [u8; 32], bool, Option<PathBuf>)>,
    #[cfg(feature = "test-defeat-fence-gate")]
    defeat_fence_gate: bool,
    #[cfg(feature = "test-defeat-seal-erase-quorum")]
    defeat_seal_erase_quorum: bool,
    #[cfg(feature = "test-defeat-seal-fallback")]
    defeat_seal_fallback: bool,
    /// Workloads whose broker this daemon starts and supervises.
    workloads: Vec<WorkloadBroker>,
    /// The broker program, when not the default.
    broker_bin: Option<PathBuf>,
    /// Workloads whose proxy this daemon starts and supervises.
    proxy_workloads: Vec<ProxyWorkload>,
    /// The proxy program, when not the default.
    proxy_bin: Option<PathBuf>,
    /// The fastenv enrollment file.
    fastenv: Option<PathBuf>,
    /// Mandatory sources this daemon runs a monitor for.
    monitors: Vec<MonitorSpec>,
    /// The monitor program, when not the default.
    monitor_bin: Option<PathBuf>,
    /// First wait before a monitor that exited is started again.
    monitor_restart: Duration,
    /// The audit shipper, the pinned receipt issuer keys (ADR 0024).
    audit: AuditShipArgs,
}

/// One `--pg-workload` file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkloadFile {
    workload: String,
    workload_uid: u32,
    broker_uid: u32,
    #[serde(default)]
    broker_gid: Option<u32>,
    socket_dir: PathBuf,
    socket_number: u16,
    upstream: String,
    path: String,
    database: String,
    role: String,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    upstream_tls_ca: Option<PathBuf>,
    #[serde(default)]
    upstream_tls_name: Option<String>,
    #[serde(default)]
    channel_binding: Option<String>,
    #[serde(default)]
    fastenv_service: Option<String>,
}

/// Reads and checks one `--pg-workload` file.
fn workload_from(file: &str) -> Result<WorkloadBroker, String> {
    let bad = |e: String| format!("--pg-workload {file:?}: {e}");
    let text = std::fs::read_to_string(file).map_err(|e| bad(e.to_string()))?;
    let w: WorkloadFile = serde_json::from_str(&text).map_err(|e| bad(e.to_string()))?;
    if !valid_workload_name(&w.workload) {
        return Err(bad(format!(
            "invalid workload name {:?} (1 to 128 of A-Z a-z 0-9 - _ .)",
            w.workload
        )));
    }
    if w.workload_uid == 0 {
        return Err(bad("workload_uid is never root (0)".into()));
    }
    if w.broker_uid == 0 {
        return Err(bad("broker_uid is never root (0)".into()));
    }
    if w.broker_gid == Some(0) {
        return Err(bad("broker_gid is never root (0)".into()));
    }
    if w.upstream.parse::<std::net::SocketAddr>().is_err() {
        return Err(bad(format!(
            "upstream must be IP:PORT, got {:?}",
            w.upstream
        )));
    }
    if !w.socket_dir.is_absolute() {
        return Err(bad("socket_dir must be an absolute path".into()));
    }
    if w.upstream_tls_ca.is_some() != w.upstream_tls_name.is_some() {
        return Err(bad(
            "upstream_tls_ca and upstream_tls_name go together".into()
        ));
    }
    if let Some(b) = &w.channel_binding {
        if b != "prefer" && b != "require" {
            return Err(bad(format!(
                "channel_binding must be prefer or require, got {b:?}"
            )));
        }
    }
    if let Some(l) = &w.fastenv_service {
        if !valid_workload_name(l) {
            return Err(bad(format!(
                "invalid fastenv_service {l:?} (1 to 128 of A-Z a-z 0-9 - _ .)"
            )));
        }
    }
    let n = w.scopes.len();
    let scopes: BTreeSet<String> = w.scopes.into_iter().collect();
    if scopes.len() != n {
        return Err(bad("scopes repeats a member".into()));
    }
    Ok(WorkloadBroker {
        workload: w.workload,
        workload_uid: w.workload_uid,
        broker_uid: w.broker_uid,
        broker_gid: w.broker_gid,
        socket_dir: w.socket_dir,
        socket_number: w.socket_number,
        upstream: w.upstream,
        path: w.path,
        database: w.database,
        role: w.role,
        scopes,
        upstream_tls_ca: w.upstream_tls_ca,
        upstream_tls_name: w.upstream_tls_name,
        channel_binding: w.channel_binding,
        fastenv_service: w.fastenv_service,
    })
}

struct Args {
    daemon: Config,
    store: Option<StoreArgs>,
    profile: Profile,
    /// The `--typed-sign` file (ADR 0018). Typed signing is off without it.
    typed_sign: Option<String>,
    /// `--remote-identity`: the ADR 0003 gate config. Remote identity is
    /// disabled without a complete one, and the start says so.
    remote_identity: Option<String>,
    /// `--service-uid`: the service user the hardened install check expects.
    service_uid: Option<u32>,
}

/// The flags this run uses that need Linux isolation.
fn linux_only_flags(args: &Args) -> Vec<&'static str> {
    let mut v = Vec::new();
    if let Some(s) = &args.store {
        for (present, flag) in [
            (!s.workloads.is_empty(), "--pg-workload"),
            (!s.proxy_workloads.is_empty(), "--proxy-workload"),
            (!s.monitors.is_empty(), "--monitor"),
            (s.fastenv.is_some(), "--fastenv"),
        ] {
            if present {
                v.push(flag);
            }
        }
    }
    v
}

/// Refuses what this host cannot serve, before anything is touched.
fn check_host(host: Host, args: &Args) -> Result<(), String> {
    platform::check_profile(host, args.profile)?;
    platform::check_linux_only(host, &linux_only_flags(args))?;
    if args.profile == Profile::Hardened {
        hardened_install_check(args)?;
    }
    Ok(())
}

/// Hardened startup: every isolation control must hold, or this names the ones
/// that do not. The caller exits, so the daemon never runs as development.
fn hardened_install_check(args: &Args) -> Result<(), String> {
    let store = args
        .store
        .as_ref()
        .ok_or("hardened startup aborted: --profile hardened needs --store")?;
    let service_uid = args.service_uid.ok_or(
        "hardened startup aborted: core-service-uids: --profile hardened needs --service-uid",
    )?;
    ccsd_core::install::make_non_dumpable();
    let facts = ccsd_core::install::RealFacts;
    let spec = ccsd_core::install::Spec {
        core_uid: ccsd_core::install::HostFacts::euid(&facts),
        service_uid,
        store_dir: store.dir.clone(),
        socket: std::path::absolute(&args.daemon.socket_path)
            .unwrap_or_else(|_| args.daemon.socket_path.clone()),
    };
    ccsd_core::install::enforce(&spec, &facts)
}

/// Who core accepts behind `--seal-service` (ADR 0038). The hardened profile
/// takes the UID from `--service-uid` and requires the pinned service key.
/// Elsewhere the UID is `--seal-service-uid` or this process's own, and the
/// key is optional.
fn seal_peer_of(
    profile: Profile,
    service_uid: Option<u32>,
    has_service: bool,
    uid: Option<u32>,
    key: Option<[u8; 32]>,
) -> Result<ccsd_core::operator_seal::SealPeer, String> {
    use ccsd_core::operator_seal::SealPeer;
    if !has_service {
        if uid.is_some() || key.is_some() {
            return Err("--seal-service-uid and --seal-service-key need --seal-service".into());
        }
        return Ok(SealPeer::own());
    }
    if profile == Profile::Hardened {
        let svc = service_uid
            .ok_or("hardened startup aborted: --profile hardened needs --service-uid")?;
        if uid.is_some_and(|u| u != svc) {
            return Err("--seal-service-uid differs from --service-uid".into());
        }
        let key = key.ok_or(
            "hardened startup aborted: seal-service-authenticated: --seal-service needs \
             --seal-service-key (the service's pinned public key)",
        )?;
        return Ok(SealPeer {
            uid: svc,
            key: Some(key),
        });
    }
    Ok(SealPeer {
        uid: uid.unwrap_or_else(|| SealPeer::own().uid),
        key,
    })
}

fn uid(flag: &str, v: &str) -> Result<u32, String> {
    v.parse().map_err(|_| format!("{flag}: invalid UID {v:?}"))
}

fn hex16(flag: &str, v: &str) -> Result<[u8; 16], String> {
    let bad = || format!("{flag} must be 32 hex digits");
    if v.len() != 32 || !v.is_ascii() {
        return Err(bad());
    }
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&v[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

fn hex32(flag: &str, v: &str) -> Result<[u8; 32], String> {
    let bad = || format!("{flag} must be 64 hex digits");
    if v.len() != 64 || !v.is_ascii() {
        return Err(bad());
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&v[2 * i..2 * i + 2], 16).map_err(|_| bad())?;
    }
    Ok(out)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn valid_provider(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= MAX_PROVIDER_LEN
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut socket_path = None;
    let mut allowed_uids = BTreeSet::new();
    let mut frame_deadline = DEFAULT_FRAME_DEADLINE;
    let mut store_dir: Option<PathBuf> = None;
    let mut store_id = None;
    let mut create_store = false;
    let mut kek_dir = None;
    let mut seal_service = None;
    let mut seal_service_uid: Option<u32> = None;
    let mut seal_service_key: Option<[u8; 32]> = None;
    let mut admins = BTreeSet::new();
    let mut responders = BTreeSet::new();
    let mut mcp_peers = BTreeSet::new();
    let mut pg_brokers = BTreeMap::new();
    let mut http_adapters: Vec<HttpAdapter> = Vec::new();
    let mut rotation_providers: BTreeSet<String> = BTreeSet::new();
    let mut rotation_adapters: BTreeMap<String, String> = BTreeMap::new();
    let mut schedule_files: Vec<String> = Vec::new();
    let mut rotation_tick = DEFAULT_TICK_PERIOD;
    #[cfg(feature = "test-defeat-schedule-window")]
    let mut defeat_schedule_window = false;
    #[cfg(feature = "test-defeat-rotation-policy")]
    let mut defeat_rotation_policy = false;
    #[cfg(feature = "test-defeat-rotation-vault-flip")]
    let mut defeat_rotation_vault_flip = false;
    #[cfg(feature = "test-defeat-rotation-log")]
    let mut defeat_rotation_log = false;
    let mut fencing_file: Option<PathBuf> = None;
    let mut checkpoint_socket: Option<PathBuf> = None;
    let mut checkpoint_key: Option<[u8; 32]> = None;
    let mut checkpoint_hardened = false;
    let mut checkpoint_publisher: Option<PathBuf> = None;
    #[cfg(feature = "test-defeat-fence-gate")]
    let mut defeat_fence_gate = false;
    #[cfg(feature = "test-defeat-seal-erase-quorum")]
    let mut defeat_seal_erase_quorum = false;
    #[cfg(feature = "test-defeat-seal-fallback")]
    let mut defeat_seal_fallback = false;
    let mut workloads: Vec<WorkloadBroker> = Vec::new();
    let mut broker_bin = None;
    let mut proxy_workloads: Vec<ProxyWorkload> = Vec::new();
    let mut proxy_bin = None;
    let mut fastenv = None;
    let mut monitors: Vec<MonitorSpec> = Vec::new();
    let mut monitor_bin = None;
    let mut monitor_restart = RESTART_BACKOFF_MIN;
    let mut typed_sign = None;
    let mut remote_identity = None;
    let mut audit = AuditShipArgs::default();
    let mut profile = Profile::default();
    let mut service_uid = None;
    // Flags that only mean something with a store, to name them if it is missing.
    let mut store_flags: Vec<&'static str> = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--socket" => socket_path = Some(PathBuf::from(value()?)),
            "--profile" => profile = Profile::parse(&value()?)?,
            "--service-uid" => service_uid = Some(uid("--service-uid", &value()?)?),
            "--allow-uid" => {
                allowed_uids.insert(uid("--allow-uid", &value()?)?);
            }
            "--frame-deadline-ms" => {
                let v = value()?;
                let ms: u64 = v.parse().map_err(|_| format!("invalid deadline {v:?}"))?;
                if ms == 0 {
                    return Err("--frame-deadline-ms must be positive".into());
                }
                frame_deadline = Duration::from_millis(ms);
            }
            "--store" => {
                if store_dir.is_some() {
                    return Err("--store is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--store needs a directory".into());
                }
                store_dir = Some(PathBuf::from(v));
            }
            "--store-id" => {
                if store_id.is_some() {
                    return Err("--store-id is given twice".into());
                }
                store_id = Some(hex16("--store-id", &value()?)?);
                store_flags.push("--store-id");
            }
            "--create-store" => {
                create_store = true;
                store_flags.push("--create-store");
            }
            "--kek-dir" => {
                if kek_dir.is_some() {
                    return Err("--kek-dir is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--kek-dir needs a directory".into());
                }
                kek_dir = Some(PathBuf::from(v));
                store_flags.push("--kek-dir");
            }
            "--seal-service" => {
                if seal_service.is_some() {
                    return Err("--seal-service is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--seal-service needs a socket path".into());
                }
                seal_service = Some(PathBuf::from(v));
                store_flags.push("--seal-service");
            }
            "--seal-service-uid" => {
                seal_service_uid = Some(uid("--seal-service-uid", &value()?)?);
                store_flags.push("--seal-service-uid");
            }
            "--seal-service-key" => {
                seal_service_key = Some(hex32("--seal-service-key", &value()?)?);
                store_flags.push("--seal-service-key");
            }
            "--admin" => {
                admins.insert(uid("--admin", &value()?)?);
                store_flags.push("--admin");
            }
            "--responder" => {
                responders.insert(uid("--responder", &value()?)?);
                store_flags.push("--responder");
            }
            "--typed-sign" => {
                typed_sign = Some(value()?);
            }
            "--remote-identity" => {
                remote_identity = Some(value()?);
            }
            "--mcp-peer" => {
                mcp_peers.insert(uid("--mcp-peer", &value()?)?);
                store_flags.push("--mcp-peer");
            }
            "--pg-broker" => {
                let v = value()?;
                let (u, provider) = v
                    .split_once('=')
                    .ok_or_else(|| format!("--pg-broker must be UID=PROVIDER, got {v:?}"))?;
                let u = uid("--pg-broker", u)?;
                if u == 0 {
                    return Err("--pg-broker: a broker UID is never root (0)".into());
                }
                if !valid_provider(provider) {
                    return Err(format!(
                        "--pg-broker: invalid provider identity {provider:?} \
                         (1 to {MAX_PROVIDER_LEN} of A-Z a-z 0-9 - _ .)"
                    ));
                }
                if provider == STATIC_RELEASE_PROVIDER {
                    return Err(format!(
                        "--pg-broker: {STATIC_RELEASE_PROVIDER:?} is reserved for released \
                         static secrets"
                    ));
                }
                if pg_brokers.insert(u, provider.to_string()).is_some() {
                    return Err(format!(
                        "--pg-broker: UID {u} is given twice; a broker UID serves one provider"
                    ));
                }
                store_flags.push("--pg-broker");
            }
            "--http-adapter" => {
                let a = http_adapter_from_file(&value()?, STATIC_RELEASE_PROVIDER)?;
                if http_adapters.iter().any(|o| o.broker_uid == a.broker_uid) {
                    return Err(format!(
                        "--http-adapter: broker_uid {} is given twice; a broker UID serves \
                         one provider",
                        a.broker_uid
                    ));
                }
                if let Some(o) = http_adapters
                    .iter()
                    .find(|o| o.provider == a.provider && o.spec != a.spec)
                {
                    return Err(format!(
                        "--http-adapter: provider {:?} of broker_uid {} declares a different \
                         adapter than broker_uid {}; a provider has one adapter",
                        a.provider, a.broker_uid, o.broker_uid
                    ));
                }
                http_adapters.push(a);
                store_flags.push("--http-adapter");
            }
            "--rotation-provider" => {
                let v = value()?;
                if !valid_provider(&v) {
                    return Err(format!(
                        "--rotation-provider: invalid provider identity {v:?} \
                         (1 to {MAX_PROVIDER_LEN} of A-Z a-z 0-9 - _ .)"
                    ));
                }
                if !rotation_providers.insert(v.clone()) {
                    return Err(format!("--rotation-provider {v:?} is given twice"));
                }
                store_flags.push("--rotation-provider");
            }
            "--rotation-adapter" => {
                rotation_adapter_arg(&value()?, &mut rotation_adapters)?;
                store_flags.push("--rotation-adapter");
            }
            "--rotation-schedule" => {
                schedule_files.push(value()?);
                store_flags.push("--rotation-schedule");
            }
            "--rotation-tick-ms" => {
                rotation_tick = rotation_tick_arg(&value()?)?;
                store_flags.push("--rotation-tick-ms");
            }
            #[cfg(feature = "test-defeat-schedule-window")]
            "--test-defeat-schedule-window" => {
                defeat_schedule_window = true;
                store_flags.push("--test-defeat-schedule-window");
            }
            #[cfg(feature = "test-defeat-rotation-policy")]
            "--test-defeat-rotation-policy" => {
                defeat_rotation_policy = true;
                store_flags.push("--test-defeat-rotation-policy");
            }
            #[cfg(feature = "test-defeat-rotation-vault-flip")]
            "--test-defeat-rotation-vault-flip" => {
                defeat_rotation_vault_flip = true;
                store_flags.push("--test-defeat-rotation-vault-flip");
            }
            #[cfg(feature = "test-defeat-rotation-log")]
            "--test-defeat-rotation-log" => {
                defeat_rotation_log = true;
                store_flags.push("--test-defeat-rotation-log");
            }
            "--checkpoint-socket" => {
                checkpoint_socket = Some(PathBuf::from(value()?));
                store_flags.push("--checkpoint-socket");
            }
            "--checkpoint-key" => {
                checkpoint_key = Some(hex32("--checkpoint-key", &value()?)?);
                store_flags.push("--checkpoint-key");
            }
            "--checkpoint-publisher-seed-file" => {
                checkpoint_publisher = Some(PathBuf::from(value()?));
                store_flags.push("--checkpoint-publisher-seed-file");
            }
            "--checkpoint-hardened" => {
                checkpoint_hardened = true;
                store_flags.push("--checkpoint-hardened");
            }
            "--fencing-config" => {
                fencing_file = Some(PathBuf::from(value()?));
                store_flags.push("--fencing-config");
            }
            #[cfg(feature = "test-defeat-fence-gate")]
            "--test-defeat-fence-gate" => {
                defeat_fence_gate = true;
                store_flags.push("--test-defeat-fence-gate");
            }
            #[cfg(feature = "test-defeat-seal-erase-quorum")]
            "--test-defeat-seal-erase-quorum" => {
                defeat_seal_erase_quorum = true;
                store_flags.push("--test-defeat-seal-erase-quorum");
            }
            #[cfg(feature = "test-defeat-seal-fallback")]
            "--test-defeat-seal-fallback" => {
                defeat_seal_fallback = true;
                store_flags.push("--test-defeat-seal-fallback");
            }
            "--pg-workload" => {
                let w = workload_from(&value()?)?;
                if workloads.iter().any(|o| o.workload == w.workload) {
                    return Err(format!(
                        "--pg-workload: workload {:?} is given twice",
                        w.workload
                    ));
                }
                if workloads
                    .iter()
                    .any(|o| o.socket_dir == w.socket_dir && o.socket_number == w.socket_number)
                {
                    return Err(format!(
                        "--pg-workload: workload {:?} reuses another workload's endpoint",
                        w.workload
                    ));
                }
                workloads.push(w);
                store_flags.push("--pg-workload");
            }
            "--pg-broker-bin" => {
                if broker_bin.is_some() {
                    return Err("--pg-broker-bin is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--pg-broker-bin needs a path".into());
                }
                broker_bin = Some(PathBuf::from(v));
                store_flags.push("--pg-broker-bin");
            }
            "--proxy-workload" => {
                let w = proxy_workload_from_file(&value()?)?;
                if proxy_workloads.iter().any(|o| o.workload == w.workload) {
                    return Err(format!(
                        "--proxy-workload: workload {:?} is given twice",
                        w.workload
                    ));
                }
                if proxy_workloads.iter().any(|o| o.listen == w.listen) {
                    return Err(format!(
                        "--proxy-workload: workload {:?} reuses another workload's listen address",
                        w.workload
                    ));
                }
                proxy_workloads.push(w);
                store_flags.push("--proxy-workload");
            }
            "--proxy-bin" => {
                if proxy_bin.is_some() {
                    return Err("--proxy-bin is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--proxy-bin needs a path".into());
                }
                proxy_bin = Some(PathBuf::from(v));
                store_flags.push("--proxy-bin");
            }
            "--fastenv" => {
                if fastenv.is_some() {
                    return Err("--fastenv is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--fastenv needs a file".into());
                }
                fastenv = Some(PathBuf::from(v));
                store_flags.push("--fastenv");
            }
            "--monitor" => {
                let m = spec_from_file(&value()?)?;
                if monitors.iter().any(|o| o.source == m.source) {
                    return Err(format!("--monitor: source {:?} is given twice", m.source));
                }
                monitors.push(m);
                store_flags.push("--monitor");
            }
            "--monitor-bin" => {
                if monitor_bin.is_some() {
                    return Err("--monitor-bin is given twice".into());
                }
                let v = value()?;
                if v.is_empty() {
                    return Err("--monitor-bin needs a path".into());
                }
                monitor_bin = Some(PathBuf::from(v));
                store_flags.push("--monitor-bin");
            }
            "--monitor-restart-ms" => {
                monitor_restart = match value()?.parse::<u64>() {
                    Ok(ms) if ms > 0 => Duration::from_millis(ms),
                    _ => return Err("--monitor-restart-ms must be a positive number".into()),
                };
                store_flags.push("--monitor-restart-ms");
            }
            f if AuditShipArgs::is_flag(f) => store_flags.push(audit.take(f, &mut value)?),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    let socket_path = socket_path.ok_or("--socket is required")?;
    if allowed_uids.is_empty() {
        return Err("at least one --allow-uid is required".into());
    }
    let store = match store_dir {
        None => {
            if let Some(flag) = store_flags.first() {
                return Err(format!("{flag} needs --store"));
            }
            None
        }
        Some(dir) => {
            let mode = match (store_id, create_store) {
                (Some(id), false) => StoreMode::Open(id),
                (None, true) => StoreMode::Create,
                (Some(_), true) => {
                    return Err("--store-id and --create-store are exclusive: \
                                a new store's ID comes from the CSPRNG"
                        .into())
                }
                (None, false) => {
                    return Err(
                        "--store needs --store-id to open a store, or --create-store".into(),
                    )
                }
            };
            for (flag, uids) in [
                ("--admin", &admins),
                ("--responder", &responders),
                ("--mcp-peer", &mcp_peers),
            ] {
                if let Some(u) = uids.iter().find(|u| !allowed_uids.contains(u)) {
                    return Err(format!("{flag} UID {u} is not an --allow-uid"));
                }
            }
            if let Some(u) = mcp_peers.iter().find(|u| {
                admins.contains(u) || responders.contains(u) || pg_brokers.contains_key(u)
            }) {
                return Err(format!(
                    "--mcp-peer UID {u} is also an --admin, a --responder or a broker"
                ));
            }
            if let Some(u) = pg_brokers.keys().find(|u| !allowed_uids.contains(u)) {
                return Err(format!("--pg-broker UID {u} is not an --allow-uid"));
            }
            for a in &http_adapters {
                if !allowed_uids.contains(&a.broker_uid) {
                    return Err(format!(
                        "--http-adapter broker_uid {} is not an --allow-uid",
                        a.broker_uid
                    ));
                }
                if pg_brokers.contains_key(&a.broker_uid) {
                    return Err(format!(
                        "--http-adapter broker_uid {} is also a --pg-broker UID; a broker UID \
                         serves one provider",
                        a.broker_uid
                    ));
                }
                if pg_brokers.values().any(|p| *p == a.provider) {
                    return Err(format!(
                        "--http-adapter provider {:?} is also a --pg-broker provider; a \
                         provider is either Postgres or HTTP",
                        a.provider
                    ));
                }
            }
            if let Some(p) = rotation_providers.iter().find(|p| {
                !pg_brokers.values().any(|b| b == *p)
                    && !http_adapters.iter().any(|a| &a.provider == *p)
            }) {
                return Err(format!(
                    "--rotation-provider {p:?} is not the provider of any --pg-broker or \
                     --http-adapter UID, so no broker could carry its rotation"
                ));
            }
            let rotation_schedules = rotation_schedules_from(
                &schedule_files,
                &admins,
                &rotation_providers,
                &rotation_adapters,
            )?;
            if let Some(w) = workloads
                .iter()
                .find(|w| !pg_brokers.contains_key(&w.broker_uid))
            {
                return Err(format!(
                    "--pg-workload {:?}: broker_uid {} is not a --pg-broker UID",
                    w.workload, w.broker_uid
                ));
            }
            for w in &proxy_workloads {
                let http = http_adapters.iter().find(|a| a.broker_uid == w.broker_uid);
                if http.is_none() && !pg_brokers.contains_key(&w.broker_uid) {
                    return Err(format!(
                        "--proxy-workload {:?}: broker_uid {} is not a --pg-broker UID or an \
                         --http-adapter UID",
                        w.workload, w.broker_uid
                    ));
                }
                if let Some(a) = http.filter(|a| a.spec.name != w.adapter) {
                    return Err(format!(
                        "--proxy-workload {:?}: adapter {:?} is not the --http-adapter name \
                         {:?} of broker_uid {}",
                        w.workload, w.adapter, a.spec.name, w.broker_uid
                    ));
                }
            }
            if proxy_workloads.is_empty() && proxy_bin.is_some() {
                return Err("--proxy-bin needs a --proxy-workload".into());
            }
            if let Some(m) = monitors.iter().find(|m| !allowed_uids.contains(&m.uid)) {
                return Err(format!(
                    "--monitor {:?}: uid {} is not an --allow-uid",
                    m.source, m.uid
                ));
            }
            if monitors.is_empty() && monitor_bin.is_some() {
                return Err("--monitor-bin needs a --monitor".into());
            }
            let seal_peer = seal_peer_of(
                profile,
                service_uid,
                seal_service.is_some(),
                seal_service_uid,
                seal_service_key,
            )?;
            audit.check(&allowed_uids, profile)?;
            if fastenv.is_none() {
                if let Some(w) = proxy_workloads.iter().find(|w| w.fastenv_service.is_some()) {
                    return Err(format!(
                        "--proxy-workload {:?}: fastenv_service needs --fastenv",
                        w.workload
                    ));
                }
                if let Some(w) = workloads.iter().find(|w| w.fastenv_service.is_some()) {
                    return Err(format!(
                        "--pg-workload {:?}: fastenv_service needs --fastenv",
                        w.workload
                    ));
                }
            }
            Some(StoreArgs {
                dir,
                mode,
                kek_dir,
                seal_service,
                seal_peer,
                admins,
                responders,
                mcp_peers,
                pg_brokers,
                http_adapters,
                rotation_providers,
                rotation_adapters,
                rotation_schedules,
                rotation_tick,
                #[cfg(feature = "test-defeat-schedule-window")]
                defeat_schedule_window,
                #[cfg(feature = "test-defeat-rotation-policy")]
                defeat_rotation_policy,
                #[cfg(feature = "test-defeat-rotation-vault-flip")]
                defeat_rotation_vault_flip,
                #[cfg(feature = "test-defeat-rotation-log")]
                defeat_rotation_log,
                fencing: match &fencing_file {
                    Some(p) => Some(ccsd_core::fencing_config::load(p, profile)?),
                    None => None,
                },
                checkpoint: match (checkpoint_socket, checkpoint_key) {
                    (Some(_), Some(_)) if checkpoint_hardened && checkpoint_publisher.is_none() => {
                        return Err("--checkpoint-hardened needs \
                             --checkpoint-publisher-seed-file: the service must authenticate \
                             the publisher"
                            .into())
                    }
                    (Some(s), Some(k)) => Some((s, k, checkpoint_hardened, checkpoint_publisher)),
                    (None, None) if !checkpoint_hardened && checkpoint_publisher.is_none() => None,
                    _ => {
                        return Err("--checkpoint-socket and --checkpoint-key go together, and \
                             --checkpoint-hardened needs both"
                            .into())
                    }
                },
                #[cfg(feature = "test-defeat-fence-gate")]
                defeat_fence_gate,
                #[cfg(feature = "test-defeat-seal-erase-quorum")]
                defeat_seal_erase_quorum,
                #[cfg(feature = "test-defeat-seal-fallback")]
                defeat_seal_fallback,
                workloads,
                broker_bin,
                proxy_workloads,
                proxy_bin,
                fastenv,
                monitors,
                monitor_bin,
                monitor_restart,
                audit,
            })
        }
    };
    Ok(Args {
        daemon: Config {
            socket_path,
            allowed_uids,
            frame_deadline,
        },
        store,
        profile,
        typed_sign,
        remote_identity,
        service_uid,
    })
}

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
mod tests {
    use super::*;
    use std::path::Path;

    fn parse(a: &[&str]) -> Result<Args, String> {
        parse_args(a.iter().map(|s| s.to_string()))
    }

    const BASE: [&str; 4] = ["--socket", "s", "--allow-uid", "1000"];
    const ID: &str = "000102030405060708090a0b0c0d0e0f";

    fn with(extra: &[&str]) -> Result<Args, String> {
        let mut v: Vec<&str> = BASE.to_vec();
        v.extend_from_slice(extra);
        parse(&v)
    }

    fn err(extra: &[&str]) -> String {
        match with(extra) {
            Err(e) => e,
            Ok(_) => panic!("{extra:?} was accepted"),
        }
    }

    #[test]
    fn an_mcp_peer_is_off_by_default_and_never_an_admin_a_responder_or_a_broker() {
        let s = with(&["--store", "d", "--create-store"])
            .unwrap()
            .store
            .unwrap();
        assert!(s.mcp_peers.is_empty());
        let s = with(&["--store", "d", "--create-store", "--mcp-peer", "1000"])
            .unwrap()
            .store
            .unwrap();
        assert_eq!(s.mcp_peers, BTreeSet::from([1000]));
        for other in [["--admin", "1000"], ["--responder", "1000"]] {
            let mut a = vec!["--store", "d", "--create-store", "--mcp-peer", "1000"];
            a.extend(other);
            assert!(err(&a).contains("--mcp-peer UID 1000 is also"), "{other:?}");
        }
        assert!(
            err(&["--store", "d", "--create-store", "--mcp-peer", "4242"])
                .contains("--mcp-peer UID 4242 is not an --allow-uid")
        );
        assert!(err(&["--mcp-peer", "1000"]).contains("--store"));
    }

    #[test]
    fn the_hardened_profile_is_refused_on_a_macos_host_and_development_is_not() {
        let hardened = with(&["--profile", "hardened"]).unwrap();
        let e = check_host(Host::MacOs, &hardened).unwrap_err();
        assert!(e.contains("--profile hardened is refused on macOS"), "{e}");
        let dev = with(&[]).unwrap();
        assert_eq!(dev.profile, Profile::Development);
        assert!(check_host(Host::MacOs, &dev).is_ok());
        assert!(with(&["--profile", "secure"]).is_err());
    }

    #[test]
    fn linux_isolation_flags_are_refused_on_macos_by_name() {
        let f = std::env::temp_dir().join("ccsd-mac-fastenv.json");
        let a = with(&[
            "--store",
            "d",
            "--create-store",
            "--fastenv",
            f.to_str().unwrap(),
        ])
        .unwrap();
        let e = check_host(Host::MacOs, &a).unwrap_err();
        assert!(e.starts_with("--fastenv is unsupported on macOS"), "{e}");
        assert!(check_host(Host::Linux, &a).is_ok());
    }

    #[test]
    fn no_store_attaches_no_runtime() {
        assert!(with(&[]).unwrap().store.is_none());
    }

    #[test]
    fn a_store_grants_nothing_by_default() {
        let s = with(&["--store", "d", "--store-id", ID])
            .unwrap()
            .store
            .unwrap();
        assert_eq!(s.mode, StoreMode::Open(hex16("x", ID).unwrap()));
        assert!(s.admins.is_empty() && s.responders.is_empty() && s.pg_brokers.is_empty());
        assert_eq!(s.kek_dir, None);
    }

    #[test]
    fn every_missing_or_invalid_flag_is_refused_by_name() {
        assert!(err(&["--store", "d"]).contains("--store-id"));
        assert!(err(&["--store-id", ID]).contains("--store-id needs --store"));
        assert!(err(&["--pg-broker", "1000=pg"]).contains("--pg-broker needs --store"));
        assert!(err(&["--store", "d", "--store-id", "zz"]).contains("--store-id must be"));
        assert!(err(&["--store", "d", "--store-id", ID, "--create-store"]).contains("exclusive"));
        assert!(
            err(&["--store", "d", "--create-store", "--pg-broker", "1000"])
                .contains("UID=PROVIDER")
        );
        assert!(err(&["--store", "d", "--create-store", "--pg-broker", "0=pg"]).contains("root"));
        assert!(
            err(&["--store", "d", "--create-store", "--pg-broker", "1000=a b"])
                .contains("invalid provider")
        );
        assert!(err(&[
            "--store",
            "d",
            "--create-store",
            "--pg-broker",
            &format!("1000={STATIC_RELEASE_PROVIDER}")
        ])
        .contains("reserved"));
        assert!(err(&[
            "--store",
            "d",
            "--create-store",
            "--pg-broker",
            "1000=a",
            "--pg-broker",
            "1000=b"
        ])
        .contains("given twice"));
        assert!(
            err(&["--store", "d", "--create-store", "--pg-broker", "4242=pg"])
                .contains("--pg-broker UID 4242 is not an --allow-uid")
        );
        assert!(err(&["--store", "d", "--create-store", "--admin", "7"])
            .contains("--admin UID 7 is not an --allow-uid"));
        assert!(err(&["--store", "d", "--create-store", "--responder", "7"])
            .contains("--responder UID 7 is not an --allow-uid"));
        assert!(err(&["--store", "d", "--create-store", "--admin", "x"]).contains("--admin"));
    }

    #[test]
    fn a_pg_broker_names_its_provider_as_a_postgres_provider() {
        let s = with(&[
            "--store",
            "d",
            "--create-store",
            "--pg-broker",
            "1000=pg-app",
        ])
        .unwrap()
        .store
        .unwrap();
        assert_eq!(s.mode, StoreMode::Create);
        assert_eq!(s.pg_brokers, BTreeMap::from([(1000, "pg-app".to_string())]));
    }

    fn workload_json(dir: &Path, name: &str, body: serde_json::Value) -> String {
        let f = dir.join(name);
        std::fs::write(&f, body.to_string()).unwrap();
        f.display().to_string()
    }

    fn app(broker_uid: u32) -> serde_json::Value {
        serde_json::json!({
            "workload": "app",
            "workload_uid": 4242,
            "broker_uid": broker_uid,
            "socket_dir": "/srv/app-db",
            "socket_number": 5433,
            "upstream": "127.0.0.1:6000",
            "path": "/app/db",
            "database": "appdb",
            "role": "app",
            "scopes": ["connect"],
        })
    }

    #[test]
    fn a_pg_workload_names_a_configured_broker_and_is_checked_by_name() {
        let d = tempfile::tempdir().unwrap();
        let good = workload_json(d.path(), "good.json", app(1000));
        let s = with(&[
            "--store",
            "d",
            "--create-store",
            "--pg-broker",
            "1000=pg-app",
            "--pg-workload",
            &good,
        ])
        .unwrap()
        .store
        .unwrap();
        assert_eq!(s.workloads.len(), 1);
        let w = &s.workloads[0];
        assert_eq!(
            (w.workload.as_str(), w.workload_uid, w.broker_uid),
            ("app", 4242, 1000)
        );
        assert_eq!(w.broker_gid, None);
        assert!(w.scopes.contains("connect"));
        assert_eq!(
            w.service_id(),
            ccsd_core::broker_supervisor::workload_service_id("app")
        );

        assert!(err(&["--pg-workload", &good]).contains("--pg-workload needs --store"));
        assert!(
            err(&["--store", "d", "--create-store", "--pg-workload", &good])
                .contains("broker_uid 1000 is not a --pg-broker UID")
        );
        let base = [
            "--store",
            "d",
            "--create-store",
            "--pg-broker",
            "1000=pg-app",
        ];
        let refused = |file: &str, word: &str| {
            let mut a: Vec<&str> = base.to_vec();
            a.extend(["--pg-workload", file]);
            let e = err(&a);
            assert!(e.contains(word), "{file}: {e} does not name {word}");
        };
        let mut a: Vec<&str> = base.to_vec();
        a.extend(["--pg-workload", &good, "--pg-workload", &good]);
        assert!(err(&a).contains("given twice"));
        let mut other = app(1000);
        other["workload"] = "other".into();
        let other = workload_json(d.path(), "other.json", other);
        let mut a: Vec<&str> = base.to_vec();
        a.extend(["--pg-workload", &good, "--pg-workload", &other]);
        assert!(err(&a).contains("reuses another workload's endpoint"));
        let edit = |name: &str, k: &str, v: serde_json::Value| {
            let mut b = app(1000);
            b[k] = v;
            workload_json(d.path(), name, b)
        };
        refused(
            &edit("root.json", "workload_uid", 0.into()),
            "workload_uid is never root",
        );
        refused(
            &edit("gid.json", "broker_gid", 0.into()),
            "broker_gid is never root",
        );
        refused(
            &edit("name.json", "workload", "a b".into()),
            "invalid workload name",
        );
        refused(
            &edit("up.json", "upstream", "db:6000".into()),
            "upstream must be IP:PORT",
        );
        refused(
            &edit("rel.json", "socket_dir", "srv".into()),
            "socket_dir must be an absolute",
        );
        refused(
            &edit("cb.json", "channel_binding", "maybe".into()),
            "channel_binding",
        );
        refused(
            &edit("tls.json", "upstream_tls_name", "db".into()),
            "go together",
        );
        refused(
            &edit("unknown.json", "password", "x".into()),
            "unknown field",
        );
        refused(
            &edit("scopes.json", "scopes", serde_json::json!(["a", "a"])),
            "repeats",
        );
        refused("/nonexistent/workload.json", "--pg-workload");
        refused(
            &edit("fsvc.json", "fastenv_service", "a b".into()),
            "invalid fastenv_service",
        );
    }

    #[test]
    fn fastenv_needs_a_store_and_a_fastenv_workload_needs_fastenv() {
        let d = tempfile::tempdir().unwrap();
        assert!(err(&["--fastenv", "f.json"]).contains("--fastenv needs --store"));
        assert!(err(&[
            "--store",
            "d",
            "--create-store",
            "--fastenv",
            "a",
            "--fastenv",
            "b"
        ])
        .contains("--fastenv is given twice"));
        let mut b = app(1000);
        b["fastenv_service"] = "render".into();
        let f = workload_json(d.path(), "fe.json", b);
        let base = [
            "--store",
            "d",
            "--create-store",
            "--pg-broker",
            "1000=pg-app",
            "--pg-workload",
            &f,
        ];
        assert!(err(&base).contains("fastenv_service needs --fastenv"));
        let mut a: Vec<&str> = base.to_vec();
        a.extend(["--fastenv", "fastenv.json"]);
        let s = with(&a).unwrap().store.unwrap();
        assert_eq!(s.fastenv, Some(PathBuf::from("fastenv.json")));
        assert_eq!(
            s.workloads[0].service_id(),
            ccsd_core::broker_supervisor::fastenv_service_id("render")
        );
    }

    fn adapter_json() -> serde_json::Value {
        serde_json::json!({
            "broker_uid": 1000,
            "provider": "http-app",
            "name": "app-adapter",
            "methods": ["GET", "POST"],
            "auth_header": "authorization",
            "auth_prefix": "Bearer ",
            "max_body": 4096,
        })
    }

    fn adapter_file(d: &Path, name: &str, v: serde_json::Value) -> String {
        let f = d.join(name);
        std::fs::write(&f, v.to_string()).unwrap();
        f.display().to_string()
    }

    fn adapter_with(v: serde_json::Value, extra: &[&str]) -> Result<Args, String> {
        let d = tempfile::tempdir().unwrap();
        let f = adapter_file(d.path(), "a.json", v);
        let mut a = vec!["--store", "d", "--create-store", "--http-adapter", &f];
        a.extend_from_slice(extra);
        with(&a)
    }

    fn adapter_edit(key: &str, value: serde_json::Value) -> serde_json::Value {
        let mut v = adapter_json();
        v[key] = value;
        v
    }

    #[test]
    fn an_http_adapter_fills_the_brokers_and_adapters_and_never_the_pg_providers() {
        let s = adapter_with(adapter_json(), &[]).unwrap().store.unwrap();
        assert_eq!(s.http_adapters.len(), 1);
        assert!(s.pg_brokers.is_empty());
        let rt = open_config_for_test(s);
        assert_eq!(rt.brokers.get(&1000).map(String::as_str), Some("http-app"));
        let spec = rt.adapters.get("http-app").expect("adapter registered");
        assert_eq!(spec.name, "app-adapter");
        assert_eq!(spec.auth_header, "authorization");
        assert_eq!(spec.auth_prefix, "Bearer ");
        assert_eq!(spec.max_body, 4096);
        assert_eq!(spec.methods, vec!["GET".to_string(), "POST".to_string()]);
        assert!(
            rt.pg_providers.is_empty(),
            "an HTTP provider is never a pg provider"
        );
    }

    #[test]
    fn an_http_adapter_is_refused_by_flag_and_value() {
        let refused = |v: serde_json::Value, extra: &[&str], want: &[&str]| {
            let e = adapter_with(v, extra).err().expect("accepted");
            assert!(e.contains("--http-adapter"), "{e}");
            for w in want {
                assert!(e.contains(w), "{e} lacks {w}");
            }
        };
        refused(
            adapter_edit("broker_uid", 0.into()),
            &[],
            &["broker_uid 0", "root"],
        );
        refused(
            adapter_edit("broker_uid", 4242.into()),
            &[],
            &["broker_uid 4242 is not an --allow-uid"],
        );
        refused(
            adapter_edit("methods", serde_json::json!([])),
            &[],
            &["invalid adapter spec"],
        );
        refused(
            adapter_edit("methods", serde_json::json!(["get"])),
            &[],
            &["\"get\""],
        );
        refused(
            adapter_edit("auth_header", "Authorization".into()),
            &[],
            &["\"Authorization\""],
        );
        refused(
            adapter_edit("auth_header", "host".into()),
            &[],
            &["\"host\""],
        );
        refused(
            adapter_edit("name", "".into()),
            &[],
            &["invalid adapter spec"],
        );
        refused(
            adapter_edit("max_body", (1u64 << 40).into()),
            &[],
            &["max_body"],
        );
        refused(adapter_edit("provider", "a b".into()), &[], &["\"a b\""]);
        refused(
            adapter_edit("provider", STATIC_RELEASE_PROVIDER.into()),
            &[],
            &["reserved"],
        );
        refused(
            adapter_edit("password", "x".into()),
            &[],
            &["unknown field"],
        );
        // The provider is also a --pg-broker provider.
        refused(
            adapter_edit("broker_uid", 1000.into()),
            &["--allow-uid", "1001", "--pg-broker", "1001=http-app"],
            &["provider \"http-app\" is also a --pg-broker provider"],
        );
        // The UID is also a --pg-broker UID.
        refused(
            adapter_json(),
            &["--pg-broker", "1000=pg-app"],
            &["broker_uid 1000 is also a --pg-broker UID"],
        );
        // A duplicate UID.
        let d = tempfile::tempdir().unwrap();
        let one = adapter_file(d.path(), "one.json", adapter_json());
        let two = adapter_file(
            d.path(),
            "two.json",
            adapter_edit("provider", "other".into()),
        );
        let e = with(&[
            "--store",
            "d",
            "--create-store",
            "--http-adapter",
            &one,
            "--http-adapter",
            &two,
        ])
        .err()
        .unwrap();
        assert!(
            e.contains("--http-adapter") && e.contains("broker_uid 1000 is given twice"),
            "{e}"
        );
        // One provider, two different adapters.
        let mut other_uid = adapter_edit("name", "different".into());
        other_uid["broker_uid"] = 1001.into();
        let three = adapter_file(d.path(), "three.json", other_uid);
        let e = with(&[
            "--allow-uid",
            "1001",
            "--store",
            "d",
            "--create-store",
            "--http-adapter",
            &one,
            "--http-adapter",
            &three,
        ])
        .err()
        .unwrap();
        assert!(e.contains("declares a different adapter"), "{e}");
        refused(
            adapter_json(),
            &["--http-adapter", "/nonexistent/a.json"],
            &["/nonexistent/a.json"],
        );
        assert!(with(&["--http-adapter", &one])
            .err()
            .unwrap()
            .contains("--http-adapter needs --store"));
    }

    #[test]
    fn a_proxy_workload_of_an_http_broker_must_name_the_adapters_name() {
        let d = tempfile::tempdir().unwrap();
        let a = adapter_file(d.path(), "a.json", adapter_json());
        let w = |adapter: &str| {
            let f = d.path().join("w.json");
            std::fs::write(
                &f,
                serde_json::json!({
                    "workload": "web", "workload_uid": 1000, "broker_uid": 1000,
                    "listen": "127.0.0.1:18080", "ca_out": "/c/ca.pem",
                    "upstream_ca": "/c/up.pem", "path": "/app/key", "adapter": adapter,
                    "auth_header": "authorization", "methods": ["GET"],
                    "allowed_destinations": ["h:443"],
                })
                .to_string(),
            )
            .unwrap();
            f.display().to_string()
        };
        let base = |f: &str| {
            with(&[
                "--store",
                "d",
                "--create-store",
                "--http-adapter",
                &a,
                "--proxy-workload",
                f,
            ])
        };
        let e = base(&w("other-name")).err().unwrap();
        assert!(
            e.contains("adapter \"other-name\" is not the --http-adapter name"),
            "{e}"
        );
        assert!(base(&w("app-adapter")).is_ok());
        // With no --http-adapter, the same broker UID is not a broker at all.
        let e = with(&[
            "--store",
            "d",
            "--create-store",
            "--proxy-workload",
            &w("app-adapter"),
        ])
        .err()
        .unwrap();
        assert!(
            e.contains("is not a --pg-broker UID or an --http-adapter UID"),
            "{e}"
        );
    }

    /// The runtime configuration `open_store` builds, without opening a store.
    fn open_config_for_test(s: StoreArgs) -> RuntimeConfig {
        let mut cfg = RuntimeConfig::new(&s.dir, [0; 16]);
        fill_brokers(&mut cfg, s.pg_brokers, s.http_adapters);
        cfg
    }
}
