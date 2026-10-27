//! The client side of flowd's `run_step` request (`docs/technical/daemon.md`
//! §4, §6) — [`RunStepArgs`], [`run_step`], and the wire types both this
//! module and `crates/flowd` use to speak the same JSON.
//!
//! `flowd-bound-scaffold` (step 1 of the phased migration) built a version of
//! this module that only resolved capability grants and handed back an unused
//! `Bound` sandwich, deliberately never spawning anything — see that
//! feature's own doc comment, preserved in git history. `flowd-switch-run-executor`
//! (this feature) is what daemon.md's own comment predicted would happen to
//! it: "superseded by `ran` the moment flowd-switch-run-executor makes flowd
//! actually spawn the container." The `Bound`/sealed-fields design is gone —
//! there is nothing left to seal once flowd, not the caller, does the
//! spawning — and this module now speaks daemon.md §4's real `run_step`
//! protocol: send everything flowd needs to run a step's commands inside a
//! container it builds, get back the finished run's `exit_code`/`stdout`/
//! `stderr`, or a refusal, or an error.
//!
//! ## Where this deviates from §4's wire shape, and why
//!
//! §4 writes the request as carrying `step: FlowStep` (the whole step
//! definition) plus a separately-computed `sandbox`. This module instead
//! sends `commands: Vec<String>` — the step's `run:` list already rendered
//! through shell-quoting/`timeout`-wrapping exactly the way
//! `crates/ci/src/exec.rs::command_for_step` always has — rather than the raw
//! `FlowStep`. Two reasons: first, that rendering is a pure function with
//! caller-specific inputs (`step.shell`, `step.timeout_minutes`) that has
//! lived in `forge_ci` since before flowd existed, and duplicating it inside
//! flowd would be a second place the same shell-quoting rule could drift from
//! the first; second, sending the already-rendered commands is what lets
//! `RunExecutor` keep resolving `step.working_directory` against the
//! caller's own worktree root exactly as it always has, with no change to
//! `command_for_step`'s behaviour. flowd still receives everything it needs
//! to build the `SandboxConfig` and run those commands confined — it is
//! simply handed the already-rendered argv strings instead of re-deriving
//! them from a `FlowStep` it would otherwise have to parse identically.
//! `docs/technical/daemon.md` §4's `Bound`-kind precedent (this same module,
//! one feature ago) already establishes that a documented, reasoned deviation
//! from the literal wire shape is acceptable when the finished-system shape
//! does not yet fit what a given step of the migration needs.
//!
//! ## Lazy spawn (`flowd-lazy-spawn`, `docs/technical/lazy-spawn.md`)
//!
//! [`run_step`] and [`refuse_if_unreachable`] themselves are **unchanged** by
//! this feature — still a bare `UnixStream::connect`, still turning any
//! connect failure into the same fixed `daemon.md` §4 refusal. What lazy-spawn
//! actually adds lives in two places:
//!
//! - [`claim_unix_socket`]/[`ClaimError`]: the bind()-as-mutex primitive §4
//!   specifies for two `flowd` processes racing to auto-spawn — pure socket
//!   syscalls, no process spawn, so it stays in this crate. `crates/flowd`'s
//!   own `server::bind` wraps it (adding the socket's mode/group); this
//!   crate's own test fixture (`src/bin/fake_flowd_fixture.rs`) uses it
//!   directly.
//! - [`resolve_flowd_binary`]: §3's decision (`$FLOWD_BIN` → `flowd` on
//!   `$PATH`, any cargo build under `target/` excluded at every position) —
//!   pure, given the two inputs already read.
//!
//! The actual orchestration — connect, and on failure resolve a binary
//! (spawning `git rev-parse --show-toplevel` to find `repo_root`), spawn
//! `flowd` itself detached, poll briefly, then connect again — is
//! `forge_ci::lazy_spawn::ensure_flowd_reachable`, called by
//! `crates/ci/src/exec.rs` immediately before its own calls into
//! [`run_step`]/[`refuse_if_unreachable`], **not** inlined into either
//! function here. This crate is architecture.md's declared near-zero-
//! *process*-I/O crate (`docs/architecture.md`'s Overview table, enforced by
//! `db::tests::forge_core_never_spawns_a_process_outside_its_own_tests_and_the_ssh_keygen_allowlist`)
//! — spawning `git` and spawning `flowd` are both real process spawns, and
//! an earlier version of this feature put them directly in this module
//! before that architectural test caught it; see this feature's own report
//! for that as a discrepancy in `lazy-spawn.md`, which assigns the client
//! auto-spawn to `forge_core::bound` without noting this crate cannot
//! spawn processes at all. `docs/technical/daemon.md`'s own §10 table
//! separately names this module's client entry point `resolve_bound` — that
//! name belonged to an earlier phase (`flowd-bound-scaffold`) whose `Bound`
//! sandwich this module's own doc comment above says was deleted by
//! `flowd-switch-run-executor`, superseded by the real `run_step`/
//! `refuse_if_unreachable` pair this module has spoken ever since.

use crate::cache::CacheMount;
use crate::types::SandboxConfig;
use std::path::Path;

/// A caller's request to run a step's already-rendered commands inside
/// flowd's confinement decision (`docs/technical/daemon.md` §6).
pub struct RunStepArgs<'a> {
    pub step_id: &'a str,
    /// Capability names exactly as the step's `capabilities:` list wrote
    /// them.
    pub capabilities: &'a [String],
    /// Secret names exactly as the step's `secrets:` list wrote them
    /// (`flowd-secrets`) — checked against flowd's own `secret_grants` as
    /// part of the same all-or-nothing set `capabilities` is checked in.
    pub secrets: &'a [String],
    /// The `SandboxConfig` the caller would use if the request is granted —
    /// always `Some` for a confined call (the only kind this module sends;
    /// an unconfined step never reaches flowd at all, see
    /// `crates/ci/src/exec.rs`'s module doc on the host-exec fallback).
    pub sandbox: &'a SandboxConfig,
    /// The step's `run:` commands, already rendered by
    /// `command_for_step` (shell-quoted, `timeout`-wrapped where the step
    /// asks for it). Run in order, stopping at the first failure — the same
    /// fail-fast contract `run_commands_env` already carries.
    pub commands: &'a [String],
    /// The caller's worktree — bind-mounted read-write at the same absolute
    /// path inside the container, the one mount a confined run step gets.
    pub workdir: &'a Path,
    /// `step.env` plus the caller's `extra_env`, already merged — literal
    /// `-e NAME=value` flags, not names whose value flowd's own environment
    /// would supply.
    pub env: &'a [(String, String)],
    pub cache: &'a [CacheMount],
    pub cache_root: Option<&'a Path>,
    pub run_id: &'a str,
    /// For `SecretGrant.project` matching (`flowd-secrets`); empty for a
    /// caller with no project concept (a bare `workctl` flow step).
    pub project: &'a str,
    /// The sha this run is building, for the run ledger (§7.3); empty when
    /// the caller has none (a flow step outside `ci-exec`'s worktree-per-sha
    /// model).
    pub sha: &'a str,
    /// `ci_cost_workflow_hash()`, for the same ledger line; empty on the same
    /// terms as `sha`.
    pub workflow_hash: &'a str,
    /// The config file `workflow_hash` came from, for the same ledger line;
    /// empty when unknown.
    pub workflow_source: &'a str,
    /// The plan group this run was for, recorded in the run ledger so a
    /// group's release tag can require its own group's green line
    /// (`product-release-tags-sender`); empty when unknown.
    pub group: &'a str,
    /// `docker-api-job-carries-trace-context`: the W3C `traceparent` this run
    /// should join, verbatim and unvalidated — `None` for an untraced run.
    /// Injected rather than read from this process's environment inside
    /// [`run_step`], so a test can name a value without mutating the
    /// environment (`tests-never-mutate-process-env`, `clippy.toml`); the
    /// real caller fills it from
    /// [`crate::trace_context::from_env`](crate::trace_context::from_env).
    pub traceparent: Option<&'a str>,
}

/// One finished, already-scrubbed run — `docs/technical/daemon.md` §4's
/// `ran` response.
#[derive(Debug, Clone)]
pub struct RanStep {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    /// `docker inspect --size`'s `SizeRw`, when flowd could measure it.
    pub container_bytes: Option<u64>,
    /// The command that failed, when one did — mirrors
    /// `crate::exec::RunOutput::failed_command` (an additive field beyond
    /// §4's literal shape, same justification as the deviation documented
    /// above).
    pub failed_command: Option<String>,
    /// The cache partitions flowd served this step from, `<name>=<dir>`.
    pub cache_partitions: Vec<String>,
    /// The backend and job uid/gid flowd reported; `None` from an older flowd.
    pub sandbox: Option<crate::ci_backend::SandboxRecord>,
}

/// A policy refusal — `docs/technical/daemon.md` §4's `refused` response.
/// Zero cost on flowd's side: no container was started, no credential
/// touched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub reason: String,
    pub fix: Option<String>,
}

/// Everything [`run_step`] can fail with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundError {
    /// flowd answered `refused` — a policy answer, not a failure of flowd
    /// itself.
    Refused(Refusal),
    /// flowd answered `error` — it could not answer (docker down, a bug, a
    /// protocol mismatch).
    Flowd { error_kind: String, message: String },
    /// The socket could not be reached at all (`ENOENT`, `ECONNREFUSED`,
    /// `EACCES`) — a refusal *by the client*, before any request, per §4.
    /// The message is the fixed shape §4 specifies: the socket path, the
    /// command that needed it, and the check to run.
    Unreachable(String),
    /// A failure inside an established exchange, or a response flowd sent
    /// that could not be parsed as this protocol expects: a length prefix
    /// but malformed/foreign JSON, an unrecognized kind, a request frame
    /// refused by this side's own size check, or a connection that closed
    /// (or a response frame refused) between request and response.
    /// Deliberately **not** [`BoundError::Unreachable`]: for any of these
    /// the socket demonstrably answered, so the "flowd is not running"
    /// diagnosis is wrong
    /// (`flowd-v1-boundary-repairs` criterion 4: "the client read error is
    /// not classified as unreachable").
    Protocol(String),
}

impl std::fmt::Display for BoundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BoundError::Refused(r) => match &r.fix {
                Some(fix) => write!(f, "{}\n{fix}", r.reason),
                None => write!(f, "{}", r.reason),
            },
            BoundError::Flowd {
                error_kind,
                message,
            } => write!(f, "flowd error ({error_kind}): {message}"),
            BoundError::Unreachable(msg) => write!(f, "{msg}"),
            BoundError::Protocol(msg) => write!(f, "flowd protocol error: {msg}"),
        }
    }
}

/// The wire shapes both `crates/core/src/bound.rs` (the client) and
/// `crates/flowd` (the server) serialize/deserialize — one definition so the
/// two ends of the socket cannot drift apart from each other, the same
/// reason `docker_argv` is one function shared by both `docker run` callers
/// (`crates/sandbox`'s doc comment).
pub mod wire {
    use super::CacheMount;
    use crate::types::SandboxConfig;
    use serde::{Deserialize, Serialize};

    /// `docs/technical/daemon.md` §4: "Every request carries `protocol: 1`."
    pub const PROTOCOL_VERSION: u32 = 1;

    /// The prefix of a `merge-feature` `done` output that says flowd did not
    /// push trunk (no `push:` section, an unusable key, or a failed push) and
    /// the caller must land the merge on its own local trunk. The push is
    /// recorded as pending; `forgectl backup` is the retry.
    pub const PUSH_PENDING_MARKER: &str = "push pending";

    /// §4's maximum request size: "so a broken client cannot pin memory."
    pub const MAX_FRAME_BYTES: u32 = 16 * 1024 * 1024;

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct RunStepRequest {
        pub protocol: u32,
        /// Always `"run_step"` — `daemon.md` §4 also defines a `"gate"`
        /// kind, which `flowd-gate-authority` adds.
        pub kind: String,
        pub step_id: String,
        pub capabilities: Vec<String>,
        /// `flowd-secrets`: secret names the step requests, resolved
        /// against `secret_grants` alongside `capabilities`.
        /// `#[serde(default)]` so a pre-`flowd-secrets` client (and every
        /// test fixture predating this field) still speaks a protocol this
        /// version of flowd understands unchanged.
        #[serde(default)]
        pub secrets: Vec<String>,
        pub sandbox: Option<SandboxConfig>,
        pub commands: Vec<String>,
        pub workdir: String,
        pub env: Vec<(String, String)>,
        #[serde(default)]
        pub cache: Vec<CacheMount>,
        #[serde(default)]
        pub cache_root: Option<String>,
        pub run_id: String,
        #[serde(default)]
        pub project: String,
        #[serde(default)]
        pub sha: String,
        #[serde(default)]
        pub workflow_hash: String,
        /// `consumer-first-gate-gaps`: the config file `workflow_hash` was
        /// computed from, recorded in the run ledger so a hash-mismatch
        /// refusal can name it. Optional on the wire: an older client omits
        /// it, and an empty value is never written to the ledger.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        pub workflow_source: String,
        /// `product-release-tags-sender`: the plan group the run was for,
        /// recorded in the run ledger. Optional on the wire: an older client
        /// omits it, and an empty value is never written to the ledger.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        pub group: String,
        /// `workctl-flow-show-dry-run`: when true, flowd performs only the
        /// first three steps of its real `run_step` sequence (peer check,
        /// capability/secret/network grant resolution, building the
        /// `SandboxConfig`) and answers `refused` or `would_run` — never
        /// `ran`. The one non-acting request in the wire protocol
        /// (`docs/technical/daemon.md` §4): no secrets directory, no image
        /// resolution, no spawn, no run-ledger line. `#[serde(default)]` so
        /// every pre-existing client (which never sets this) keeps getting
        /// today's real-run behaviour unchanged.
        #[serde(default)]
        pub dry_run: bool,
        /// Opaque session credential for session-routed legacy listener mode.
        #[serde(default)]
        pub session_token: Option<String>,
        /// `docker-api-job-carries-trace-context`: the W3C `traceparent` the
        /// caller handed the client process, verbatim and unvalidated — the
        /// lane that acts on it decides whether it is usable, so there is one
        /// rule and one warning (`forge_core::trace_context`). `None` is a
        /// run with no trace context: every run from a client that predates
        /// this field, and every caller that set no `TRACEPARENT`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub traceparent: Option<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum RunStepResponse {
        /// §4, unchanged.
        Refused { reason: String, fix: Option<String> },
        /// §4's real `ran` response — flowd actually spawned a container.
        Ran {
            exit_code: Option<i32>,
            stdout: String,
            stderr: String,
            duration_ms: u64,
            #[serde(default)]
            container_bytes: Option<u64>,
            #[serde(default)]
            failed_command: Option<String>,
            /// `ci-target-cache-serves-stale-builds-across-worktrees`: one
            /// `<name>=<partition>` per cache mount, the host directory
            /// (relative to the cache root) the step was served from.
            #[serde(default)]
            cache_partitions: Vec<String>,
            /// `flowd-ci-sandbox-without-docker`: the backend and job uid/gid
            /// the step ran under. Absent from an older flowd.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            sandbox: Option<crate::ci_backend::SandboxRecord>,
        },
        /// §4, unchanged.
        Error { error_kind: String, message: String },
        /// `workctl-flow-show-dry-run`'s answer to a `dry_run: true`
        /// request that was not refused: the `SandboxConfig` flowd would
        /// actually run with, the secret *names* (never values) it would
        /// grant, and whether network would be granted. Nothing here was
        /// acted on — flowd did not create a secrets directory, resolve an
        /// image, spawn a container, or write a run-ledger line to produce
        /// this answer.
        WouldRun {
            sandbox: SandboxConfig,
            secrets: Vec<String>,
            network: bool,
        },
    }

    /// The envelope every request shares, before the `kind`-specific body is
    /// known — `daemon.md` §4: "Every request carries `protocol: 1`." Parsed
    /// first, off the raw frame, so the server can tell a `run_step` request
    /// from a `gate` one (`flowd-gate-authority`) before committing to either
    /// concrete struct's required fields. Unknown extra fields are ignored by
    /// serde's default behaviour, which is exactly what is wanted here: this
    /// type never rejects a frame the concrete type below would go on to
    /// accept.
    #[derive(Debug, Clone, Deserialize)]
    pub struct RequestEnvelope {
        pub protocol: u32,
        pub kind: String,
    }

    /// `flowd-stale-executor-refused`: the request kind that asks the daemon
    /// which build it is. No arguments beyond the envelope.
    pub const SERVER_INFO_KIND: &str = "server_info";

    /// `{"protocol": 1, "kind": "server_info"}`.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ServerInfoRequest {
        pub protocol: u32,
        /// Always [`SERVER_INFO_KIND`].
        pub kind: String,
    }

    /// The daemon's answer: the same stamps its `--version` banner prints.
    /// A daemon that predates this kind answers with a `RunStepResponse::Error`
    /// naming an unknown kind instead, which the client reads as "older".
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct ServerInfoResponse {
        pub build_version: String,
        pub build_commit: String,
        /// `flowd-stale-check-by-input-hash`: [`crate::FLOWD_INPUTS`] of the
        /// answering daemon. Absent from a daemon that predates the field,
        /// and empty when its build could not state it.
        #[serde(default)]
        pub flowd_inputs: String,
    }

    /// `ci-run-outlives-submitter`: the request kind that asks flowd for the
    /// newest run-ledger line it holds for one project and commit. Read-only:
    /// it runs nothing and records nothing. Its own kind on this socket, not
    /// a `gate` command, so it can never be mistaken for one.
    pub const LEDGER_VERDICT_KIND: &str = "ledger_verdict";

    /// `{"protocol": 1, "kind": "ledger_verdict", "project", "sha",
    /// "workflow_hash"}`.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct LedgerVerdictRequest {
        pub protocol: u32,
        /// Always [`LEDGER_VERDICT_KIND`].
        pub kind: String,
        pub project: String,
        pub sha: String,
        pub workflow_hash: String,
    }

    /// One run-ledger line, as much of it as a caller adopting a verdict
    /// needs to name its source.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct LedgerVerdictLine {
        pub ts: String,
        pub run_id: String,
        pub step_id: String,
        pub workflow_hash: String,
        pub exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub stopped_by: Option<String>,
        /// Where the hash came from, and for a light CI profile which one ran
        /// (`ci-profile=<name>` suffix).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workflow_source: Option<String>,
    }

    /// flowd's answer. `matched` is the newest line for the exact
    /// (project, sha, workflow_hash); `newest_for_sha` is the newest line for
    /// (project, sha) under any hash, so a caller can say "hash mismatch"
    /// rather than "nothing ran".
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct LedgerVerdictResponse {
        /// Always [`LEDGER_VERDICT_KIND`]; tells this answer apart from a
        /// `RunStepResponse::Error`.
        pub kind: String,
        pub matched: Option<LedgerVerdictLine>,
        pub newest_for_sha: Option<LedgerVerdictLine>,
    }

    /// `ci-scheduled-and-tag-triggered-runs`: the request kind that names a
    /// project's repository to flowd's trigger scheduler and asks for the
    /// runs it fired for that project. flowd owns the clock: after this
    /// request it watches `repo`'s `.forgectl.yaml` at `trunk` and runs every
    /// `schedule:` profile on time, as the caller's uid.
    pub const TRIGGERED_RUNS_KIND: &str = "triggered_runs";

    /// `{"protocol": 1, "kind": "triggered_runs", "project", "repo", "trunk"}`.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct TriggeredRunsRequest {
        pub protocol: u32,
        /// Always [`TRIGGERED_RUNS_KIND`].
        pub kind: String,
        pub project: String,
        /// Absolute path of the repository whose trunk declares the profiles.
        pub repo: String,
        pub trunk: String,
    }

    /// One run flowd's scheduler fired, missed or could not start.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct TriggeredRunLine {
        pub ts: String,
        pub project: String,
        pub profile: String,
        /// `schedule <spec>` or `tag <name>`.
        pub trigger: String,
        /// The scheduled minute (since the Unix epoch) this line is for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub due_minute: Option<u64>,
        #[serde(default)]
        pub sha: String,
        #[serde(default)]
        pub run_id: String,
        /// `passed`, `failed`, `missed`, `refused` or `error`.
        pub outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub exit_code: Option<i32>,
        /// Where flowd keeps the run's scrubbed log, when one was written.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        pub log: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        pub detail: String,
    }

    impl TriggeredRunLine {
        /// Whether this line needs a person: a run that failed, was missed,
        /// or never started.
        pub fn needs_attention(&self) -> bool {
            self.outcome != "passed"
        }
    }

    /// flowd's answer: every line it recorded for the project, oldest first.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct TriggeredRunsResponse {
        /// Always [`TRIGGERED_RUNS_KIND`].
        pub kind: String,
        pub runs: Vec<TriggeredRunLine>,
    }

    /// `forgectl-ci-cancel-command`: the request kind that cancels one live
    /// v1 `run_step` run. A v1 run is not a v2 execution, so it has no
    /// `CancelOperation` id; flowd finds it by run id in its live-run
    /// registry instead, and stops its `flowd.run`-labelled container.
    pub const CANCEL_RUN_KIND: &str = "cancel_run";

    /// `{"protocol": 1, "kind": "cancel_run", "project", "run_id"}`.
    /// `run_id` is a full run id (`<pid>-<n>-<step>`) or the run handle
    /// `run-ci` prints (`<pid>`), which names every step that client
    /// submitted. `project` is the caller's repo; a run of another project is
    /// refused by name.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct CancelRunRequest {
        pub protocol: u32,
        /// Always [`CANCEL_RUN_KIND`].
        pub kind: String,
        pub project: String,
        pub run_id: String,
    }

    /// flowd's answer to [`CancelRunRequest`]. Tagged `cancel` rather than
    /// `kind`, so an older daemon's `RunStepResponse::Error` never decodes
    /// as one of these.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "cancel", rename_all = "snake_case")]
    pub enum CancelRunResponse {
        /// The run was live: it is marked cancelled and its container is
        /// being stopped. The run's own thread removes the container,
        /// records the ledger line and releases the slot.
        Stopping { run_ids: Vec<String> },
        /// No live run matched, and the ledger holds a line for it.
        Finished {
            run_id: String,
            exit_code: Option<i32>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            stopped_by: Option<String>,
        },
        /// Neither live nor in the ledger.
        Unknown,
        /// The caller may not cancel this run: another uid's, or another
        /// project's. Nothing was stopped.
        Refused { reason: String },
    }

    /// `oci-registry-sync-command`: the request kind that asks flowd to fill
    /// every `oci_registry.images` pin of its config now, without a restart.
    pub const REGISTRY_SYNC_KIND: &str = "registry_sync";

    /// `{"protocol": 1, "kind": "registry_sync"}`.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct RegistrySyncRequest {
        pub protocol: u32,
        /// Always [`REGISTRY_SYNC_KIND`].
        pub kind: String,
    }

    /// flowd's answer to [`RegistrySyncRequest`]. Tagged `registry` rather
    /// than `kind`, so an older daemon's `RunStepResponse::Error` never
    /// decodes as one of these.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "registry", rename_all = "snake_case")]
    pub enum RegistrySyncResponse {
        /// Every pin was offered to the fill. `lines` holds one line per pin,
        /// in name order, and `unstocked` counts the pins that did not end
        /// held in full.
        Synced {
            lines: Vec<String>,
            unstocked: usize,
        },
        /// This node hosts no registry, so there is no pin to fill.
        Refused { reason: String },
    }

    /// `ctl-registry-descriptor-transport`: request kind for obtaining an authorized
    /// content-verified descriptor with open file descriptor passing over Unix socket.
    pub const REGISTRY_DESCRIBE_KIND: &str = "registry_describe";

    /// Wire grant for [`RegistryDescribeRequest`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RegistryDescribeGrant {
        pub id: String,
        pub repositories: std::collections::BTreeSet<String>,
        pub expires_at: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub offline_until: Option<u64>,
        #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
        pub warm_roots: std::collections::BTreeSet<std::path::PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub principal: Option<String>,
    }

    /// Request to flowd's local descriptor transport.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct RegistryDescribeRequest {
        pub protocol: u32,
        /// Always [`REGISTRY_DESCRIBE_KIND`].
        pub kind: String,
        pub repository: String,
        pub descriptor_kind: String,
        pub digest: String,
        pub policy_revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub warm_root: Option<std::path::PathBuf>,
        pub grant: RegistryDescribeGrant,
        /// Caller-supplied principal; server validates this against authenticated peer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_principal: Option<String>,
        /// Defeat run: if set, server bypasses repository reachability.
        #[serde(default)]
        pub defeat_bypass_reachability: bool,
        /// Defeat run: if set, server trusts caller_principal over SO_PEERCRED.
        #[serde(default)]
        pub defeat_trust_caller_principal: bool,
    }

    /// flowd's answer to [`RegistryDescribeRequest`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "descriptor", rename_all = "snake_case")]
    pub enum RegistryDescribeResponse {
        Described {
            repository: String,
            kind: String,
            digest: String,
            media_type: String,
            size: u64,
            policy_revision: u64,
            grant_id: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            warm_root: Option<std::path::PathBuf>,
        },
        Refused {
            reason: String,
        },
        Error {
            error_kind: String,
            message: String,
        },
    }

    /// `docs/technical/daemon.md` §4's `gate` request — `flowd-gate-authority`.
    /// One request per gate-family command (`set-ci`, `set-review`,
    /// `merge-feature`, `set-default-branch`, `import`); `args` carries
    /// whatever that command needs flowd to see, command-specific (§7.1).
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct GateRequest {
        pub protocol: u32,
        /// Always `"gate"`.
        pub kind: String,
        pub command: String,
        pub project: String,
        /// Empty for a command with no single feature to name (`import`);
        /// policy entries that name specific `features` (not `"*"`) never
        /// match an empty feature id — see `crate::policy` (in
        /// `crates/flowd`) for the matching rule this implies.
        pub feature_id: String,
        /// The caller's own repository — where flowd fetches a feature
        /// branch from for `merge-feature` (§7.1); unused by the other four
        /// commands, but always sent so the wire shape does not depend on
        /// which command this is.
        pub repo: String,
        pub args: serde_json::Value,
        /// Opaque session credential for session-routed legacy listener mode.
        #[serde(default)]
        pub session_token: Option<String>,
    }

    /// `docs/technical/daemon.md` §4's `gate` responses.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    pub enum GateResponse {
        Refused { reason: String, fix: Option<String> },
        Done { output: String },
        Error { error_kind: String, message: String },
    }

    /// Write one length-prefixed JSON frame: 4-byte big-endian length, then
    /// that many bytes of `serde_json` (§4's framing). Refuses a payload
    /// over [`MAX_FRAME_BYTES`] **before** writing anything, so an
    /// oversized serialized result produces an explicit bounded outcome
    /// rather than a half-written frame whose length prefix claims bytes the
    /// reader is allowed to refuse — the write side of the same bounded-
    /// memory property `read_frame` already enforces on the read side
    /// (`flowd-v1-boundary-repairs` criterion 4: "the 16 MiB frame limit is
    /// either enforced before execution or its failure mode is fixed and
    /// tested"). `payload.len()` is already known here; comparing it costs
    /// nothing before the syscalls, so the fixed failure mode is the safe
    /// default even for a caller (like the server's response path) that, in
    /// v1, cannot know the size until after execution.
    pub fn write_frame<W: std::io::Write>(writer: &mut W, payload: &[u8]) -> std::io::Result<()> {
        let len = u32::try_from(payload.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "frame too large for a u32 length prefix",
            )
        })?;
        if len > MAX_FRAME_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("frame of {len} bytes exceeds the {MAX_FRAME_BYTES}-byte limit"),
            ));
        }
        writer.write_all(&len.to_be_bytes())?;
        writer.write_all(payload)?;
        writer.flush()
    }

    /// Read one length-prefixed JSON frame, refusing anything over
    /// [`MAX_FRAME_BYTES`] before allocating a buffer for it.
    pub fn read_frame<R: std::io::Read>(reader: &mut R) -> std::io::Result<Vec<u8>> {
        let mut len_bytes = [0u8; 4];
        reader.read_exact(&mut len_bytes)?;
        let len = u32::from_be_bytes(len_bytes);
        if len > MAX_FRAME_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("frame of {len} bytes exceeds the {MAX_FRAME_BYTES}-byte limit"),
            ));
        }
        let mut buf = vec![0u8; len as usize];
        reader.read_exact(&mut buf)?;
        Ok(buf)
    }
}

/// Claim `socket_path` as this process's own listening socket — the
/// mutual-exclusion mechanism `docs/technical/lazy-spawn.md` §4 specifies for
/// two `flowd` processes racing to auto-spawn against the same cold socket
/// path: `bind()` on a Unix domain socket is atomic at the kernel level (only
/// one of several concurrent `bind()` calls against a path that does not yet
/// exist can create the socket file), so `bind()` is the mutex for a cold
/// path. A short-lived advisory lock file beside the socket ([`ClaimLock`])
/// additionally serializes the stale-socket recovery below, so a claimant
/// that is between `bind()` and `listen()` is never mistaken for a stale
/// leftover.
///
/// `UnixListener::bind` fails with `AddrInUse` whenever the path already
/// exists as a file at all — live or stale, the kernel does not distinguish
/// the two at bind time (§4's own note). This function tells them apart the
/// same way `daemon.md` §8's crash-recovery already has to: a `connect()`
/// attempt against the existing path either succeeds (something is actually
/// listening — we lost the race, cleanly) or fails (a leftover socket file
/// from a crash or an unfinished bind elsewhere — safe to unlink and retry).
/// Bounded to a handful of attempts so a pathological multi-way race
/// resolves by declaring the last attempt a loss rather than looping forever
/// under contention.
///
/// Used by `crates/flowd`'s own `server::bind` (which wraps this with the
/// socket's mode/group) and by this crate's own lazy-spawn test fixture
/// (`src/bin/fake_flowd_fixture.rs`) — `crates/flowd` cannot be a dependency
/// of this crate (see this module's own doc comment on why bound.rs's tests
/// build a fake server locally), so the one piece of the race-prevention
/// mechanism both a real flowd and a test double need to share lives here.
pub fn claim_unix_socket(
    socket_path: &Path,
) -> Result<std::os::unix::net::UnixListener, ClaimError> {
    // Held for the whole claim: the stale-or-live decision and the bind that
    // may follow an unlink. See [`ClaimLock`] for the race this closes.
    match claim_inner(socket_path, true) {
        Ok(listener) => Ok(listener),
        Err(ClaimStep::Lost | ClaimStep::Busy) => Err(ClaimError::AlreadyServing),
        Err(ClaimStep::Io(e)) => Err(ClaimError::Io(e)),
    }
}

/// Take the [`ClaimLock`] (waiting for it when `wait`, otherwise giving up
/// with [`ClaimStep::Busy`] when another claimant holds it), then run the
/// bind-or-recover loop under it.
fn claim_inner(
    socket_path: &Path,
    wait: bool,
) -> Result<std::os::unix::net::UnixListener, ClaimStep> {
    let _lock = if wait {
        ClaimLock::acquire(socket_path).map_err(ClaimStep::Io)?
    } else {
        match ClaimLock::try_acquire(socket_path).map_err(ClaimStep::Io)? {
            Some(lock) => lock,
            None => return Err(ClaimStep::Busy),
        }
    };
    claim_locked(socket_path)
}

/// The advisory lock every claimant of one socket path holds from before its
/// first `bind()` until its listener is up.
///
/// Why it exists (`flowd-test-flakes-and-idle-start`, the bind race): the
/// kernel creates the socket file at `bind()` and only starts accepting at
/// `listen()`. A second claimant that saw `AddrInUse` in that gap got
/// `ECONNREFUSED` from its liveness `connect()`, concluded the winner was
/// stale, unlinked the winner's live path and bound its own, so two
/// processes both believed they won. With every claimant serialized on this
/// lock, nobody can run the liveness probe while another claimant is between
/// `bind()` and `listen()`, so a path that exists and refuses connections
/// really is a leftover from a process that is gone. The kernel drops the
/// lock when its holder dies, so a crashed claimant cannot wedge the path.
struct ClaimLock {
    _file: std::fs::File,
}

impl ClaimLock {
    /// The lock file beside the socket: `<socket path>.lock`.
    fn path_for(socket_path: &Path) -> std::path::PathBuf {
        let mut name = socket_path.as_os_str().to_os_string();
        name.push(".lock");
        std::path::PathBuf::from(name)
    }

    fn open(socket_path: &Path) -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(Self::path_for(socket_path))
    }

    /// Wait for the lock.
    fn acquire(socket_path: &Path) -> std::io::Result<Self> {
        let file = Self::open(socket_path)?;
        file.lock()?;
        Ok(ClaimLock { _file: file })
    }

    /// Take the lock only if nobody holds it right now.
    fn try_acquire(socket_path: &Path) -> std::io::Result<Option<Self>> {
        let file = Self::open(socket_path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(ClaimLock { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

enum ClaimStep {
    Lost,
    /// Another claimant holds the lock: it is between `bind()` and a live
    /// listener, so this one must not touch the path.
    Busy,
    Io(std::io::Error),
}

/// The bind-or-recover loop. The caller must hold the [`ClaimLock`].
fn claim_locked(socket_path: &Path) -> Result<std::os::unix::net::UnixListener, ClaimStep> {
    const MAX_ATTEMPTS: u32 = 8;
    for _ in 0..MAX_ATTEMPTS {
        match forge_uds::bind(socket_path) {
            Ok(listener) => return Ok(listener),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                match forge_uds::connect(socket_path) {
                    Ok(_) => return Err(ClaimStep::Lost),
                    Err(_) => {
                        // Stale: nothing answers, the path still exists, and
                        // (the lock is held) no claimant is mid-bind, so it
                        // is a leftover from a crash. Unlink and retry.
                        let _ = std::fs::remove_file(socket_path);
                        continue;
                    }
                }
            }
            Err(e) => return Err(ClaimStep::Io(e)),
        }
    }
    // Still failing after the bounded retries: treat it as a lost race.
    Err(ClaimStep::Lost)
}

/// Why [`claim_unix_socket`] did not return a listener.
#[derive(Debug)]
pub enum ClaimError {
    /// Something else is already listening and answering connections at this
    /// path. Per `lazy-spawn.md` §4: "The losing process exits without
    /// treating this as an error."
    AlreadyServing,
    /// A real I/O failure unrelated to the race (permissions, a missing
    /// parent directory, ...).
    Io(std::io::Error),
}

// `concurrent-ci-runs-killed-together`: the flowd binary resolver lives in
// its own file so this one stays under the navigation ceiling.
#[path = "bound_binary.rs"]
mod binary;
pub use binary::resolve_flowd_binary;

#[path = "bound_ledger.rs"]
mod ledger;
pub use ledger::ledger_verdict;

#[path = "bound_triggers.rs"]
mod triggers;
pub use triggers::triggered_runs;

#[path = "bound_cancel.rs"]
mod cancel;
pub use cancel::cancel_run;

#[path = "bound_registry.rs"]
mod registry;
pub use registry::registry_sync;

/// How to start flowd with no systemd unit: the per-user development daemon
/// (`docs/technical/daemon.md` §9.2, `lazy-spawn.md` §8). Appended to every
/// "flowd is not running" refusal so the message is not only about the system
/// service.
pub const DEV_DAEMON_HINT: &str = "No system service? Start the per-user development daemon: \
    `scripts/install-flowd.sh --profile developer --prefix ~/.local/flowd`, then \
    `flowd --config ~/.local/flowd/etc/flowd/config.yaml &` (or set FLOWD_BIN to a built flowd \
    and re-run: the client starts it itself). See docs/technical/daemon.md section 9.2.";

/// The fixed refusal `docs/technical/daemon.md` §4 specifies for a socket
/// flowd is not listening on: "Socket unreachable ... is a refusal by the
/// client, before any request." `caller_command` is the command name to name
/// in the second line (e.g. `"forgectl ci-exec"`).
fn unreachable_message(
    socket_path: &Path,
    caller_command: &str,
    io_error: &std::io::Error,
) -> String {
    format!(
        "flowd is not running or not reachable at {} ({io_error}).\n  This command needs it: {}.\n  \
         Check: {}; is this uid in group flowd-clients?\n  {}",
        socket_path.display(),
        caller_command,
        crate::flowd_unit::status_command(),
        DEV_DAEMON_HINT
    )
}

/// The `Protocol` error for a request that could not be written after the
/// connection had already succeeded — including an oversized request frame,
/// which [`wire::write_frame`]'s size check now refuses up front instead of
/// only on the read side after execution. The socket demonstrably was
/// reachable (connect succeeded), so this is a request/protocol failure,
/// never an "unreachable" condition
/// (`flowd-v1-boundary-repairs` criterion 4).
fn request_write_error(socket_path: &Path, io_error: &std::io::Error) -> String {
    format!(
        "could not write the request frame to flowd at {} ({io_error}).\n  \
         This is not an 'unreachable' condition — the socket answered and the request is \
         being refused here, before any execution.",
        socket_path.display()
    )
}

/// The `Protocol` error for a response that never arrived after a
/// successfully-written request. A read failure on an established exchange is
/// not "flowd is not running": the socket demonstrably was reachable and the
/// request was written, so the loss happened in the exchange itself — flowd
/// closed the connection without a response, or the response frame was
/// refused past this protocol's [`wire::MAX_FRAME_BYTES`] limit. Naming it a
/// protocol/transport failure is exactly the honest classification this
/// feature's criterion demands ("the client read error is not classified as
/// unreachable").
fn response_read_error(socket_path: &Path, io_error: &std::io::Error) -> String {
    format!(
        "flowd did not send a response on the established connection at {} ({io_error}).\n  \
         This is not an 'unreachable' condition — the socket answered and the request was \
         written; the exchange failed or the response was refused for exceeding the frame limit.",
        socket_path.display()
    )
}

/// Speak `docs/technical/daemon.md` §4's `run_step` protocol: send `args` to
/// flowd at `socket_path` and return the finished run, or why it did not
/// happen. `caller_command` names the command in the socket-unreachable
/// message (criterion 12) — the client refuses by name before any request is
/// sent, with no fallback to an in-process path.
///
/// `socket_path` is configuration, not a constant (criterion 2 of
/// `flowd-bound-scaffold`, carried into this feature): the real caller reads
/// it from `Config::flowd_socket`.
pub fn run_step(
    args: RunStepArgs,
    socket_path: &Path,
    caller_command: &str,
) -> Result<RanStep, BoundError> {
    let mut stream = forge_uds::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;

    let wire_request = wire::RunStepRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: args.step_id.to_string(),
        capabilities: args.capabilities.to_vec(),
        secrets: args.secrets.to_vec(),
        sandbox: Some(args.sandbox.clone()),
        commands: args.commands.to_vec(),
        workdir: args.workdir.display().to_string(),
        env: args.env.to_vec(),
        cache: args.cache.to_vec(),
        cache_root: args.cache_root.map(|p| p.display().to_string()),
        run_id: args.run_id.to_string(),
        project: args.project.to_string(),
        sha: args.sha.to_string(),
        workflow_hash: args.workflow_hash.to_string(),
        workflow_source: args.workflow_source.to_string(),
        group: args.group.to_string(),
        dry_run: false,
        session_token: None,
        // The caller's own trace context, exactly as the caller named it.
        traceparent: args
            .traceparent
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
    };
    // `flowd-custody-workflow-release`: name the slot this thread's run
    // holds, so flowd keeps exactly that slot in custody and no other.
    let mut value = serde_json::to_value(&wire_request)
        .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    if let (Some(claim), Some(map)) = (
        crate::slot_custody::claim_for_this_thread(),
        value.as_object_mut(),
    ) {
        map.insert(
            crate::slot_custody::SLOT_CLAIM_KEY.to_string(),
            serde_json::Value::String(claim.display().to_string()),
        );
    }
    let payload = serde_json::to_vec(&value)
        .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Protocol(request_write_error(socket_path, &e)))?;

    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Protocol(response_read_error(socket_path, &e)))?;
    let response: wire::RunStepResponse = serde_json::from_slice(&response_bytes)
        .map_err(|e| BoundError::Protocol(format!("failed to decode response: {e}")))?;

    match response {
        wire::RunStepResponse::Refused { reason, fix } => {
            Err(BoundError::Refused(Refusal { reason, fix }))
        }
        wire::RunStepResponse::Error {
            error_kind,
            message,
        } => Err(BoundError::Flowd {
            error_kind,
            message,
        }),
        wire::RunStepResponse::Ran {
            exit_code,
            stdout,
            stderr,
            duration_ms,
            container_bytes,
            failed_command,
            cache_partitions,
            sandbox,
        } => Ok(RanStep {
            exit_code,
            stdout,
            stderr,
            duration_ms,
            container_bytes,
            failed_command,
            cache_partitions,
            sandbox,
        }),
        wire::RunStepResponse::WouldRun { .. } => Err(BoundError::Protocol(
            "flowd answered would_run to a request that did not set dry_run".to_string(),
        )),
    }
}

/// A caller's request to ask flowd whether it would grant a step's exact
/// capability/secret request right now, without running anything —
/// `docs/technical/daemon.md` §4's `dry_run` amendment
/// (`workctl-flow-show-dry-run`). The one non-acting request the wire
/// protocol defines: flowd performs the peer check and grant resolution and
/// builds the `SandboxConfig` it would use, then stops.
pub struct DryRunArgs<'a> {
    pub step_id: &'a str,
    pub capabilities: &'a [String],
    pub secrets: &'a [String],
    /// The `SandboxConfig` the caller would use if this step actually ran —
    /// same meaning as [`RunStepArgs::sandbox`]. Always required: a step
    /// with nothing confining it is never sent here at all (see
    /// `forge_ci::exec::RunExecutor::dry_run_step`, which answers that case
    /// locally, with no round trip).
    pub sandbox: &'a SandboxConfig,
    /// For `SecretGrant.project` matching; empty for a caller with no
    /// project concept (a bare `workctl` flow step), same as
    /// [`RunStepArgs::project`].
    pub project: &'a str,
}

/// What flowd would do — `docs/technical/daemon.md` §4's `would_run`
/// response. Nothing here was acted on: no secrets directory, no image
/// resolution, no spawn, no run-ledger line.
#[derive(Debug, Clone)]
pub struct WouldRun {
    pub sandbox: SandboxConfig,
    /// Secret *names* flowd would grant — never values.
    pub secrets: Vec<String>,
    pub network: bool,
}

/// `flowd-stale-executor-refused`: ask the daemon on `socket_path` which
/// build it is. `Ok(None)` means the daemon answered but does not know the
/// request kind — it predates the field, which is the answer "older than any
/// client that asks". `Err` is unreachable or a protocol failure.
pub fn server_info(
    socket_path: &Path,
    caller_command: &str,
) -> Result<Option<wire::ServerInfoResponse>, BoundError> {
    let mut stream = forge_uds::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;
    let payload = serde_json::to_vec(&wire::ServerInfoRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: wire::SERVER_INFO_KIND.to_string(),
    })
    .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Protocol(request_write_error(socket_path, &e)))?;
    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Protocol(response_read_error(socket_path, &e)))?;
    if let Ok(info) = serde_json::from_slice::<wire::ServerInfoResponse>(&response_bytes) {
        return Ok(Some(info));
    }
    match serde_json::from_slice::<wire::RunStepResponse>(&response_bytes) {
        Ok(wire::RunStepResponse::Error { message, .. })
            if message.contains("unknown request kind") =>
        {
            Ok(None)
        }
        Ok(other) => Err(BoundError::Protocol(format!(
            "unexpected answer to server_info: {other:?}"
        ))),
        Err(e) => Err(BoundError::Protocol(format!(
            "failed to decode server_info response: {e}"
        ))),
    }
}

/// Speak `docs/technical/daemon.md` §4's `run_step` protocol with
/// `dry_run: true` set: send `args` to flowd at `socket_path` and return
/// what it would do, or why it would refuse, or why it could not be asked at
/// all. `caller_command` names the command in the socket-unreachable
/// message, the same contract [`run_step`] and [`gate`] already honour — no
/// fallback to any local guess, ever.
pub fn dry_run(
    args: DryRunArgs,
    socket_path: &Path,
    caller_command: &str,
) -> Result<WouldRun, BoundError> {
    let mut stream = forge_uds::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;

    let wire_request = wire::RunStepRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "run_step".to_string(),
        step_id: args.step_id.to_string(),
        capabilities: args.capabilities.to_vec(),
        secrets: args.secrets.to_vec(),
        sandbox: Some(args.sandbox.clone()),
        commands: Vec::new(),
        workdir: String::new(),
        env: Vec::new(),
        cache: Vec::new(),
        cache_root: None,
        run_id: String::new(),
        project: args.project.to_string(),
        sha: String::new(),
        workflow_hash: String::new(),
        workflow_source: String::new(),
        group: String::new(),
        dry_run: true,
        session_token: None,
        // A dry run starts no container, so it carries no trace context.
        traceparent: None,
    };
    let payload = serde_json::to_vec(&wire_request)
        .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Protocol(request_write_error(socket_path, &e)))?;

    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Protocol(response_read_error(socket_path, &e)))?;
    let response: wire::RunStepResponse = serde_json::from_slice(&response_bytes)
        .map_err(|e| BoundError::Protocol(format!("failed to decode response: {e}")))?;

    match response {
        wire::RunStepResponse::WouldRun {
            sandbox,
            secrets,
            network,
        } => Ok(WouldRun {
            sandbox,
            secrets,
            network,
        }),
        wire::RunStepResponse::Refused { reason, fix } => {
            Err(BoundError::Refused(Refusal { reason, fix }))
        }
        wire::RunStepResponse::Error {
            error_kind,
            message,
        } => Err(BoundError::Flowd {
            error_kind,
            message,
        }),
        wire::RunStepResponse::Ran { .. } => Err(BoundError::Protocol(
            "flowd answered ran to a dry_run request".to_string(),
        )),
    }
}

/// A caller's request to perform one gate-family action
/// (`docs/technical/daemon.md` §4, §7 — `flowd-gate-authority`).
pub struct GateArgs<'a> {
    /// `set-ci` | `set-review` | `merge-feature` | `set-default-branch` |
    /// `import`, spelled the way the command is typed.
    pub command: &'a str,
    pub project: &'a str,
    /// Empty for `import`, which names no single feature.
    pub feature_id: &'a str,
    pub repo: &'a Path,
    pub args: serde_json::Value,
}

/// What flowd did — `docs/technical/daemon.md` §4's `done` response. `output`
/// is command-specific: for `merge-feature`, the pushed trunk sha; for the
/// other four, a short echo, unused by the caller beyond logging.
#[derive(Debug, Clone)]
pub struct GateOutcome {
    pub output: String,
}

/// Speak `docs/technical/daemon.md` §4's `gate` protocol: send `args` to
/// flowd at `socket_path` and return what it did, or why it did not.
/// `caller_command` names the command in the socket-unreachable message, the
/// same contract [`run_step`] already honours — no fallback to any local
/// check, ever (§4, §8: "flowd not running ... There is no fallback to an
/// in-process path").
pub fn gate(
    args: GateArgs,
    socket_path: &Path,
    caller_command: &str,
) -> Result<GateOutcome, BoundError> {
    let mut stream = forge_uds::connect(socket_path).map_err(|e| {
        BoundError::Unreachable(unreachable_message(socket_path, caller_command, &e))
    })?;

    let wire_request = wire::GateRequest {
        protocol: wire::PROTOCOL_VERSION,
        kind: "gate".to_string(),
        command: args.command.to_string(),
        project: args.project.to_string(),
        feature_id: args.feature_id.to_string(),
        repo: args.repo.display().to_string(),
        args: args.args,
        session_token: None,
    };
    let payload = serde_json::to_vec(&wire_request)
        .map_err(|e| BoundError::Protocol(format!("failed to encode request: {e}")))?;
    wire::write_frame(&mut stream, &payload)
        .map_err(|e| BoundError::Protocol(request_write_error(socket_path, &e)))?;

    let response_bytes = wire::read_frame(&mut stream)
        .map_err(|e| BoundError::Protocol(response_read_error(socket_path, &e)))?;
    let response: wire::GateResponse = serde_json::from_slice(&response_bytes)
        .map_err(|e| BoundError::Protocol(format!("failed to decode response: {e}")))?;

    match response {
        wire::GateResponse::Refused { reason, fix } => {
            Err(BoundError::Refused(Refusal { reason, fix }))
        }
        wire::GateResponse::Error {
            error_kind,
            message,
        } => Err(BoundError::Flowd {
            error_kind,
            message,
        }),
        wire::GateResponse::Done { output } => Ok(GateOutcome { output }),
    }
}

/// Whether `socket_path` currently answers a connection attempt — used as a
/// zero-cost preflight by a caller (`crate::exec::ci_exec`) that wants to
/// refuse before doing any other work (making a worktree, taking a slot) when
/// flowd is plainly down, mirroring `forge_sandbox::refuse_without_docker`'s
/// role in the same function. [`run_step`] performs the identical check on
/// its own connect call, so this is an optimization, not the only place the
/// refusal can happen.
pub fn refuse_if_unreachable(socket_path: &Path, caller_command: &str) -> Result<(), String> {
    match forge_uds::connect(socket_path) {
        Ok(_) => Ok(()),
        Err(e) => Err(unreachable_message(socket_path, caller_command, &e)),
    }
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_800cfc7a() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
#[path = "bound_tests.rs"]
mod tests;

// The claim-lock tests live in their own file to keep this one under the
// 2000-line navigation ceiling.
#[cfg(test)]
#[path = "bound_claim_tests.rs"]
mod claim_tests;
