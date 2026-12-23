//! `ccsd`: runs the core's local Unix socket daemon.
//!
//! ```text
//! ccsd --socket PATH --allow-uid UID [--allow-uid UID ...] [--frame-deadline-ms MS]
//!      [--profile development|hardened] [--service-uid UID]
//!      [--store DIR (--store-id HEX32 | --create-store)
//!       --seal-service SOCKET [--seal-service-uid UID] [--seal-service-key HEX64]
//!       [--admin UID ...] [--responder UID ...] [--pg-broker UID=PROVIDER ...]
//!       [--http-adapter FILE ...] [--pg-workload FILE ...]
//!       [--pg-broker-bin PATH [--pg-broker-arg ARG ...]]
//!       [--proxy-workload FILE ...] [--rotation-provider PROVIDER ...]
//!       [--proxy-bin PATH [--proxy-arg ARG ...]] [--fastenv FILE]
//!       [--monitor FILE ...] [--monitor-bin PATH [--monitor-arg ARG ...]]
//!       [--monitor-restart-ms MS]
//!       [--audit-shipper FILE [--audit-shipper-bin PATH [--audit-shipper-arg ARG ...]]
//!        [--receipt-issuer-key HEX32:HEX64 ...]]
//!       [--mcp-peer UID ...]]
//!      [--typed-sign FILE]
//! ccsd --socket PATH --allow-uid UID ... --store DIR --store-id HEX32
//!      --migrate-from-software-kek KEKDIR [--seal-service-uid UID]
//!      [--seal-service-key HEX64] [--admin UID ...] [--responder UID ...]
//! ```
//!
//! `--typed-sign FILE` is the typed signing policy and its ledger path (ADR
//! 0018). Its optional `release_manifest` object allows format 2, the signing
//! of a release manifest by a durable code-signing key (ADR 0040).
//!
//! `--profile` defaults to `development`. `hardened` is refused by name on
//! macOS (no isolation parity). On Linux it runs the isolation controls of
//! `crate::install` first, needs `--store` and `--service-uid`, and aborts
//! naming every control that fails (ADR 0030). It never falls back to development.
//! On macOS the daemon runs the development convenience mode only: it prints a
//! banner saying so, uses `LOCAL_PEERCRED` through `ccsd-peercred` and the
//! operator seal service, and refuses `--pg-workload`,
//! `--proxy-workload`, `--monitor` and `--fastenv` by name
//! (`crate::platform`). That mode is built and tested on Linux with a fake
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
//!   holds no KEK and never falls back to a local key. A start with `--store`
//!   needs it: the software seal is retired from every supported path (feature
//!   `ccsd-software-seal-retired`, ADR 0005). A start without it exits 2 before
//!   it touches the store, naming `--seal-service` and ADR 0022, and writes no
//!   KEK, vault or journal. `--dev-software-seal` and `--kek-dir` are unknown
//!   flags. Restore and migration import work under it (ADR 0029, ADR 0022
//!   item 7). Every store start prints one line naming the seal in use:
//!   `seal: operator-seal-local`.
//! * `--migrate-from-software-kek KEKDIR` is the one way out of a store still
//!   sealed by a software KEK (ADR 0005, ADR 0026). It opens the store with
//!   `--store-id` and the KEK in KEKDIR, normally `DIR/kek`, and the store
//!   then serves only `Ping`, `ConfirmReconcile`, `ccsd-ctl seal migrate
//!   SOCKET` to a seal service and `ccsd-ctl seal erase-retired`. Every other
//!   message, a release included, is refused `Vault(MigrateOnly)`. After the
//!   erase the operator restarts the store with `--seal-service`. A start with
//!   no KEK in KEKDIR refuses, so the way out is one way. It is refused with
//!   `--seal-service`, `--create-store`, `--profile hardened`,
//!   `--pg-workload`, `--proxy-workload`, `--monitor`, `--fastenv`,
//!   `--rotation-schedule`, `--audit-shipper`, `--checkpoint-socket` and
//!   `--fencing-config`. `--seal-service-uid` and `--seal-service-key` pin
//!   the migration's target service. The start line reads
//!   `seal: software-sealed-development (--migrate-from-software-kek: ...)`.
//! * `--test-software-seal` exists only in a build with the test-only feature
//!   `test-software-seal`: the software KEK in `DIR/kek`, for ccsd's own tests
//!   whose subject is the software seal or that predate the seal service. No
//!   default or release build has it.
//! * `--admin UID` may apply policy, initialize the vault and store secrets.
//! * `--responder UID` may deny and confirm reconciliation (ADR 0010).
//! * `--mcp-peer UID` is the UID of the optional MCP interface process
//!   (`ccsd-mcp`, ADR 0016). Core then answers that UID three messages only and
//!   audits every call. Off unless given. The UID may not be an `--admin`, a
//!   `--responder` or a broker.
//! * `--pg-broker UID=PROVIDER` trusts that kernel UID as the Postgres
//!   static-key broker of that one provider identity (ADR 0013).
//! * `--http-adapter FILE` registers one static-key HTTP adapter for an HTTP
//!   broker UID (ADR 0008, ADR 0009; `crate::http_adapter`). FILE is a JSON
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
//!   `crate::broker_supervisor`). FILE is a JSON document with the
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
//! * `--pg-broker-arg ARG`, `--proxy-arg ARG`, `--monitor-arg ARG` and
//!   `--audit-shipper-arg ARG` each add one leading argument to that role's
//!   child, for a role built into another program. Repeatable. The child's
//!   argument list is the program of the role's `-bin` flag, the leading
//!   arguments in the order given, and then the role's own arguments. So
//!   `--pg-broker-bin /usr/local/bin/melt --pg-broker-arg cred
//!   --pg-broker-arg pg-broker` starts `melt cred pg-broker --core-socket ...`.
//!   Each ARG is passed as written: nothing splits it and no shell runs. An
//!   empty ARG, or one without the role's `-bin` flag, is refused at start.
//! * `--proxy-workload FILE` configures one workload whose `ccsd-proxy` this
//!   daemon starts and supervises, one per bound session, as `--pg-workload`
//!   does for the broker (ADR 0009; `crate::broker_supervisor`,
//!   `crate::proxy_workload`). FILE is a JSON document with the proxy's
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
//!   UID (ADR 0006; `crate::monitor_supervisor`). FILE is a JSON document:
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
//!   `poll_ms`; ADR 0024). `--audit-shipper-bin PATH` is the shipper program.
//!   The default is `ccsd-audit-shipper` next to this executable.
//!   `--receipt-issuer-key KEYID:PUBKEY` pins a receipt issuer. With one, only a verified signed receipt advances the
//!   acknowledged sequence, and `--profile hardened` needs one. Without one the
//!   shipper's own acknowledgement is trusted, declared in the audit stream.
//!   After 60 s without a valid receipt new grants and proxy use are refused.
//! * `--fastenv FILE` enrolls fastenv's socket, the watcher's token and the
//!   receipt issuer key (`crate::fastenv_watch`, feature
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
//! writes the store's clean-shutdown marker. A refused clean stop exits with
//! status 1, names the refusal and keeps the pending signing refusal counts for
//! the next start (ADR 0010, ADR 0040). A store left unclean starts in
//! `ReconcileRequired` next time, and a responder must confirm it. Both signals
//! are handled from before the store is opened or the socket bound. A stop
//! during startup is logged with its phase and ends the same clean way.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use crate::broker_supervisor::{valid_workload_name, ChildCommand, WorkloadBroker};
use crate::daemon::{Config, DEFAULT_FRAME_DEADLINE};
use crate::http_adapter::{http_adapter_from_file, HttpAdapter};
use crate::monitor_supervisor::{spec_from_file, MonitorSpec, RESTART_BACKOFF_MIN};
use crate::platform::{self, Host, Profile};
use crate::proxy_workload::{proxy_workload_from_file, ProxyWorkload};
use crate::rotation_timer::{
    rotation_adapter_arg, rotation_schedules_from, rotation_tick_arg, DEFAULT_TICK_PERIOD,
};
#[cfg(test)]
use crate::runtime::Config as RuntimeConfig;
use crate::runtime::{RotationSchedule, STATIC_RELEASE_PROVIDER};
use crate::shipper::{leading_arg, leading_needs_bin, sibling_path, AuditShipArgs};
use serde::Deserialize;
mod args;
use args::*;
mod start;
mod stop;
#[cfg(test)]
use start::fill_brokers;

/// The `ccsd` program. See [the contract](crate::programs).
pub fn ccsd(args: Vec<OsString>) -> ExitCode {
    let args = match parse_args(super::utf8_args(args)) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("ccsd: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    start::run(args)
}

#[cfg(test)]
pub(crate) mod tests;
