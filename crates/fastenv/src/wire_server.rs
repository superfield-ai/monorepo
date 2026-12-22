// wire_server.rs — the version 1 lifecycle server: the fastenv side of the
// runtime contract, over the real unix socket.
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md ("Runtime contract, version 1", and
//     "The version 1 lifecycle server, as implemented")
//   - docs/technical/runtime-architecture/04-fastenv-service.md
//
// This is the server half of `backend.rs`. It serves a negotiated, bounded
// version 1 connection and wires together the libraries the dependency
// features built, each one at the boundary that owns it:
//
//   - `socket_grant` gates every request line. Authority is the token and the
//     kernel's view of the process that wrote the line, never a request field.
//   - `journal` makes intent durable before any effect and the result durable
//     before the reply. A repeated request ID returns the stored operation.
//     A mutation names the exact incarnation it targets.
//   - `quota::admission` reserves memory, CPU, pids, disk and a container slot
//     atomically, up the grant chain, before anything is launched.
//   - `run_cgroup` makes the incarnation's cgroup, named `inc-<incarnation>`,
//     so the journalled identity and `recovery` can prove membership.
//   - `launcher::barrier` holds the job after every containment layer is
//     installed and before any image code runs. The daemon holds the only
//     write end, so a daemon that dies releases nothing.
//   - `recovery::reconcile` runs once at open, before the first accept, and
//     adopts, kills or refuses by proven process identity.
//   - `reservations` owns the deployment controller lease, its monotonically
//     fenced epochs and the atomic worker-type and ancestry-budget replica
//     reservations. Opening expires every lease the previous daemon held and
//     preserves every replica reservation.
//   - `relay` is the only way across the grant namespace's loopback-only line.
//     `prepare` makes every TCP pair the job will ever have as a setup-time
//     socketpair, before the launcher starts it, charges them to the ledger,
//     and installs the job's ends in the launcher. The daemon keeps the peer
//     ends and sends no descriptor afterwards. A destination is the operator's
//     declaration for the endpoint id a slot is bound to, resolved on connect;
//     `stop` and `remove` revoke the grant, which closes pairs in flight.
//   - `watchdog` holds every timed job's wall-clock deadline in a separate
//     process. This daemon runs no deadline timer of its own: it admits a timed
//     job only while a live domain watchdog exists, enrolls the deadline
//     durably with the pinned process identity, releases the job's barrier only
//     against an acknowledgment at the live watchdog's epoch, and at restart
//     re-checks every deadline it previously admitted.
//
// Rules this file keeps:
//   - Only implemented operations are advertised. `capabilities` reports the
//     seven mutations below, plus the nesting operations of `nest_wire` when
//     the daemon is configured with a nesting service (`Config::nest`) and
//     nothing else. `Capabilities::admit` refuses every other operation by name
//     before any side effect, and a nesting frame to a daemon without the
//     service is refused by name the same way.
//   - `credentials.mode` is `none` unless the operator enrolls a CCSD receipt issuer
//     (`Config::activation`). Then `ccsd-proxy` is served as a gate only: `prepare`
//     records an activation nonce, `activate` verifies a presented receipt in full and
//     consumes it durably before the barrier is released, and a job with no verified
//     receipt runs no code (`activation.rs`). `file` stays refused by name. The receipt is
//     `ccsd-protocol` message type 66 (decided from canon, 6 November 2026). It arrives over
//     the socket in a `present_receipt` frame, or in process (`Server::present_receipt`).
//     Such a daemon also serves CCSD's lifecycle watcher `attest` and `attest_snapshot`
//     (`attest_wire.rs`), and advertises the three frames.
//   - A process is only ever signalled through a pidfd whose observed start
//     time and cgroup equal the ones the journal recorded for the incarnation
//     the request named. A PID that fails any part is never signalled.
//   - There is no host root, no host-account change, and no fallback to a
//     weaker provider. A refusal is the answer, never a retry somewhere else.
//
// A wall-clock deadline is not a static capability of this provider: it holds
// only while a live domain watchdog has acknowledged it. A `prepare` of a timed
// job on a domain with no live watchdog, or one the watchdog does not
// acknowledge, is refused by field (`limits.wall_clock_secs`) naming the
// `deadline` capability, and the job is left behind its barrier for cleanup.
//
// `replace` is a compare-and-swap on the service's current generation. It
// stores the new immutable spec, then allocates the next generation in the
// journal under the same lock that compares it, and touches no incarnation:
// a running incarnation keeps its own generation's spec until the caller
// stops it, by its exact incarnation, through its pidfd. The new generation
// runs only through a fresh `prepare` and `activate`.
//
// `exec` runs a command in a running incarnation's containment, once per
// request ID. The journal records its intent before anything is launched, so a
// repeated request ID is answered from the record and never runs the command
// again, a changed body under the same ID is refused, and a daemon that dies
// between the launch and the durable result leaves the request `unknown` at
// restart, never re-run. The command is a fresh launch through the same
// launcher, root, volumes, environment and files as the incarnation, held at
// its own barrier, placed in the incarnation's own cgroup before it may run,
// then released and waited for. It does not join the running process's PID or
// network namespace, and it has no relay. See "exec, as implemented" in
// `service-seam.md`.
//
// Not implemented here, and not advertised: `pull`, `signal`,
// `list`, `adopt`, `events`, `logs`, `gc` and `bind_resource` over the wire (`bind_resource`
// is an in-process seam: `activation.rs`). Image admission, operator volumes and telemetry are served when
// the operator configures them (`Config::images`, `Config::volumes`,
// `Config::telemetry`) and are refused or absent otherwise. The pinned image
// tree and the attached volume are verified and fenced but the launcher does
// not run from or mount them: see "The integrated native foundation, as
// implemented" in `service-seam.md`. With no image admission the spec's digest
// is admitted by form, named in the grant, and hashed into the generation's
// immutable spec digest.
//
// The five controller and replica operations ARE served, as their own request
// family on the same version 1 connection (`reservations::ControllerOp`). They
// are not `Mutation`s, so `Capabilities::operations` -- which the shared
// adapter contract requires to hold mutation names only -- does not list them,
// and `Capabilities::admit` is not what gates them: the socket grant's own op
// table is.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::activation::{self, Activation};
use crate::backend::{
    decode_envelope, negotiate, Bounds, Capabilities, DiskBound, DiskUsage, Envelope, ExitView,
    Generation, IncarnationId, Lifecycle, Mutation, NetworkAdmission, Refusal, RequestId,
    ServiceSpec, SessionId, Snapshot, PROTOCOL_VERSION,
};
use crate::backend::{HealthState, Scope};
use crate::fd_headroom;
use crate::journal::{
    cgroup_name, Begin, Completed, Journal, JournalError, Options, Outcome, ProcessIdentity, Ticket,
};
use crate::launcher::barrier::{
    ActivationGrant, Barrier, DeliveredFile, Held, HoldLauncher, JobDelivery, JobMounts,
};
use crate::launcher::mount_points;
use crate::log_pipeline::{self, Monitoring, Pipeline, PipelineError};
use crate::quota::admission::{DiskGuarantee, DomainConfig, Ledger, Phase, StorageCapability};
use crate::quota::volume::{Access, HandOver, JournalLiveness, Life, Liveness, Volumes};
use crate::recovery::{self, Adopted, ProcessProbe, Report};
use crate::relay::{self, Readiness};
use crate::reservations::{
    ControllerEnvelope, JournalRecord, ReservationError, Reservations, Restart,
};
use crate::run_cgroup;
use crate::runtime_telemetry::{self, CollectorPolicy, RuntimeTelemetry};
use crate::socket_grant::AdmittedAuthority;
use crate::socket_grant::{self, Admit, Authority, FramedStreamReader, PeerProof, SenderPeer};
use crate::watchdog::{self, DeadlineIntent, WatchdogError, WatchdogObservation};
use crate::wire_streams::{self, EventFeed, LogFeed, LogSource, StreamKind, StreamOpen, Streams};

/// The mutations this server implements. Nothing else is advertised, and
/// `Capabilities::admit` refuses anything absent from this list by name.
pub const SERVED_MUTATIONS: [&str; 7] = [
    "create", "prepare", "activate", "replace", "stop", "exec", "remove",
];

/// The only credential mode this server serves. `file` needs a materialised
/// secret this feature does not place, and `ccsd-proxy` is refused until CCSD
/// activation binding exists (`service-seam.md`, "CCSD baseline").
pub const SERVED_CREDENTIAL_MODES: [&str; 1] = ["none"];

/// What a daemon with an enrolled CCSD receipt issuer serves in addition. Fail closed: with no
/// receipt presented, a job of this mode is prepared and held and never released.
pub const ACTIVATION_CREDENTIAL_MODES: [&str; 1] = [activation::MODE_CCSD_PROXY];

/// The controller and replica operations this server serves. They are a
/// separate request family, so they are not in [`SERVED_MUTATIONS`] and not in
/// `Capabilities::operations`: see this file's header.
pub const SERVED_CONTROLLER_OPERATIONS: [&str; 5] = crate::reservations::SERVED_OPERATIONS;

/// The only tier of the contract.
pub const TIER: &str = "grant";

/// The exit status a daemon that stopped at a [`CrashPoint`] leaves.
pub const CRASH_EXIT: i32 = 70;

// ---- configuration ----------------------------------------------------------

/// A deterministic point at which the daemon stops dead, for a crash test.
/// `serve` never sets one: only a test that constructs a [`Server`] does, and
/// it names the boundary it is proving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashPoint {
    /// Intent is durable and nothing has been done yet.
    AfterIntent,
    /// The job is launched and held, and no identity is journalled.
    AfterLaunch,
    /// The effect is complete and its result is not journalled.
    BeforeResult,
}

/// A switch that turns one protection off so a test can show it is
/// load-bearing. It exists only when debug assertions are on, so a release
/// build has no such field.
#[cfg(debug_assertions)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Defeat {
    #[default]
    None,
    /// Record a job's exit only through `stop`: the supervisor that records a job's own exit is not
    /// started, so a job that exits by itself stays `running` with no exit.
    NoNaturalExit,
    /// Drop durable request verification: the journal forgets a repeated
    /// request ID (`journal::Defeat::DisableDedup`) and the server stops
    /// returning the stored operation for one. A caller that lost a reply and
    /// retried then gets its effect a second time.
    NoDurableRequest,
    /// Drop incarnation verification: the journal stops checking the target of
    /// a mutation (`journal::Defeat::DisableIncarnationChecks`) and the server
    /// resolves a `stop` to whatever process the service runs now instead of
    /// to the incarnation the request named. A stale stop then reaches the
    /// replacement.
    NoIncarnationVerification,
    /// Drop the replica states from the capacity count
    /// (`reservations::Defeat::CountRunningOnly`): only a running replica
    /// counts against the worker type's ceiling, the way a scheduler that
    /// reads "healthy replicas" from a status API counts. Prepared, starting,
    /// draining and uncertain starts then look like free capacity.
    CountRunningReplicasOnly,
    /// Drop epoch fencing (`reservations::Defeat::NoEpochFence`): a
    /// reservation mutation is admitted whatever epoch it presents, so a stale
    /// controller keeps acting on a deployment a successor owns.
    NoEpochFence,
    /// Drop independent deadline enrollment: a timed job's wall clock is held
    /// by a thread of this daemon instead of by the domain watchdog, the way a
    /// controller that owns its own timer holds it. Nothing is enrolled and no
    /// acknowledgment is required, so a daemon that dies takes the deadline
    /// with it and the job outlives it.
    NoIndependentDeadline,
    /// Drop the mid-flight authority check of an open stream
    /// (`wire_streams::Defeat::NoRecheck`): the open is admitted once and the
    /// stream then answers from its source for as long as it is held, the way
    /// a subscription that authorizes at subscribe time behaves. A token
    /// revoked while the stream is open goes on being served.
    NoStreamRecheck,
    /// Drop the scope and principal narrowing of an event stream
    /// (`wire_streams::Defeat::NoScope`): it tails the whole domain event
    /// sequence instead of the caller's own scope, the way a shared tail of
    /// one journal does. Another principal's events then reach this caller.
    NoStreamScope,
    /// Release the entry barrier before the activation receipt is verified
    /// (`do_activate`): the job runs its code, then the receipt is checked and refused. A
    /// credentialed entrypoint that asks for its credential at once gets it.
    ReleaseBeforeReceipt,
    /// Honour a destination the job named in its relay open frame instead of
    /// the immutable endpoint id's declared one
    /// (`relay::Defeat::CallerDestination`), the way a SOCKS or an HTTP
    /// CONNECT proxy does. The job then reaches any host address it can name.
    RelayCallerDestination,
    /// Leak a relay control descriptor: the daemon installs in the job a
    /// daemon-side slot end of another incarnation's grant
    /// (`relay::Defeat::LeakControlDescriptor`). The job then drives a pair
    /// whose destination its own grant does not name.
    RelayLeakControlDescriptor,
    /// Stop binding a relay slot to one endpoint id
    /// (`relay::Defeat::NoEndpointBinding`): one granted slot reaches every
    /// endpoint the daemon declares.
    RelayNoEndpointBinding,
    /// Stop checking relay expiry and revocation on open
    /// (`relay::Defeat::NoExpiryCheck`), the way a relay that authorizes once
    /// at setup behaves.
    RelayNoExpiryCheck,
    /// Never renew a relay window (`Server::renew_relays`): a service loses its network one window
    /// after `prepare`.
    RelayNoRenewal,
    /// Renew a relay whatever the incarnation is recorded as, so a job only prepared keeps its
    /// window moving.
    RelayRenewNotRunning,
    /// Renew without asking whether the authority is ready, so a degraded journal, which may have
    /// lost a revocation, goes on renewing.
    RelayRenewDegraded,
    /// Renew a timed job's relay, as if it had no wall clock.
    RelayRenewTimedJob,
    /// Renew without asking whether the owner is enrolled, so `unenroll-controller` ends nothing.
    RelayRenewUnenrolled,
    /// Renew without asking whether the preparing token or an ancestor was revoked.
    RelayRenewRevoked,
    /// Renew while a policy-tightening transaction fences the preparing token's job.
    RelayRenewFencedJob,
    /// Drop the disjoint offset spaces of the log pipeline
    /// (`log_pipeline::Defeat::SharedOffsetSpace`): one cursor may address
    /// either stream, so a raw position presented to the public log stream is
    /// answered with whatever public bytes sit at that number instead of being
    /// refused by name.
    SharedLogOffsets,
    /// Decide about a job at restart and never again: an adopted job whose process exits afterwards
    /// stays `running`, and an `uncertain` one waits for the next restart.
    NoRecheckAfterRestart,
    /// A `stop` takes its job only after its intent is journaled and holds nobody off while it
    /// begins, so a read made before its `Stopping` record can read a dead job `running`.
    NoStopHold,
    /// A stream is opened without first deciding about the adopted jobs whose process exited, so
    /// its reader learns of such an end only from the timer or another request.
    NoStreamOpenCheck,
    /// A recovery write the journal refuses leaves the job as recorded, so a dead one reads
    /// `running`.
    NoUnrecordedHold,
    /// The journal does not hold a job whose move it refused to record (`journal::Defeat::NoRefusedWriteHold`),
    /// so a job whose own exit or stop could not be saved reads `running`.
    NoRefusedWriteHold,
    /// The recheck that records an end gives back what the job held after it lets go of the job's
    /// gate, so a reader of that end can be answered before the charge is back.
    ReleaseOutsideGate,
    /// Mount the pinned image tree as the job's root without verifying it against its manifest
    /// (`ImageAdmission::job_root(.., verify = false)`), so a tree edited after the pin becomes the
    /// root of a job that is then launched. The writer-fence half of the defeat run is
    /// `quota::volume::VolumeDefeat::NoFencing` on the operator's `Volumes`.
    NoMountVerification,
    /// Accept a spec's `env` and `files` whatever the launcher delivers, and launch the job without
    /// them: the accept-and-drop this feature removed (`fastenv-server-delivers-job-env-and-files`).
    AcceptAndDropDelivery,
    /// Drop `replace`'s compare-and-swap (`journal::Defeat::DisableGenerationCompare`): a replace
    /// that names a stale `expected_generation` allocates the next generation anyway, the way a
    /// last-writer-wins update does. A caller that read generation 1 then overwrites the spec a
    /// later replace made.
    NoGenerationCompare,
    /// Keep an ended job's descriptors until `remove` (`fastenv-serve-releases-job-pipes`): the
    /// status pipe, the relay and the relay agent's pidfd of a job that exited, was stopped or failed
    /// at `activate` stay open, the way the daemon held them before this feature. A daemon whose
    /// client never removes then holds one pipe per job it has ever run, until it runs out.
    KeepJobDescriptorsUntilRemove,
    /// Start each job's launcher from the thread serving the connection that sent `prepare`, instead
    /// of from the server's own launch thread (`fastenv-job-outlives-preparing-connection`). fastenv-ns
    /// sets a parent-death signal, and Linux sends it when the thread that forked it ends, so the job
    /// then dies when that one connection closes.
    LaunchOnConnectionThread,
    /// Report a job healthy without probing it (`fastenv-snapshot-reports-health`): `activate` runs
    /// no readiness probe and journals `healthy` for any spec that declares one, the way a provider
    /// that reads "the process started" as "the service is ready" does. A job that never listens
    /// then reads healthy in the snapshot.
    HealthyWithoutProbe,
    /// Report this server's own pid as every running incarnation's root pid
    /// (`fastenv-incarnation-root-pid`), the way a provider that has no job pid would. A job's child
    /// does not descend from the server, so the root-of-the-job-tree check fails.
    RootPidIsServer,
    /// Spend a readiness probe's relay pair even when nothing in the job accepted
    /// (`relay::Defeat::RefusedProbeSpendsPair`). A job that starts listening after more probes than
    /// its health endpoint has pairs then reads unhealthy.
    RelayRefusedProbeSpendsPair,
    /// Write each delivered file's bytes into the journaled spec, the way the daemon did before
    /// `fastenv-journal-keeps-no-secret-file-bytes`. The scan of the specs directory then finds them.
    JournalKeepsFileBytes,
    /// Skip the descriptor headroom check of `prepare` (`fastenv-serve-raises-its-file-limit`): a
    /// job is prepared whatever the server's open count, the way the daemon did before. A server
    /// near its soft limit then fails part way with a bare "Too many open files".
    NoFdHeadroom,
}

/// Image admission as the server needs it: authorize, pin and verify an image for one incarnation.
/// The one implementation, `native_foundation::LiveImageAdmission`, runs the authorized layer cache
/// over the live registry source. A refusal is the reason name and is the whole answer.
pub trait ImageAdmission: Send + Sync {
    /// Authorize `image` for the verified caller, pin it for `holder` and verify its tree.
    fn admit(
        &self,
        who: &AdmittedAuthority,
        image: &crate::backend::ImageRef,
        holder: &str,
        now_secs: u64,
    ) -> Result<(), String>;
    /// Re-check, just before the entrypoint is released, that the pin is held and the tree intact.
    fn recheck(&self, holder: &str) -> Result<(), String>;
    /// Release every pin `holder` holds.
    fn release(&self, holder: &str);
    /// The pinned, immutable tree to make the job's root, verified against its manifest now.
    /// `Ok(None)` is an admission that supplies no tree: the job keeps the launcher's own root and
    /// the server publishes no root mount. `verify == false` exists only for the
    /// `Defeat::NoMountVerification` run and returns the tree unchecked.
    fn job_root(&self, holder: &str, verify: bool) -> Result<Option<PathBuf>, String> {
        let _ = (holder, verify);
        Ok(None)
    }
    /// Enroll `principal` as a host controller that may pull from `repositories`: the operator's
    /// registry enrollment (`wire_serve::ImagesConfig::principals`), made while the server runs, for a
    /// harness that enrolls its principals at the gate after the server opened. It grants no digest: the
    /// digests still come from each verified token. An admission with no registry enrollment refuses.
    fn enroll_controller(&self, principal: &str, repositories: &[&str]) -> Result<(), String> {
        let _ = (principal, repositories);
        Err("registry-enrollment-unsupported".to_owned())
    }
}

/// Builds the sink one incarnation's telemetry is exported through, from the resolved destination.
pub type SinkFactory = Arc<
    dyn Fn(&runtime_telemetry::Destination) -> Result<Box<dyn anomaly::exporter::Sink>, String>
        + Send
        + Sync,
>;

struct BoxedSink(Box<dyn anomaly::exporter::Sink>);

impl anomaly::exporter::Sink for BoxedSink {
    fn write(&self, rows: Vec<anomaly::model::Row>) -> anomaly::exporter::Delivery {
        self.0.write(rows)
    }
}

/// The operator's telemetry configuration. The collector is the operator's: a spec never names a
/// destination, and a job is exported only when its own `network.egress` lists `collector`.
pub struct TelemetryConfig {
    pub policy: CollectorPolicy,
    /// The enrolled collector every granted job exports to.
    pub collector_id: String,
    pub tenant: String,
    pub project: String,
    pub limits: runtime_telemetry::Limits,
    /// `None` is OTLP/HTTP to the destination.
    pub sink: Option<SinkFactory>,
}

/// What a daemon instance is: where its state lives, what it contains work in,
/// and what it is willing to say it proves.
pub struct Config {
    /// Authorized image admission. `None` is a daemon that cannot admit an image: a spec's image is
    /// admitted by form only, and the foundation publishes `authorized-images` as refused.
    pub images: Option<Arc<dyn ImageAdmission>>,
    /// The operator's volumes. A spec's `volumes[].name` names one. `None` serves no volume, and a
    /// spec that names one is refused.
    pub volumes: Option<Arc<Volumes>>,
    /// Runtime telemetry. `None` exports nothing.
    pub telemetry: Option<TelemetryConfig>,
    /// CCSD activation: the enrolled receipt issuer, the declared slots and the registered
    /// resources. With none, `ccsd-proxy` is refused and a daemon needs no CCSD
    /// (`activation.rs`, `fastenv-credential-activation`).
    pub activation: Option<activation::ActivationConfig>,
    /// The daemon's state root. The journal is `<dir>/journal`, the admission
    /// ledger `<dir>/admission`, and the immutable generation specs
    /// `<dir>/specs`.
    pub dir: PathBuf,
    pub boot_id: String,
    /// The cgroup directory the daemon owns and makes `inc-<id>` under.
    pub cgroup_root: PathBuf,
    /// The same root as a member of it reports in `/proc/<pid>/cgroup`. On a
    /// host with cgroup v2 delegation this is `cgroup_root` without the
    /// `/sys/fs/cgroup` prefix.
    pub reported_cgroup_root: String,
    /// The trust domain's capacity and its two reserves.
    pub domain: DomainConfig,
    /// The grant node every reservation is charged to, under the domain.
    pub grant_node: String,
    /// The grant node's own limits. They may not exceed the work budget.
    pub grant_limits: crate::quota::admission::Resources,
    /// How long a deployment controller lease lasts, in milliseconds.
    pub lease_ms: u64,
    /// How old the domain watchdog's heartbeat may be and still count as live.
    /// Past it, timed-job admission closes. The watchdog reads the same bound.
    pub watchdog_stale_after_ms: u64,
    /// How long `prepare` waits for the watchdog to acknowledge a deadline
    /// before it abandons the held job. A job is never activated on a deadline
    /// nobody has acknowledged.
    pub deadline_ack_wait_ms: u64,
    /// How long the watchdog gives a timed job between `SIGTERM` and `SIGKILL`
    /// when its deadline passes.
    pub deadline_grace_ms: u64,
    /// The operator's replica ceiling per worker type (`scope.service_id`). A
    /// worker type absent from this map has no reservation authority and is
    /// refused by name: a ceiling is never inferred from a request.
    pub worker_max: BTreeMap<String, u64>,
    /// How many events the journal keeps. Retention is a count budget, and a
    /// cursor older than it is an explicit gap, never silently resumed
    /// elsewhere.
    pub max_events: usize,
    /// What this daemon bounds its streams by: how many one principal may hold
    /// open, how much it buffers for a reader that is not draining, and how
    /// often an open stream's authority is checked again.
    pub streams: wire_streams::Bounds,
    /// The log capture this daemon runs, if any. With none configured nothing
    /// is captured and `logs` is reported as `false`: a capability is never
    /// advertised for a source that does not exist.
    pub capture: Option<LogCapture>,
    /// The profiles this daemon has passed. An empty list is a valid report.
    pub profiles: Vec<String>,
    /// The egress endpoint names an operator declared on a daemon with no
    /// relay table. Empty by default: the collector is never added for a
    /// caller. A name here is admitted by `Capabilities` and carries nothing,
    /// which is what this daemon did before the relay existed; with a relay
    /// table configured below, that table replaces this list, so a name the
    /// daemon cannot carry is not advertised.
    pub egress_endpoints: Vec<String>,
    /// The operator's bounded TCP relay table: every endpoint a spec may name
    /// in `network.egress` or `network.ingress`, and every readiness endpoint
    /// with its scoped paths. `None` is a daemon whose jobs have loopback and
    /// nothing else, which advertises no ingress and no readiness.
    pub relay: Option<Arc<relay::Declarations>>,
    /// How long one window of an incarnation's relay grant lasts, in milliseconds. Past it
    /// no pair opens: a relay is not an open-ended capability. The daemon moves a running
    /// service's window only while the authority it was prepared under still stands.
    pub relay_ttl_ms: u64,
    /// How a relay resolves a DNS destination. `None` is the host's resolver.
    pub relay_resolver: Option<Arc<dyn relay::Resolve>>,
    /// How long `activate` waits for a declared readiness path to answer.
    pub readiness_wait_ms: u64,
    /// How the storage bound of this host was proven. `Observed` never claims
    /// a hard bound, and refuses a hostile-writer profile.
    pub storage: StorageCapability,
    /// The project ids behind a `Hard` storage bound (`quota::projects`). With it, a job that could write a place
    /// without a proven limit is refused, whatever else it asks. `None` everywhere else.
    pub project_pool: Option<Arc<crate::quota::projects::ProjectPool>>,
    /// The nesting frames (`nest_wire`). `None` serves none of them and lists none of them in its
    /// capabilities: a client sees nesting as unsupported by name.
    pub nest: Option<Arc<crate::nest_wire::NestService>>,
    /// The native agent host frames (`agent_wire`): the vendor endpoint declaration, a job's output and its
    /// descendant inventory. `false` serves none of them and lists none of them in its capabilities: a client
    /// sees the native agent host as unsupported by name.
    pub agent: bool,
    /// The native agent volume frames (`agent_volume_wire`): create, fill, remove and list the volumes of a
    /// native agent turn, under `<dir>/agent-volumes`. `false` serves none of them and lists none of them in its
    /// capabilities: a client sees the volumes as unsupported by name.
    pub agent_volumes: bool,
    /// A test hook. `None` in every served configuration.
    pub crash_at: Option<CrashPoint>,
    /// Which operation `crash_at` fires for. `None` is every operation.
    pub crash_op: Option<String>,
    /// A test hook: the journal's fault hook (`journal::FaultHook`), a crash or torn write at one
    /// record kind and point. `None` in every served configuration.
    pub journal_fault: Option<crate::journal::FaultHook>,
    #[cfg(debug_assertions)]
    pub defeat: Defeat,
    /// A test hook: each `stop` writes `<dir>/paused` before it records `Stopping`, then waits
    /// for `<dir>/resume`, at most 30 seconds. `None` in every served configuration.
    #[cfg(debug_assertions)]
    pub stop_pause: Option<PathBuf>,
    /// A test hook: a recheck that has recorded an end writes `<dir>/paused` before it gives back
    /// what the job held, then waits for `<dir>/resume`, at most 30 seconds. `None` in every served
    /// configuration.
    #[cfg(debug_assertions)]
    pub release_pause: Option<PathBuf>,
    /// A test hook: how often the recheck timer runs. `None`, in every served configuration, is
    /// [`RECHECK_INTERVAL`].
    #[cfg(debug_assertions)]
    pub recheck_interval: Option<Duration>,
}

/// The log capture one daemon runs: the bounded spool its jobs' output is
/// written to, and the redactor the public stream is produced with. The raw
/// spool it creates is reachable only through `Pipeline::enroll_monitor`, which
/// is CCSD's (`ccsd-container-log-adapter`); no wire operation here reads it.
pub struct LogCapture {
    pub settings: log_pipeline::Settings,
    /// What the capture may do with output it cannot scan. With no monitor
    /// enrolled, a profile that declares the unmonitored-output gap is the
    /// only honest setting: it publishes to the capture frontier and never
    /// reports complete coverage.
    pub monitoring: Monitoring,
    pub redactor: log_pipeline::detect::Redactor,
    /// Where the spool lives. `None`: `<state>/logs`.
    pub spool_dir: Option<PathBuf>,
}

impl Config {
    /// A configuration with the contract's defaults: one grant node, the
    /// `native-worker` profile, no egress, and an observed disk bound.
    pub fn new(dir: PathBuf, boot_id: &str, cgroup_root: PathBuf, reported: &str) -> Config {
        use crate::quota::admission::Resources;
        let capacity = Resources {
            memory_bytes: 64 << 30,
            cpu_millis: 64_000,
            pids: 65_536,
            containers: 256,
            pulls: 16,
            expanded_bytes: 1 << 40,
            writable_bytes: 1 << 40,
            log_bytes: 1 << 30,
            records: 1 << 20,
            streams: 256,
            connections: 1024,
            network_buffer_bytes: 1 << 30,
        };
        let reserve = Resources {
            memory_bytes: 1 << 30,
            cpu_millis: 1_000,
            pids: 1_024,
            containers: 1,
            pulls: 1,
            expanded_bytes: 1 << 30,
            writable_bytes: 1 << 30,
            log_bytes: 1 << 20,
            records: 4_096,
            streams: 4,
            connections: 16,
            network_buffer_bytes: 1 << 20,
        };
        let domain = DomainConfig {
            capacity,
            control_plane: reserve,
            headroom: reserve,
        };
        let grant_limits = domain.work_budget().unwrap_or_default();
        Config {
            images: None,
            volumes: None,
            telemetry: None,
            activation: None,
            dir,
            boot_id: boot_id.to_owned(),
            cgroup_root,
            reported_cgroup_root: reported.trim_end_matches('/').to_owned(),
            domain,
            grant_node: "grant-root".to_owned(),
            grant_limits,
            lease_ms: crate::reservations::DEFAULT_LEASE_MS,
            watchdog_stale_after_ms: 5_000,
            deadline_ack_wait_ms: 5_000,
            deadline_grace_ms: 2_000,
            worker_max: BTreeMap::new(),
            max_events: crate::journal::DEFAULT_MAX_EVENTS,
            streams: wire_streams::Bounds::default(),
            capture: None,
            profiles: vec!["native-worker".to_owned()],
            egress_endpoints: vec![],
            relay: None,
            relay_ttl_ms: 24 * 60 * 60 * 1_000,
            relay_resolver: None,
            readiness_wait_ms: 10_000,
            storage: StorageCapability::PROVEN_TODAY,
            project_pool: None,
            nest: None,
            agent: false,
            agent_volumes: false,
            crash_at: None,
            crash_op: None,
            journal_fault: None,
            #[cfg(debug_assertions)]
            defeat: Defeat::None,
            #[cfg(debug_assertions)]
            stop_pause: None,
            #[cfg(debug_assertions)]
            release_pause: None,
            #[cfg(debug_assertions)]
            recheck_interval: None,
        }
    }
}

// ---- the server -------------------------------------------------------------

fn jobs_at_restart(launcher: &dyn HoldLauncher) -> recovery::JobsAtRestart {
    if launcher.jobs_end_with_server() {
        recovery::JobsAtRestart::EndWithTheirServer
    } else {
        recovery::JobsAtRestart::MayRunOn
    }
}

/// How often the daemon decides again about the incarnations a restart left live. An implementer
/// default, not an owner decision.
const RECHECK_INTERVAL: Duration = Duration::from_secs(1);

/// How long an exit waits for the job's capture to take the rest of its output.
const CAPTURE_FINISH_WAIT: Duration = Duration::from_secs(10);

/// The lock one incarnation is ended under: by a `stop`, by the record of a job's own exit, or by
/// a recheck after a restart. It holds the number of requests of this daemon that are ending the
/// incarnation: while there is one, that request records the end. A `stop` holds the lock itself
/// from before its intent is journaled until `Stopping` is recorded.
type Gate = Mutex<u32>;

/// A request's hold on a [`Gate`], from before its intent is journaled until its result is.
struct Claim(Arc<Gate>);

impl Drop for Claim {
    fn drop(&mut self) {
        *lock_gate(&self.0) -= 1;
    }
}

fn lock_gate(gate: &Gate) -> MutexGuard<'_, u32> {
    gate.lock().unwrap_or_else(|p| p.into_inner())
}

/// Which of the incarnations a restart left live one pass decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settle {
    /// Before a request is answered: every one that does not read `Uncertain`, and whose adopted
    /// process has exited. The check is one poll of its pidfd.
    Exited,
    /// On the timer: those, and every `Uncertain` one, whose cleanup may wait out its grace.
    All,
}

/// One prepared or running incarnation, as this daemon instance holds it. None
/// of it survives a restart: `recovery::reconcile` decides from the journal and
/// the host, never from memory.
/// One volume attachment the fence granted to an incarnation.
struct VolumeGrant {
    volume: String,
    access: Access,
    token: crate::quota::volume::WriteToken,
}

/// The writable volumes one incarnation was granted and its declared `limits.disk_bytes`, for the
/// observed disk use the snapshot reports (feature `fastenv-observed-disk-in-snapshot`). Once the
/// incarnation's volumes detach the last observation is frozen in `last`, so a later writer of the
/// same volume never moves it.
struct DiskWatch {
    volumes: Vec<String>,
    limit_bytes: Option<u64>,
    last: Option<DiskUsage>,
}

struct Job {
    /// The only write end of the job's barrier pipe. Dropping it closes the
    /// barrier, and the held job exits without running any image code.
    barrier: Option<Barrier>,
    /// The rest of the launcher's status stream, kept so the descriptor the
    /// job writes to stays open.
    _status: std::fs::File,
    reap: Option<Box<dyn FnOnce() -> i32 + Send>>,
    /// The daemon's half of this job's bounded TCP relay. Dropping it closes
    /// every pair, so a daemon that dies takes the job's network with it.
    relay: Option<relay::Relay>,
    /// A pidfd for the relay agent, when the launcher started one outside the
    /// job's own PID namespace. `None` on the fastenv-ns path, where the kernel
    /// reaps it with the job's PID namespace.
    relay_agent: Option<OwnedFd>,
    /// What the relay's window is renewed on. `None` keeps one window: a job with no relay, or one
    /// prepared with no verified token (an in-process caller).
    lease: Option<RelayLease>,
}

/// The authority one incarnation's relay was prepared under, kept so the daemon can ask again
/// before it renews the window (`Server::renew_relays`). In memory, as the relay is.
struct RelayLease {
    /// The principal that owns the incarnation.
    principal: String,
    /// The token that authorized the `prepare`. Its id, never the token.
    token_id: String,
    /// The spec names a wall clock.
    timed: bool,
    /// Every reason a renewal was already refused for, so each is logged once.
    logged: BTreeSet<&'static str>,
}

/// Why a relay due for renewal is not renewed, as the daemon logs it.
const NOT_RENEWED_AUTHORITY: &str = "authority-unavailable";
const NOT_RENEWED_OWNER: &str = "owner-not-enrolled";
const NOT_RENEWED_TOKEN: &str = "token-revoked";
const NOT_RENEWED_FENCED: &str = "policy-fenced";

/// One incarnation as the operator lists it (`fastenv list-incarnations`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorIncarnation {
    pub id: String,
    pub principal: String,
    pub deployment: String,
    pub service: String,
    pub generation: u64,
    /// `repository@digest`, or `None` when the stored spec cannot be read.
    pub image: Option<String>,
    pub state: Lifecycle,
    /// The journalled process id, shown only while the incarnation may still own a process.
    pub pid: Option<u32>,
}

pub struct Server {
    journal: Arc<Journal>,
    auth: Arc<Authority>,
    ledger: Arc<Ledger>,
    /// The capacity authority: the controller lease, its fenced epochs and the
    /// replica reservations.
    reservations: Arc<Reservations>,
    /// This daemon's handle on the domain watchdog. It enrolls and reads; it
    /// never enforces, because the enforcer must not be the process that dies.
    deadlines: Arc<watchdog::Enroller>,
    launcher: Arc<dyn HoldLauncher>,
    probe: Box<dyn ProcessProbe + Send + Sync>,
    /// The bounded capture spool and redacted public stream every job's output
    /// goes to, when one is configured. `None` is a daemon that captures
    /// nothing and advertises `logs: false`.
    logs: Option<Arc<Pipeline>>,
    /// The authorized redacted-log seam the `logs` stream reads through.
    log_source: Option<Arc<LogSource>>,
    /// Every stream this daemon holds open, and the capacity each is charged.
    streams: Arc<Streams>,
    /// The resolver every relay of this daemon validates a DNS destination
    /// with, on connect.
    resolver: Arc<dyn relay::Resolve>,
    caps: Capabilities,
    cfg: Config,
    /// Slots, prepared records and durable receipt consumption. `None` serves no `ccsd-proxy` job.
    activation: Option<Arc<Activation>>,
    jobs: Mutex<BTreeMap<String, Job>>,
    /// This server, for the thread that records a job's own exit. Weak: a job never keeps a dropped server alive.
    me: std::sync::Weak<Server>,
    /// One exporter per incarnation whose spec granted `collector`.
    telemetry: Mutex<BTreeMap<String, Arc<RuntimeTelemetry>>>,
    /// The volume grants each live incarnation holds, as the fence returned them at `prepare`.
    /// `activate` proves each is still current before the entrypoint is released. In memory: an
    /// incarnation prepared by an earlier daemon has no barrier here either.
    volume_grants: Mutex<BTreeMap<String, Vec<VolumeGrant>>>,
    /// The writable volumes each incarnation holds or held, until it is removed. In memory: an
    /// incarnation prepared by an earlier daemon reports no disk use, which is "not observed".
    disk_watch: Mutex<BTreeMap<String, DiskWatch>>,
    /// What `recovery::reconcile` decided when this daemon opened.
    recovery: RecoveryView,
    /// The pidfd of every incarnation this daemon adopted at restart. Holding
    /// them open means a PID the journal names cannot be reused under the
    /// daemon's feet, so nothing it later signals is another process.
    adopted: Mutex<Vec<Adopted>>,
    /// Every incarnation the restart left live, which no thread of this daemon watches: it launched
    /// none of them. Each is decided again until it ends ([`Server::settle_recovered`]).
    recovered: Mutex<BTreeSet<String>>,
    /// Whether the recheck timer thread is running.
    rechecking: std::sync::atomic::AtomicBool,
    /// The [`Gate`] of each incarnation something is ending or has ended.
    gates: Mutex<BTreeMap<String, Arc<Gate>>>,
    /// The one thread every job's launcher process is started from. It lives exactly as long as this
    /// server, so a job's parent-death signal is tied to the server and never to the connection that
    /// prepared it (`fastenv-job-outlives-preparing-connection`).
    launch: LaunchThread,
}

/// A launch order: one call into the launcher, run on the launch thread.
type LaunchOrder = Box<dyn FnOnce() + Send>;

/// The thread a server starts every job's launcher from.
///
/// fastenv-ns sets `PR_SET_PDEATHSIG`, and Linux sends that signal when the *thread* that forked the
/// process ends, not when the process does. A launcher started from the thread serving one connection
/// therefore dies when that connection closes, and a client that reconnects kills its own jobs. Every
/// launch runs here instead. The thread ends only when the server is dropped, which is what a daemon
/// death is in this process: each job then dies with its server, as before, and the next server's
/// recovery reports it (`recovery::reconcile`). A server process that dies takes this thread with it.
struct LaunchThread {
    orders: Mutex<Option<std::sync::mpsc::Sender<LaunchOrder>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl LaunchThread {
    fn start() -> io::Result<LaunchThread> {
        let (tx, rx) = std::sync::mpsc::channel::<LaunchOrder>();
        let thread = std::thread::Builder::new()
            .name("fastenv-launch".to_owned())
            .spawn(move || {
                // A panicking launch must not end this thread: every job it started would die.
                while let Ok(order) = rx.recv() {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(order));
                }
            })?;
        Ok(LaunchThread {
            orders: Mutex::new(Some(tx)),
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Run `f` on the launch thread and return what it returned.
    fn run<T: Send + 'static>(&self, f: impl FnOnce() -> T + Send + 'static) -> io::Result<T> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let order: LaunchOrder = Box::new(move || {
            let _ = tx.send(f());
        });
        self.orders
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .ok_or_else(|| io::Error::other("the launch thread has stopped"))?
            .send(order)
            .map_err(|_| io::Error::other("the launch thread has stopped"))?;
        rx.recv()
            .map_err(|_| io::Error::other("the launch ended without an answer"))
    }
}

impl Drop for LaunchThread {
    fn drop(&mut self) {
        self.orders.lock().unwrap_or_else(|p| p.into_inner()).take();
        let thread = self.thread.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(t) = thread {
            // Never join from the launch thread itself.
            if t.thread().id() != std::thread::current().id() {
                let _ = t.join();
            }
        }
    }
}

/// What a restart decided, by incarnation. The pidfds themselves stay inside
/// the server; this is the part a caller or a test can read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryView {
    /// Requests whose intent was durable and whose result was not when this daemon opened. Each
    /// now reads `unknown`, and none is run again.
    pub interrupted: Vec<crate::backend::RequestId>,
    pub adopted: Vec<IncarnationId>,
    pub killed_unactivated: Vec<IncarnationId>,
    pub exited_unobserved: Vec<IncarnationId>,
    pub failed: Vec<IncarnationId>,
    pub uncertain: Vec<(IncarnationId, String)>,
    /// A PID that exists and is not the recorded process. Never signalled.
    pub foreign_pids_untouched: Vec<(IncarnationId, u32)>,
    pub killed_cgroups: Vec<String>,
    /// Names under the reserved root that are not `inc-<uuid>`. Left alone.
    pub unrecognized: Vec<String>,
    /// Admission reservations freed because their holder is no longer live.
    pub released_reservations: Vec<String>,
    /// `(deployment, epoch)` of every controller lease this restart expired.
    /// None of those epochs can act again.
    pub expired_controllers: Vec<(String, u64)>,
    /// Replica reservations the restart preserved. A new controller accounts
    /// for each of them before it allocates another.
    pub preserved_replicas: Vec<String>,
    /// Replica reservations released because the journal reports their bound
    /// incarnation gone.
    pub released_replicas: Vec<String>,
    /// Timed jobs whose enrolled deadline the live domain watchdog acknowledged
    /// again at this restart. Enforcement was never interrupted.
    pub deadlines_supervised: Vec<IncarnationId>,
    /// Timed jobs terminated because no live watchdog would acknowledge their
    /// deadline. A job is never left running past a deadline nobody holds.
    pub deadlines_terminated_unsupervised: Vec<IncarnationId>,
    /// Deadlines released because the journal no longer holds their incarnation
    /// live. Nothing is supervised for a job that is already over.
    pub deadlines_released: Vec<IncarnationId>,
    /// Enrollment records this restart could not read, with the reason. Each is
    /// an unknown deadline, never a met one.
    pub deadlines_unknown: Vec<String>,
    /// Incarnations held `Uncertain` because their cgroup is not proven empty.
    /// Each keeps its charge until a later sweep reads the cgroup empty.
    pub cleanup_pending: Vec<(IncarnationId, String)>,
    /// `inc-<uuid>` cgroups that could not be proven empty and removed. The
    /// ledger inventory counts each as a holder, so none is free capacity.
    pub unresolved_cgroups: Vec<String>,
}

impl RecoveryView {
    fn of(r: &Report) -> RecoveryView {
        RecoveryView {
            adopted: r.adopted.iter().map(|a| a.incarnation.clone()).collect(),
            killed_unactivated: r.killed_unactivated.clone(),
            exited_unobserved: r.exited_unobserved.clone(),
            failed: r.failed.clone(),
            uncertain: r.uncertain.clone(),
            foreign_pids_untouched: r.foreign_pids_untouched.clone(),
            killed_cgroups: r.killed_cgroups.clone(),
            unrecognized: r.unrecognized.clone(),
            cleanup_pending: r.cleanup_pending.clone(),
            unresolved_cgroups: r.unresolved_cgroups.clone(),
            ..RecoveryView::default()
        }
    }

    fn note_restart(&mut self, r: &Restart) {
        self.expired_controllers = r.expired_controllers.clone();
        self.preserved_replicas = r.preserved_replicas.clone();
    }
}

/// An error that stops a daemon from opening at all.
#[derive(Debug)]
pub enum OpenError {
    Journal(JournalError),
    Pipeline(PipelineError),
    Recovery(recovery::RecoveryError),
    Admission(crate::quota::admission::AdmissionError),
    Reservations(ReservationError),
    Watchdog(WatchdogError),
    Io(io::Error),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::Journal(e) => write!(f, "journal: {e}"),
            OpenError::Pipeline(e) => write!(f, "log capture: {e:?}"),
            OpenError::Recovery(e) => write!(f, "recovery: {e}"),
            OpenError::Admission(e) => write!(f, "admission: {e}"),
            OpenError::Reservations(e) => write!(f, "reservations: {e}"),
            OpenError::Watchdog(e) => write!(f, "watchdog: {e}"),
            OpenError::Io(e) => write!(f, "io: {e}"),
        }
    }
}

impl std::error::Error for OpenError {}

impl From<JournalError> for OpenError {
    fn from(e: JournalError) -> OpenError {
        OpenError::Journal(e)
    }
}
impl From<recovery::RecoveryError> for OpenError {
    fn from(e: recovery::RecoveryError) -> OpenError {
        OpenError::Recovery(e)
    }
}
impl From<crate::quota::admission::AdmissionError> for OpenError {
    fn from(e: crate::quota::admission::AdmissionError) -> OpenError {
        OpenError::Admission(e)
    }
}
impl From<ReservationError> for OpenError {
    fn from(e: ReservationError) -> OpenError {
        OpenError::Reservations(e)
    }
}
impl From<WatchdogError> for OpenError {
    fn from(e: WatchdogError) -> OpenError {
        OpenError::Watchdog(e)
    }
}
impl From<io::Error> for OpenError {
    fn from(e: io::Error) -> OpenError {
        OpenError::Io(e)
    }
}

impl Server {
    /// Open the daemon: replay the journal, reconcile the host, free the
    /// reservations of holders that are gone, then mark the token authority
    /// recovered. Every request before this returns is refused as
    /// `recovery-incomplete`, because the authority is not ready yet.
    pub fn open(
        cfg: Config,
        launcher: Arc<dyn HoldLauncher>,
        probe: Box<dyn ProcessProbe + Send + Sync>,
    ) -> Result<Arc<Server>, OpenError> {
        let mut opts = Options::new(&cfg.boot_id, &cfg.reported_cgroup_root);
        opts.max_events = cfg.max_events;
        opts.fault = cfg.journal_fault.clone();
        #[cfg(debug_assertions)]
        {
            opts.defeat = match cfg.defeat {
                Defeat::NoDurableRequest => crate::journal::Defeat::DisableDedup,
                Defeat::NoIncarnationVerification => {
                    crate::journal::Defeat::DisableIncarnationChecks
                }
                Defeat::NoGenerationCompare => crate::journal::Defeat::DisableGenerationCompare,
                // The recovery hold is the journal's now: the older defeat turns it off too.
                Defeat::NoRefusedWriteHold | Defeat::NoUnrecordedHold => {
                    crate::journal::Defeat::NoRefusedWriteHold
                }
                Defeat::None
                | Defeat::CountRunningReplicasOnly
                | Defeat::NoEpochFence
                | Defeat::NoIndependentDeadline
                | Defeat::NoStreamRecheck
                | Defeat::NoStreamScope
                | Defeat::ReleaseBeforeReceipt
                | Defeat::RelayCallerDestination
                | Defeat::RelayLeakControlDescriptor
                | Defeat::RelayNoEndpointBinding
                | Defeat::RelayNoExpiryCheck
                | Defeat::NoMountVerification
                | Defeat::AcceptAndDropDelivery
                | Defeat::NoNaturalExit
                | Defeat::LaunchOnConnectionThread
                | Defeat::HealthyWithoutProbe
                | Defeat::RootPidIsServer
                | Defeat::RelayRefusedProbeSpendsPair
                | Defeat::JournalKeepsFileBytes
                | Defeat::SharedLogOffsets
                | Defeat::NoRecheckAfterRestart
                | Defeat::NoStopHold
                | Defeat::NoStreamOpenCheck
                | Defeat::ReleaseOutsideGate
                | Defeat::RelayNoRenewal
                | Defeat::RelayRenewNotRunning
                | Defeat::RelayRenewDegraded
                | Defeat::RelayRenewTimedJob
                | Defeat::RelayRenewUnenrolled
                | Defeat::RelayRenewRevoked
                | Defeat::RelayRenewFencedJob
                | Defeat::KeepJobDescriptorsUntilRemove
                | Defeat::NoFdHeadroom => crate::journal::Defeat::None,
            };
        }
        let (journal, replay) = Journal::open(&cfg.dir.join("journal"), opts)?;
        let journal = Arc::new(journal);

        // Reconcile the host before anything is served. A restart turns every
        // operation with intent and no result into `unknown`; this decides what
        // each process the journal names is now.
        let jobs = jobs_at_restart(launcher.as_ref());
        let report = recovery::reconcile_as(&journal, probe.as_ref(), jobs)?;
        let mut view = RecoveryView::of(&report);
        view.interrupted = replay.interrupted;

        let ledger = Arc::new(Ledger::open(&cfg.dir.join("admission"), cfg.domain)?);
        if ledger.usage(&cfg.grant_node).is_none() {
            ledger.add_grant(
                crate::quota::admission::DOMAIN,
                &cfg.grant_node,
                cfg.grant_limits,
            )?;
        }
        // The capture spool is opened before anything reconciles the ledger:
        // every segment file is reconciled against its durable length, a
        // capture that did not survive is marked as monitoring loss with its
        // own gap record, and the spools it still holds are charged, so the
        // ledger reconcile below cannot free a reservation this daemon holds.
        let logs = match &cfg.capture {
            None => None,
            Some(c) => {
                let (p, restored) = Pipeline::open(
                    &c.spool_dir.clone().unwrap_or_else(|| cfg.dir.join("logs")),
                    Arc::clone(&ledger),
                    Arc::new(crate::journal::SystemClock),
                    c.redactor.clone(),
                    c.settings.clone(),
                )
                .map_err(OpenError::Pipeline)?;
                tracing::info!(
                    generation = restored.capture_generation,
                    lost = restored.lost_capture.len(),
                    "the log capture spool is open"
                );
                #[cfg(debug_assertions)]
                if cfg.defeat == Defeat::SharedLogOffsets {
                    p.set_defeat(crate::log_pipeline::Defeat::SharedOffsetSpace);
                }
                Some(Arc::new(p))
            }
        };

        // Every incarnation the journal still holds in a charged phase, after
        // reconcile moved the rest.
        let mut live: std::collections::BTreeSet<String> = journal
            .live_incarnations()
            .iter()
            .map(|i| i.id.to_string())
            .collect();

        // A reserved cgroup of an incarnation that is no longer live has had
        // its members killed by reconcile. Remove the empty directory. One
        // that cannot be proven empty and removed is unresolved: it counts as
        // a holder below, so its charge is never freed on a guess.
        for name in probe.list_reserved()? {
            let Some(uuid) = name.strip_prefix("inc-") else {
                continue;
            };
            let Ok(id) = IncarnationId::parse(uuid) else {
                continue;
            };
            if !live.contains(id.as_str()) && !recovery::remove_if_empty(probe.as_ref(), &name) {
                view.unresolved_cgroups.push(name);
            }
        }
        for name in &view.unresolved_cgroups {
            if let Some(uuid) = name.strip_prefix("inc-") {
                live.insert(uuid.to_owned());
            }
        }

        // The capacity authority. Opening it expires every controller lease
        // the previous daemon handed out and preserves every replica
        // reservation, so a resumed controller is fenced and a successor
        // inherits the capacity it must account for.
        let mut settings = crate::reservations::Settings::new(&cfg.grant_node, cfg.grant_limits);
        settings.lease_ms = cfg.lease_ms;
        settings.worker_max = cfg.worker_max.clone();
        let (reservations, restart) = Reservations::open(
            &cfg.dir.join("controllers"),
            Arc::clone(&ledger),
            Arc::new(JournalRecord(Arc::clone(&journal))),
            Arc::new(crate::journal::SystemClock),
            settings,
        )?;
        #[cfg(debug_assertions)]
        reservations.set_defeat(match cfg.defeat {
            Defeat::CountRunningReplicasOnly => crate::reservations::Defeat::CountRunningOnly,
            Defeat::NoEpochFence => crate::reservations::Defeat::NoEpochFence,
            _ => crate::reservations::Defeat::None,
        });
        view.note_restart(&restart);
        // A replica whose bound incarnation the journal reports gone is
        // cleaned up; one it cannot speak for keeps its capacity.
        view.released_replicas = reservations.reconcile(&live, true)?;

        // The ledger's live inventory is only complete once the replica
        // reservations are in it: each one is a holder of its own charge, and
        // a replica the restart preserved must keep it. Reconciling against
        // the incarnations alone would free every replica's capacity at every
        // restart, which is exactly the over-capacity this feature prevents.
        let mut inventory = live.clone();
        inventory.extend(reservations.holders());
        if let Some(p) = &logs {
            inventory.extend(p.holders());
        }
        view.released_reservations = ledger.reconcile(&inventory, true)?;
        let reservations = Arc::new(reservations);

        // Every deadline this domain previously admitted is re-checked before
        // the first reply. One the live watchdog acknowledges again was never
        // unenforced; one nobody will acknowledge is terminated, because a timed
        // job must not keep running on a deadline no process holds.
        let deadlines = Arc::new(watchdog::Enroller::open(
            &cfg.dir.join(watchdog::DIR),
            &cfg.boot_id,
            Arc::new(crate::journal::SystemClock),
            Duration::from_millis(cfg.watchdog_stale_after_ms),
        )?);
        let enrolled = deadlines.enrolled();
        // An enrollment record that cannot be read is an unknown deadline,
        // never a met one, and it never hides the records beside it.
        for (record, why) in enrolled.unreadable {
            view.deadlines_unknown.push(format!("{record}: {why}"));
        }
        for e in &enrolled.deadlines {
            reconcile_deadline(
                &journal,
                probe.as_ref(),
                &ledger,
                &deadlines,
                &cfg,
                &live,
                e,
                &mut view,
            );
        }

        std::fs::create_dir_all(cfg.dir.join("specs"))?;
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        let auth = Authority::new(
            Arc::clone(&journal),
            Arc::new(crate::journal::SystemClock),
            uid,
        )?;
        auth.mark_recovered();

        let caps = Capabilities {
            provider: "fastenv-native".to_owned(),
            backend_version: 1,
            protocol_versions: vec![PROTOCOL_VERSION],
            tiers: vec![TIER.to_owned()],
            profiles: cfg.profiles.clone(),
            credential_modes: SERVED_CREDENTIAL_MODES
                .iter()
                .chain(
                    cfg.activation
                        .is_some()
                        .then_some(ACTIVATION_CREDENTIAL_MODES.iter())
                        .into_iter()
                        .flatten(),
                )
                .map(|m| m.to_string())
                .collect(),
            operations: SERVED_MUTATIONS
                .map(String::from)
                .into_iter()
                .chain(cfg.nest.iter().flat_map(|n| n.operations()))
                .chain(
                    cfg.agent
                        .then_some(crate::agent_wire::AGENT_QUERIES)
                        .into_iter()
                        .flatten()
                        .map(String::from),
                )
                .chain(
                    cfg.agent_volumes
                        .then_some(crate::agent_volume_wire::AGENT_VOLUME_QUERIES)
                        .into_iter()
                        .flatten()
                        .map(String::from),
                )
                .chain(
                    cfg.activation
                        .is_some()
                        .then_some(crate::attest_wire::ATTEST_QUERIES)
                        .into_iter()
                        .flatten()
                        .map(String::from),
                )
                .collect(),
            // Only what something can carry is advertised. With no relay
            // table configured the ingress and readiness lists are empty, and
            // a spec that names one is refused by field.
            // A relay table is the authority on what can be carried, so it
            // replaces the bare name list rather than adding to it: a name
            // this daemon could not carry is not advertised.
            egress_endpoints: match &cfg.relay {
                Some(t) => t.egress_names(),
                None => cfg.egress_endpoints.clone(),
            },
            // The relay is the only thing this daemon can expose a job
            // through, so it is the only vocabulary admitted. With no table
            // configured both lists are empty and every ingress entry and
            // every readiness probe is refused by name.
            network_admission: NetworkAdmission::Relay,
            ingress_endpoints: cfg
                .relay
                .as_ref()
                .map(|t| {
                    let mut names = t.ingress_names();
                    names.retain(|n| admit_ingress_class(Some(t), n, launcher.as_ref()).is_ok());
                    names
                })
                .unwrap_or_default(),
            health_endpoints: cfg.relay.as_ref().map(|t| t.health()).unwrap_or_default(),
            job_endpoints: cfg
                .relay
                .as_ref()
                .map(|t| t.job_endpoints())
                .unwrap_or_default(),
            disk: Some(match cfg.storage {
                StorageCapability::Hard => DiskBound::Hard,
                _ => DiskBound::Observed,
            }),
            durable_operations: true,
            generations: true,
            // Both streams are served on a connection of their own
            // (`wire_streams`). The event stream is the durable journal, which
            // every daemon has; the log stream exists only where a capture
            // spool is configured, and a capability is never advertised for a
            // source that does not exist.
            events: true,
            logs: logs.is_some(),
            bounds: Bounds::default(),
            // The incarnation is one more variable of the job's environment, so it is declared exactly
            // where the launcher delivers that environment, and never otherwise
            // (`fastenv-server-delivers-job-env-and-files`).
            incarnation_env: launcher.delivers_env(),
            // The journalled identity of every incarnation carries its root pid
            // (`fastenv-incarnation-root-pid`).
            incarnation_root_pid: true,
            // The launch environment is delivered exactly where the job environment is
            // (`melt-initial-task-payload-at-launch`).
            launch_env: launcher.delivers_env(),
            // An image identity is mapped exactly where the launcher says it maps one.
            map_user: launcher.maps_user(),
            makes_mount_points: launcher.makes_mount_points(),
        };

        let activation = match &cfg.activation {
            None => None,
            Some(a) => Some(Arc::new(
                Activation::open(&cfg.dir.join("activation"), a.clone())
                    .map_err(|e| OpenError::Io(io::Error::other(e.to_string())))?,
            )),
        };
        let streams = Streams::new(Arc::clone(&ledger), &cfg.grant_node, cfg.streams);
        let resolver = cfg.relay_resolver.clone();
        let log_source = logs
            .as_ref()
            .map(|p| Arc::new(LogSource::new(Arc::clone(&journal), Arc::clone(p))));
        let launch = LaunchThread::start().map_err(OpenError::Io)?;
        let recovered: BTreeSet<String> = journal
            .live_incarnations()
            .iter()
            .map(|i| i.id.to_string())
            .collect();
        let server = Arc::new_cyclic(|me| Server {
            me: me.clone(),
            journal,
            auth,
            ledger,
            reservations,
            deadlines,
            launcher,
            probe,
            logs,
            log_source,
            streams,
            resolver: resolver.unwrap_or_else(|| Arc::new(relay::SystemResolver)),
            caps,
            cfg,
            activation,
            jobs: Mutex::new(BTreeMap::new()),
            telemetry: Mutex::new(BTreeMap::new()),
            volume_grants: Mutex::new(BTreeMap::new()),
            disk_watch: Mutex::new(BTreeMap::new()),
            recovery: view,
            adopted: Mutex::new(report.adopted),
            recovered: Mutex::new(recovered),
            rechecking: std::sync::atomic::AtomicBool::new(false),
            gates: Mutex::new(BTreeMap::new()),
            launch,
        });
        server.start_recheck().map_err(OpenError::Io)?;
        server.start_relay_renewal().map_err(OpenError::Io)?;
        Ok(server)
    }

    // ---- the relay window ----------------------------------------------------

    /// Start the timer that renews relay windows, on a daemon with a relay table. It holds the
    /// server weakly between passes.
    fn start_relay_renewal(self: &Arc<Self>) -> io::Result<()> {
        if self.cfg.relay.is_none() {
            return Ok(());
        }
        let me = self.me.clone();
        // Several passes fall in the second half of any window, and none is longer than a second.
        let every =
            RECHECK_INTERVAL.min(Duration::from_millis((self.cfg.relay_ttl_ms / 8).max(10)));
        std::thread::Builder::new()
            .name("fastenv-relay-renew".to_owned())
            .spawn(move || loop {
                std::thread::sleep(every);
                let Some(server) = me.upgrade() else {
                    return;
                };
                server.renew_relays();
            })?;
        Ok(())
    }

    /// Decide about every relay that has less than half of a window left. One whose authority still
    /// stands now gets a new window from now. Any other is left to end at the expiry it has: nothing
    /// is cut early here, and nothing expired is revived (`Relay::renew`).
    fn renew_relays(&self) {
        #[cfg(debug_assertions)]
        let defeat = self.cfg.defeat;
        #[cfg(debug_assertions)]
        if defeat == Defeat::RelayNoRenewal {
            return;
        }
        #[cfg(debug_assertions)]
        let timed_too = defeat == Defeat::RelayRenewTimedJob;
        #[cfg(not(debug_assertions))]
        let timed_too = false;
        let window = self.cfg.relay_ttl_ms.max(1);
        // Read before any check, so a new window never ends later than one window after the
        // moment its authority was seen to stand.
        let now = crate::journal::Clock::now_ms(&crate::journal::SystemClock);
        let due: Vec<(String, relay::Relay, String, String)> = {
            let jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
            jobs.iter()
                .filter_map(|(id, job)| {
                    let relay = job.relay.as_ref()?;
                    let lease = job.lease.as_ref()?;
                    let left = relay.expires_unix_ms().saturating_sub(now);
                    ((!lease.timed || timed_too)
                        && left > 0
                        && left < window / 2
                        && !relay.is_revoked())
                    .then(|| {
                        (
                            id.clone(),
                            relay.clone(),
                            lease.principal.clone(),
                            lease.token_id.clone(),
                        )
                    })
                })
                .collect()
        };
        for (id, relay, principal, token_id) in due {
            let Ok(inc) = IncarnationId::parse(&id) else {
                continue;
            };
            let running = self
                .journal
                .incarnation(&inc)
                .is_some_and(|v| v.lifecycle == Lifecycle::Running);
            #[cfg(debug_assertions)]
            let running = running || defeat == Defeat::RelayRenewNotRunning;
            if !running {
                continue;
            }
            let refused = match self.renewal_lapse(&principal, &token_id) {
                Some(reason) => reason,
                None => match relay.renew(now.saturating_add(window)) {
                    Ok(expires) => {
                        eprintln!("fastenv serve: relay of {inc}: renewed to {expires}");
                        continue;
                    }
                    Err(_) if relay.is_fenced() => NOT_RENEWED_FENCED,
                    // Revoked, closed or expired since it was listed: it has ended.
                    Err(_) => continue,
                },
            };
            let first = self
                .jobs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_mut(&id)
                .and_then(|j| j.lease.as_mut())
                .is_some_and(|l| l.logged.insert(refused));
            if first {
                eprintln!("fastenv serve: relay of {inc}: not renewed: {refused}");
            }
        }
    }

    /// Why the authority a relay was prepared under no longer stands, or `None` while it does.
    fn renewal_lapse(&self, principal: &str, token_id: &str) -> Option<&'static str> {
        let ready = self.auth.is_ready();
        #[cfg(debug_assertions)]
        let ready = ready || self.cfg.defeat == Defeat::RelayRenewDegraded;
        if !ready {
            return Some(NOT_RENEWED_AUTHORITY);
        }
        let enrolled = self.auth.is_enrolled(principal);
        #[cfg(debug_assertions)]
        let enrolled = enrolled || self.cfg.defeat == Defeat::RelayRenewUnenrolled;
        if !enrolled {
            return Some(NOT_RENEWED_OWNER);
        }
        let withdrawn = self.auth.is_withdrawn(token_id);
        #[cfg(debug_assertions)]
        let withdrawn = withdrawn && self.cfg.defeat != Defeat::RelayRenewRevoked;
        if withdrawn {
            return Some(NOT_RENEWED_TOKEN);
        }
        let fenced = self.auth.is_job_of_token_fenced(token_id);
        #[cfg(debug_assertions)]
        let fenced = fenced && self.cfg.defeat != Defeat::RelayRenewFencedJob;
        fenced.then_some(NOT_RENEWED_FENCED)
    }

    // ---- the incarnations a restart left live ------------------------------

    /// Start the timer that decides again about every incarnation the restart left live, until none
    /// is left or the server is gone. It holds the server weakly between passes.
    fn start_recheck(self: &Arc<Self>) -> io::Result<()> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.recovered_ids().is_empty() || self.rechecking.swap(true, SeqCst) {
            return Ok(());
        }
        let me = self.me.clone();
        let every = RECHECK_INTERVAL;
        #[cfg(debug_assertions)]
        let every = self.cfg.recheck_interval.unwrap_or(every);
        let started = std::thread::Builder::new()
            .name("fastenv-recheck".to_owned())
            .spawn(move || loop {
                std::thread::sleep(every);
                let Some(server) = me.upgrade() else {
                    return;
                };
                server.settle_recovered(Settle::All);
                if server.recovered_ids().is_empty() {
                    server.rechecking.store(false, SeqCst);
                    // A hold made after the check above still has its timer.
                    if server.recovered_ids().is_empty() || server.rechecking.swap(true, SeqCst) {
                        return;
                    }
                }
            });
        if let Err(e) = started {
            self.rechecking.store(false, SeqCst);
            return Err(e);
        }
        Ok(())
    }

    /// Start the timer for a job whose move the journal refused to record, if it is not running.
    fn retry_refused_write(&self) {
        if let Some(server) = self.me.upgrade() {
            if let Err(e) = server.start_recheck() {
                tracing::warn!(error = %e, "the recheck timer did not start");
            }
        }
    }

    /// The incarnations the recheck decides again: those the restart left live, and any whose
    /// move the journal refused to record, which it shows `Uncertain` until a write goes through.
    /// A held one stays here until its end is recorded and what it held is given back, so a read
    /// that follows the end waits for the release under the job's gate.
    fn recovered_ids(&self) -> Vec<String> {
        let held = self.journal.unrecorded_ids();
        let mut ids = self.recovered.lock().unwrap_or_else(|p| p.into_inner());
        ids.extend(held);
        ids.iter().cloned().collect()
    }

    fn gate(&self, inc: &IncarnationId) -> Arc<Gate> {
        Arc::clone(
            self.gates
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entry(inc.to_string())
                .or_default(),
        )
    }

    /// Wait for every `stop` that is beginning on a job that reads `running`, so no read
    /// answers `running` for one between that stop's intent and its `Stopping` record. The gate of
    /// an incarnation that has ended is dropped here once nothing holds it: a recheck that records
    /// an end gives back what the job held under the same gate, so a reader of that end waits for it.
    fn wait_for_beginning_stops(&self) {
        let running: Vec<Arc<Gate>> = {
            let mut gates = self.gates.lock().unwrap_or_else(|p| p.into_inner());
            let mut running = Vec::new();
            gates.retain(|id, gate| {
                let view = IncarnationId::parse(id)
                    .ok()
                    .and_then(|i| self.journal.incarnation(&i));
                match view.map(|v| v.lifecycle) {
                    // Every holder of a gate has its own reference, taken under this map's lock.
                    Some(Lifecycle::Exited | Lifecycle::Failed | Lifecycle::Removed) | None => {
                        Arc::strong_count(gate) > 1
                    }
                    Some(l) => {
                        if l == Lifecycle::Running {
                            running.push(Arc::clone(gate));
                        }
                        true
                    }
                }
            });
            running
        };
        for gate in running {
            // A recheck that holds the gate of an `Uncertain` job waits out a cleanup; such a job
            // does not read `running`, so no read waits for it.
            drop(lock_gate(&gate));
        }
    }

    /// Decide again about the incarnations the restart left live (`recovery::reconcile_incarnation`).
    /// One whose end is recorded here gives back what it held, as a job's own exit does. One whose
    /// end the journal refuses to record is shown `Uncertain` and decided again.
    fn settle_recovered(&self, which: Settle) {
        if which == Settle::Exited {
            self.wait_for_beginning_stops();
        }
        #[cfg(debug_assertions)]
        if self.cfg.defeat == Defeat::NoRecheckAfterRestart {
            return;
        }
        for id in self.recovered_ids() {
            let Ok(inc) = IncarnationId::parse(&id) else {
                continue;
            };
            // Read before the gate, so a request never waits behind the cleanup of an `Uncertain` one.
            let uncertain = || {
                self.journal
                    .incarnation(&inc)
                    .is_some_and(|v| v.lifecycle == Lifecycle::Uncertain)
            };
            if which == Settle::Exited && uncertain() {
                continue;
            }
            let gate = self.gate(&inc);
            let claims = lock_gate(&gate);
            if *claims > 0 {
                continue;
            }
            let ended = |v: &crate::journal::IncarnationView| {
                matches!(
                    v.lifecycle,
                    Lifecycle::Exited | Lifecycle::Failed | Lifecycle::Removed
                )
            };
            let Some(view) = self.journal.recorded(&inc).filter(|v| !ended(v)) else {
                // Another path recorded its end and gave back what it held.
                self.journal.clear_hold(&inc);
                self.forget_recovered(&inc);
                continue;
            };
            if !uncertain() && !self.adopted_process_exited(&inc) {
                continue;
            }
            // A job the restart left live follows its launcher. A job whose move the journal refused to
            // record is decided from its process: one still running is never killed for the refusal.
            let left_by_restart = self
                .recovered
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&id);
            let jobs = if left_by_restart {
                jobs_at_restart(self.launcher.as_ref())
            } else {
                recovery::JobsAtRestart::MayRunOn
            };
            let mut report = recovery::Report::default();
            let decided = recovery::reconcile_incarnation(
                &self.journal,
                self.probe.as_ref(),
                jobs,
                &view,
                &mut report,
            );
            // The record says what happened, whatever the call returned.
            if !self.journal.recorded(&inc).is_some_and(|v| ended(&v)) {
                if let Err(e) = decided {
                    tracing::warn!(incarnation = %inc, error = %e, "a recovered incarnation is not decided");
                    #[cfg(debug_assertions)]
                    if self.cfg.defeat == Defeat::NoUnrecordedHold {
                        continue;
                    }
                    self.journal.hold_unrecorded(
                        &inc,
                        &format!("the recovery write was refused and is retried: {e}"),
                    );
                }
                continue;
            }
            #[cfg(debug_assertions)]
            if self.cfg.defeat == Defeat::ReleaseOutsideGate {
                drop(claims);
                if let Some(dir) = &self.cfg.release_pause {
                    pause_at(dir);
                }
                self.release_recovered(&inc);
                continue;
            }
            #[cfg(debug_assertions)]
            if let Some(dir) = &self.cfg.release_pause {
                pause_at(dir);
            }
            self.release_recovered(&inc);
            drop(claims);
        }
    }

    /// Give back what a recovered incarnation held, once its end is recorded.
    fn release_recovered(&self, inc: &IncarnationId) {
        let name = cgroup_name(inc);
        // The charge, the volumes and the deadline go back only on a cgroup proven empty.
        if let Some(proof) = recovery::confirm_cleanup(self.probe.as_ref(), &name).proof() {
            self.close_relay(inc);
            // An `Uncertain` job of this daemon whose cgroup now reads empty gives back its pipes.
            self.release_job(inc);
            let _ = self.ledger.release(inc.as_str(), proof);
            self.detach_volumes(inc, proof, &Proven { _cleaned: proof });
            let _ = self.deadlines.release(inc);
            self.release_held(inc);
        }
        self.forget_recovered(inc);
    }

    /// True when the process this daemon adopted for `inc` is no longer running. A pin that cannot
    /// be read is not an exit.
    fn adopted_process_exited(&self, inc: &IncarnationId) -> bool {
        self.adopted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|a| &a.incarnation == inc && matches!(a.pin.observed(), Ok(None)))
    }

    fn forget_recovered(&self, inc: &IncarnationId) {
        self.recovered
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(inc.as_str());
        self.adopted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|a| &a.incarnation != inc);
    }

    pub fn journal(&self) -> &Arc<Journal> {
        &self.journal
    }

    pub fn authority(&self) -> &Arc<Authority> {
        &self.auth
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    /// The configuration this daemon opened with. Read-only: the integrated foundation
    /// (`native_foundation`) observes wiring from it and never changes it.
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// True when this daemon's launcher mounts a job root and volumes. Without it the server refuses
    /// every job that has an admitted image or a volume (`plan_mounts`), so the foundation does not
    /// publish those integrations as served.
    pub fn launcher_mounts(&self) -> bool {
        self.launcher.mounts_job_root_and_volumes()
    }

    /// What `recovery::reconcile` decided when this daemon opened.
    pub fn recovery(&self) -> &RecoveryView {
        &self.recovery
    }

    /// How many adopted processes this daemon still holds a pidfd for. While a
    /// pidfd is open the PID it names cannot come to mean another process.
    pub fn adopted_pins(&self) -> usize {
        self.adopted.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// The bounded capture spool, where one is configured. The raw spool it
    /// holds is reachable only through its own monitor enrollment; no wire
    /// operation this server answers reads a raw byte.
    pub fn logs(&self) -> Option<&Arc<Pipeline>> {
        self.logs.as_ref()
    }

    /// The authorized redacted-log seam, for an in-process reader.
    pub fn log_source(&self) -> Option<&Arc<LogSource>> {
        self.log_source.as_ref()
    }

    /// Every stream this daemon holds open.
    pub fn streams(&self) -> &Arc<Streams> {
        &self.streams
    }

    /// The capacity authority: controller leases, epochs and replicas.
    pub fn reservations(&self) -> &Arc<Reservations> {
        &self.reservations
    }

    /// This daemon's handle on the domain watchdog. Enrollment and observation
    /// only: enforcement belongs to the watchdog process.
    pub fn deadlines(&self) -> &Arc<watchdog::Enroller> {
        &self.deadlines
    }

    /// Every incarnation this server's journal holds, across principals, for the operator
    /// (`fastenv list-incarnations`). Reads the journal and the stored spec's image name. It
    /// changes nothing and reads no file bytes a spec delivers.
    pub fn operator_incarnations(&self) -> Vec<OperatorIncarnation> {
        // As every wire read: a recovered job whose process exited is never listed as running.
        self.settle_recovered(Settle::Exited);
        let mut rows: Vec<OperatorIncarnation> = self
            .journal
            .all_incarnations()
            .into_iter()
            .map(|v| {
                let live = !matches!(
                    v.lifecycle,
                    Lifecycle::Exited | Lifecycle::Removed | Lifecycle::Failed
                );
                OperatorIncarnation {
                    image: self.spec_image(&v.principal, &v.scope, v.generation),
                    pid: v.identity.as_ref().filter(|_| live).map(|i| i.pid),
                    id: v.id.to_string(),
                    deployment: v.scope.deployment_id.as_str().to_owned(),
                    service: v.scope.service_id.as_str().to_owned(),
                    generation: v.generation.get(),
                    state: v.lifecycle,
                    principal: v.principal,
                }
            })
            .collect();
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        rows
    }

    /// `repository@digest` of the image a generation's stored spec names. `None` when the spec
    /// cannot be read: the list still shows the incarnation.
    fn spec_image(&self, principal: &str, scope: &Scope, g: Generation) -> Option<String> {
        let bytes = match self.journal.spec_digest_of(principal, scope, g) {
            Some(d) => match std::fs::read(self.spec_path_of(principal, scope, &d)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    std::fs::read(self.legacy_spec_path_of(principal, scope, g)).ok()?
                }
                other => other.ok()?,
            },
            None => std::fs::read(self.legacy_spec_path_of(principal, scope, g)).ok()?,
        };
        let v: Value = serde_json::from_slice(&bytes).ok()?;
        let image = v.get("image")?;
        Some(format!(
            "{}@{}",
            image.get("repository")?.as_str()?,
            image.get("digest")?.as_str()?
        ))
    }

    /// Stop one incarnation by id on the operator's word, whichever principal started it. The stop
    /// is the wire `stop` itself: it is made as a request of the owning principal under a session of
    /// its own, so the journal's intent, the pidfd identity check, SIGTERM then SIGKILL, the cgroup
    /// kill and the release of the reservation are the same code. `actor` is recorded in the
    /// incarnation's end. The caller proved the operator before calling.
    pub fn operator_stop(&self, id: &IncarnationId, grace_secs: u64, actor: &str) -> Value {
        self.settle_recovered(Settle::Exited);
        let Some(view) = self.journal.recorded(id) else {
            return refusal_reply(&Refusal::new("incarnation", "unknown-incarnation", None));
        };
        let ids = match (
            crate::journal::fresh_uuid()
                .ok()
                .and_then(|u| SessionId::parse(&u).ok()),
            crate::journal::fresh_uuid()
                .ok()
                .and_then(|u| RequestId::parse(&u).ok()),
        ) {
            (Some(s), Some(r)) => (s, r),
            _ => {
                return refusal_reply(&Refusal::new(
                    "request",
                    "the host could not make a request id",
                    None,
                ))
            }
        };
        let env = Envelope {
            protocol: crate::backend::PROTOCOL_VERSION,
            session: ids.0.clone(),
            request: ids.1,
            scope: view.scope.clone(),
            expected_generation: None,
            incarnation: Some(id.clone()),
            body: Mutation::Stop {
                grace_secs: grace_secs.min(crate::backend::MAX_STOP_GRACE_SECS),
            },
        };
        tracing::info!(incarnation = %id, principal = %view.principal, %actor, "operator stop");
        let reply = self.mutate_as(&view.principal, None, &env, Some(actor));
        // The session was made for this one request.
        let _ = self.journal.close_session(&view.principal, &ids.0);
        reply
    }

    fn crash_if(&self, at: CrashPoint, op: &str) {
        let this_op = self.cfg.crash_op.as_deref().is_none_or(|want| want == op);
        if self.cfg.crash_at == Some(at) && this_op {
            // The whole process stops here, with nothing flushed and no
            // destructor run: exactly what a SIGKILL leaves behind. The
            // barrier's write end closes with it, so every job this daemon
            // holds reads EOF and runs no image code.
            // SAFETY: `_exit` makes no allocation and runs no destructor.
            unsafe { libc::_exit(CRASH_EXIT) };
        }
    }

    // ---- the connection loop ------------------------------------------------

    /// Serve connections behind the socket grant until the listener fails. One
    /// thread per connection.
    pub fn serve(self: &Arc<Self>, listener: UnixListener) -> io::Result<()> {
        socket_grant::enable_passcred(&listener)?;
        for stream in listener.incoming() {
            let stream = stream?;
            let me = Arc::clone(self);
            std::thread::spawn(move || {
                if let Err(e) = me.serve_connection(stream) {
                    tracing::warn!(error = %e, "version 1 connection ended");
                }
            });
        }
        Ok(())
    }

    /// Serve one connection. Every request line presents a token and is bound
    /// to the process that wrote it; a sender the daemon cannot pin is refused
    /// as `peer-unverifiable` and no operation runs.
    pub fn serve_connection(self: &Arc<Self>, stream: UnixStream) -> io::Result<()> {
        let mut conn = self.auth.connect_stream(&stream)?;
        let mut writer = stream.try_clone()?;
        let mut reader = FramedStreamReader::new(stream)?;
        loop {
            let (line, cred) = match reader.next_request() {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "framing error on a version 1 connection");
                    write_line(
                        &mut writer,
                        &refusal_reply(&Refusal::new("request", socket_grant::TOKEN_INVALID, None)),
                    )?;
                    break;
                }
            };
            let sender = u32::try_from(cred.pid)
                .ok()
                .filter(|&pid| pid > 0)
                .and_then(|pid| SenderPeer::of(pid, cred.uid).ok());
            // The token is the caller's secret. It is read out of the line
            // here only because a stream must present it again for every
            // recheck of its life; it is never logged and never put in a reply.
            let token = serde_json::from_str::<Value>(&line)
                .ok()
                .and_then(|v| v.get("token").and_then(Value::as_str).map(str::to_owned));
            let reply = match conn.admit_sender(&line, sender.as_ref().map(|p| p as &dyn PeerProof))
            {
                Admit::Reply(v) => v,
                Admit::Admitted(adm) => {
                    let principal = adm.authority().principal.clone();
                    // A stream open takes the connection over: it carries no
                    // further requests, and its reply is the first of many
                    // lines. Everything else is one request, one reply.
                    if let Some(kind) = Self::stream_query(&adm.request) {
                        let caller = wire_streams::VerifiedCaller::of(adm.authority());
                        let request = adm.request.clone();
                        adm.commit();
                        let socket = writer.try_clone()?;
                        return self.serve_stream(
                            caller,
                            kind,
                            &request,
                            token,
                            sender,
                            socket,
                            &mut writer,
                        );
                    }
                    let reply =
                        self.answer_admitted(&principal, Some(adm.authority()), &adm.request);
                    // A grant commit only ever claims a version 0 fork name.
                    adm.commit();
                    reply
                }
            };
            write_line(&mut writer, &reply)?;
            if conn.should_close() {
                break;
            }
        }
        Ok(())
    }

    /// Answer one admitted line. `principal` comes from the gate, never from
    /// the line.
    pub fn answer(&self, principal: &str, req: &Value) -> Value {
        self.answer_admitted(principal, None, req)
    }

    /// As `answer`, with the verified authority the gate admitted the line under. Image admission
    /// needs it: it is the only source of the grant's image digests and the caller's incarnation.
    /// With none, a daemon that has image admission configured refuses `prepare` by name.
    pub fn answer_admitted(
        &self,
        principal: &str,
        admitted: Option<&AdmittedAuthority>,
        req: &Value,
    ) -> Value {
        if req.get("hello").is_some() {
            return self.hello(req);
        }
        // The verb is named by the one reader the gate uses (`socket_grant::verb_of`). A line that
        // names both a query and a body op is refused there, and refused here again when the
        // server is called without the gate.
        let verb = match socket_grant::verb_of(req) {
            Ok(v) => v,
            Err(r) => return refusal_reply(&r),
        };
        // No request reads, or acts on, a recovered incarnation as running after its process exited.
        self.settle_recovered(Settle::Exited);
        match verb.query() {
            Some("operation") => return self.query_operation(principal, req),
            Some("snapshot") => return self.query_snapshot(principal, req),
            Some(q) if crate::nest_wire::is_nest_query(q) => {
                return self.nest_query(principal, q, req)
            }
            Some(q) if crate::agent_wire::is_agent_query(q) => {
                return self.agent_query(principal, q, req)
            }
            Some(q) if crate::agent_volume_wire::is_agent_volume_query(q) => {
                return self.agent_volume_query(principal, q, req)
            }
            Some(q) if crate::attest_wire::is_attest_query(q) => return self.attest_query(q, req),
            // A stream is not a request with a reply. `serve_connection`
            // dispatches the two stream opens before they reach here, so a
            // caller that sent one down a request connection is told what it
            // must do instead.
            Some(q) if StreamKind::of_query(q).is_some() => {
                return refusal_reply(&Refusal::new(
                    "query",
                    &format!(
                        "{q} opens a stream on a connection of its own, not on a request connection"
                    ),
                    Some(q),
                ))
            }
            Some(other) => {
                return refusal_reply(&Refusal::new(
                    "query",
                    &format!("{other:?} is not a query this server serves"),
                    Some(&format!("query:{other}")),
                ))
            }
            None => {}
        }
        // The controller and replica family is its own request shape on the
        // same connection: it carries no `Mutation`, so it is dispatched
        // before the envelope is decoded.
        if verb.query().is_none() {
            let op = verb.op();
            if crate::reservations::is_controller_op(op) {
                return self.controller(principal, req);
            }
            // The nesting frames are their own request family on the same connection. They carry
            // no `Mutation`, so they are dispatched before the envelope is decoded.
            if crate::nest_wire::is_nest_mutation(op) {
                return self.nest_mutation(principal, op, req);
            }
        }
        let line = req.to_string();
        let env = match decode_envelope(&line, &self.caps.protocol_versions) {
            Ok(e) => e,
            Err(e) => return error_reply(&e),
        };
        self.mutate(principal, admitted, &env)
    }

    /// Which stream a line opens, if it opens one at all. The verb is the gate's reader's.
    fn stream_query(req: &Value) -> Option<StreamKind> {
        socket_grant::verb_of(req)
            .ok()?
            .query()
            .and_then(StreamKind::of_query)
    }

    /// Serve one stream on the connection its open arrived on. The connection
    /// carries no further requests: the reply to the open is the first of its
    /// lines, and the reader cancels by closing its write half.
    ///
    /// Authority is rechecked for the stream's whole life against the token it
    /// presented and the sender this daemon pinned when it was admitted. The
    /// pidfd is held for as long as the stream is, so the pid cannot come to
    /// mean another process underneath it.
    #[allow(clippy::too_many_arguments)]
    fn serve_stream(
        &self,
        caller: wire_streams::VerifiedCaller,
        kind: StreamKind,
        request: &Value,
        token: Option<String>,
        sender: Option<SenderPeer>,
        socket: UnixStream,
        writer: &mut UnixStream,
    ) -> io::Result<()> {
        let principal = caller.principal().to_owned();
        let open = match StreamOpen::parse(request) {
            Ok(o) => o,
            Err(r) => return write_line(writer, &refusal_reply(&r)),
        };
        debug_assert_eq!(open.kind, kind);
        // A stream needs both halves of what every request line needs: the
        // token to check again, and the pinned sender to check it against.
        let (Some(token), Some(peer)) = (token, sender) else {
            return write_line(
                writer,
                &refusal_reply(&Refusal::new("peer", socket_grant::PEER_UNVERIFIABLE, None)),
            );
        };

        // A new reader never reads an exited recovered job as running.
        #[cfg(debug_assertions)]
        let check = self.cfg.defeat != Defeat::NoStreamOpenCheck;
        #[cfg(not(debug_assertions))]
        let check = true;
        if check {
            self.settle_recovered(Settle::Exited);
        }
        let mut events = None;
        let mut logs = None;
        let resume = match kind {
            StreamKind::Events => {
                let scope = open.scope.clone().expect("parse requires it");
                // A cursor past the head of the sequence is refused at the
                // open, not answered with an empty stream.
                if let Err(e) = self.journal.events_scoped(
                    &principal,
                    Some(&scope),
                    open.incarnation.as_ref(),
                    open.after,
                    1,
                ) {
                    let r = e.refusal().unwrap_or_else(|| {
                        Refusal::new(
                            "after",
                            &format!(
                                "cursor-ahead: {} is past the head of the event sequence",
                                open.after.0
                            ),
                            None,
                        )
                    });
                    return write_line(writer, &refusal_reply(&r));
                }
                events = Some(EventFeed::new(
                    Arc::clone(&self.journal),
                    &principal,
                    Some(scope),
                    open.incarnation.clone(),
                    open.after,
                ));
                json!(open.after)
            }
            StreamKind::Logs => {
                let Some(pipeline) = self.logs.clone() else {
                    return write_line(
                        writer,
                        &refusal_reply(&Refusal::new(
                            "logs",
                            &format!(
                                "{}: this daemon captures no logs, so it serves no log stream",
                                wire_streams::STREAM_NOT_SERVED
                            ),
                            Some("logs"),
                        )),
                    );
                };
                let inc = open.incarnation.clone().expect("parse requires it");
                // The gate resolved this scope from the journal already. It is
                // checked again here, so the stream does not depend on one
                // check in one place for whose output it serves.
                match self.journal.incarnation(&inc) {
                    Some(v) if v.principal == principal => {}
                    _ => {
                        return write_line(
                            writer,
                            &refusal_reply(&Refusal::new(
                                "incarnation",
                                socket_grant::SCOPE_DENIED,
                                None,
                            )),
                        )
                    }
                }
                let version = open
                    .redaction_version
                    .clone()
                    .unwrap_or_else(|| pipeline.redaction_version().to_owned());
                // Where the read will start: the position asked for, or the
                // start of what is retained. A raw position names no public
                // segment and is refused by the read itself, by name.
                let start = match open.from.filter(|c| c.segment != 0) {
                    Some(c) => c,
                    None => match pipeline.public_start(&inc) {
                        Some(c) => c.position,
                        None => {
                            return write_line(
                                writer,
                                &refusal_reply(
                                    &PipelineError::UnknownIncarnation {
                                        incarnation: inc.to_string(),
                                    }
                                    .refusal(),
                                ),
                            )
                        }
                    },
                };
                // The position is checked before the stream is opened. A
                // position in the raw offset space, or from another redaction
                // version, is refused here by name and is never answered with
                // whatever public bytes sit at that number. Retention is not
                // refused: a reader behind it is given the explicit gap.
                match pipeline.read_public(
                    &crate::log_pipeline::PublicLogCursor {
                        incarnation: inc.clone(),
                        position: start,
                        redaction_version: version.clone(),
                    },
                    1,
                ) {
                    Ok(_) | Err(PipelineError::PublicPruned { .. }) => {}
                    Err(e) => return write_line(writer, &refusal_reply(&e.refusal())),
                }
                logs = Some(LogFeed::new(
                    pipeline,
                    &inc,
                    open.from.filter(|c| c.segment != 0),
                    Some(version.clone()),
                    wire_streams::log_batch_bytes(open.buffer, self.cfg.streams.outbox_bytes),
                ));
                json!({ "segment": start.segment, "offset": start.offset, "redaction_version": version })
            }
        };

        // The slot and its charge last exactly as long as the stream: the
        // per-principal bound first, then the buffer reserved from the grant.
        let slot = match self.streams.take(&principal) {
            Ok(s) => s,
            Err(r) => return write_line(writer, &refusal_reply(&r)),
        };
        let id = slot.id();
        write_line(writer, &wire_streams::open_reply(id, &open, &resume))?;

        let auth = Arc::clone(&self.auth);
        let line = request.clone();
        let want = principal.clone();
        let recheck = Box::new(move || {
            let seen = auth.recheck_read(&token, &peer as &dyn PeerProof, &line)?;
            if seen != want {
                return Err(Refusal::new(
                    "token",
                    socket_grant::TOKEN_AUDIENCE_MISMATCH,
                    None,
                ));
            }
            Ok(())
        });
        #[cfg(debug_assertions)]
        let defeat = match self.cfg.defeat {
            Defeat::NoStreamRecheck => wire_streams::Defeat::NoRecheck,
            Defeat::NoStreamScope => wire_streams::Defeat::NoScope,
            _ => wire_streams::Defeat::None,
        };
        let served = wire_streams::serve(
            socket,
            slot,
            &open,
            events,
            logs,
            recheck,
            self.cfg.streams,
            #[cfg(debug_assertions)]
            defeat,
        )?;
        tracing::info!(
            principal = %principal,
            kind = kind.name(),
            id = served.id,
            reason = ?served.reason,
            note = %served.note,
            frames = served.frames,
            backpressured = served.backpressured,
            "a wire stream ended"
        );
        Ok(())
    }

    fn hello(&self, req: &Value) -> Value {
        let offered: Vec<u32> = req
            .get("hello")
            .and_then(|h| h.get("versions"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_u64)
                    .map(|v| v as u32)
                    .collect()
            })
            .unwrap_or_default();
        match negotiate(&offered, &self.caps.protocol_versions) {
            Ok(version) => {
                json!({"ok": true, "result": {"version": version, "capabilities": self.caps}})
            }
            Err(e) => error_reply(&e),
        }
    }

    fn query_operation(&self, principal: &str, req: &Value) -> Value {
        let Some(request) = req
            .get("request")
            .and_then(Value::as_str)
            .and_then(|s| crate::backend::RequestId::parse(s).ok())
        else {
            return refusal_reply(&Refusal::new("request", "not a request id", None));
        };
        match self.journal.operation(principal, &request) {
            Some(op) => json!({"ok": true, "result": op}),
            // Never seen is never success. The caller may act under a new
            // request ID; it may not read this as done.
            None => json!({"ok": false, "error": {
                "kind": "not_found",
                "message": "no such request in this session's principal",
            }}),
        }
    }

    fn query_snapshot(&self, principal: &str, req: &Value) -> Value {
        let scope = req.get("scope").cloned().unwrap_or(Value::Null);
        let scope = match serde_json::from_value::<crate::backend::Scope>(scope) {
            Ok(s) => s,
            Err(e) => return refusal_reply(&Refusal::new("scope", &e.to_string(), None)),
        };
        let all = self.journal.snapshot(principal);
        let snap = Snapshot {
            revision: all.revision,
            cursor: all.cursor,
            services: all
                .services
                .into_iter()
                .filter(|v| v.scope == scope)
                .map(|mut v| {
                    v.disk = v.incarnation.as_ref().and_then(|i| self.observed_disk(i));
                    v.root_pid = v.incarnation.as_ref().and_then(|i| self.root_pid(i));
                    v
                })
                .collect(),
        };
        let mut result = json!(snap);
        // The server's open-file use, so an operator sees the limit before jobs fail. Optional: a
        // reply with no `fd` field still parses into `Snapshot`.
        if let Ok(fd) = fd_headroom::observe() {
            result["fd"] = json!(fd);
        }
        json!({"ok": true, "result": result})
    }

    // ---- the nesting frames -----------------------------------------------------

    fn nest_fail(f: crate::nest_wire::NestFail) -> Value {
        use crate::nest_wire::NestFail;
        match f {
            NestFail::Refused(r) => refusal_reply(&r),
            NestFail::Failed(m) if m == "no such scope" => {
                json!({"ok": false, "error": {"kind": "not_found", "message": m}})
            }
            NestFail::Failed(m) => json!({"ok": false, "error": {"kind": "failed", "message": m}}),
        }
    }

    fn nest_unlisted(&self, op: &str) -> Value {
        refusal_reply(&Refusal::new(
            "op",
            &format!("{} does not implement {op}", self.caps.provider),
            Some(&format!("op:{op}")),
        ))
    }

    fn nest_mutation(&self, principal: &str, op: &str, req: &Value) -> Value {
        let Some(nest) = self.cfg.nest.as_ref() else {
            return self.nest_unlisted(op);
        };
        let protocol = req.get("protocol").and_then(Value::as_u64).unwrap_or(0);
        if !self
            .caps
            .protocol_versions
            .iter()
            .any(|v| u64::from(*v) == protocol)
        {
            return refusal_reply(&Refusal::new(
                "protocol",
                &format!(
                    "version {protocol} is not supported (supported {:?})",
                    self.caps.protocol_versions
                ),
                Some("protocol-version"),
            ));
        }
        let text = |k: &str| req.get(k).and_then(Value::as_str).map(str::to_owned);
        let (Some(session), Some(request)) = (text("session"), text("request")) else {
            return refusal_reply(&Refusal::new(
                "request",
                "a nesting frame names its session and request",
                None,
            ));
        };
        let Ok(session_id) = crate::backend::SessionId::parse(&session) else {
            return refusal_reply(&Refusal::new("session", "not a session id", None));
        };
        let Ok(request_id) = crate::backend::RequestId::parse(&request) else {
            return refusal_reply(&Refusal::new("request", "not a request id", None));
        };
        let _ = request_id;
        let scope =
            match serde_json::from_value::<Scope>(req.get("scope").cloned().unwrap_or(Value::Null))
            {
                Ok(s) => s,
                Err(e) => return refusal_reply(&Refusal::new("scope", &e.to_string(), None)),
            };
        if !req.get("incarnation").is_none_or(Value::is_null)
            || !req.get("expected_generation").is_none_or(Value::is_null)
        {
            return refusal_reply(&Refusal::new(
                "request",
                "a nesting frame names no incarnation and no generation",
                None,
            ));
        }
        if let Err(e) = self.journal.open_session(principal, &session_id) {
            return journal_error_reply(&e);
        }
        let mut shape = serde_json::Map::new();
        shape.insert("scope".into(), json!(scope));
        shape.insert("expected_generation".into(), Value::Null);
        shape.insert("incarnation".into(), Value::Null);
        shape.insert(
            "body".into(),
            req.get("body").cloned().unwrap_or(Value::Null),
        );
        let mut canon = String::new();
        crate::backend::canonical_json(&Value::Object(shape), &mut canon);
        let digest = {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(canon.as_bytes());
            format!("sha256:{}", hex::encode(h.finalize()))
        };
        let body = req.get("body").cloned().unwrap_or(Value::Null);
        match nest.mutate(
            &self.caps.provider,
            principal,
            &session,
            &request,
            &scope,
            &digest,
            &body,
        ) {
            Ok(op_view) => json!({"ok": true, "result": op_view}),
            Err(f) => Self::nest_fail(f),
        }
    }

    fn nest_query(&self, principal: &str, query: &str, req: &Value) -> Value {
        let Some(nest) = self.cfg.nest.as_ref() else {
            return refusal_reply(&Refusal::new(
                "query",
                &format!("{query:?} is not a query this server serves"),
                Some(&format!("query:{query}")),
            ));
        };
        let Some(name) = req.get("name").and_then(Value::as_str) else {
            return refusal_reply(&Refusal::new(
                "name",
                "a nesting query names its scope",
                None,
            ));
        };
        match nest.query(principal, query, name) {
            Ok(v) => json!({"ok": true, "result": v}),
            Err(f) => Self::nest_fail(f),
        }
    }

    // ---- the native agent host frames ---------------------------------------------

    fn agent_query(&self, principal: &str, query: &str, req: &Value) -> Value {
        use crate::agent_wire::AgentFail;
        if !self.cfg.agent {
            return refusal_reply(&Refusal::new(
                "query",
                &format!("{query:?} is not a query this server serves"),
                Some(&format!("query:{query}")),
            ));
        }
        let source = ServerAgentSource {
            journal: &self.journal,
            cgroup_root: &self.cfg.cgroup_root,
            relay: self.cfg.relay.as_deref(),
            logs: self.logs.as_deref(),
        };
        match crate::agent_wire::serve(&source, principal, query, req) {
            Ok(v) => json!({"ok": true, "result": v}),
            Err(AgentFail::Refused(r)) => refusal_reply(&r),
            Err(AgentFail::NotFound(m)) => {
                json!({"ok": false, "error": {"kind": "not_found", "message": m}})
            }
            Err(AgentFail::Failed(m)) => {
                json!({"ok": false, "error": {"kind": "failed", "message": m}})
            }
        }
    }

    // ---- CCSD's lifecycle watcher frames (attest_wire.rs) ------------------------------

    /// `attest`, `attest_snapshot` and `present_receipt`. Served only with an enrolled receipt
    /// issuer. The socket grant's op table already admitted the frame by its name.
    fn attest_query(&self, query: &str, req: &Value) -> Value {
        use crate::attest_wire::{self, AttestFail};
        let Some(a) = self.activation.as_ref() else {
            return refusal_reply(&Refusal::new(
                "query",
                &format!("{query:?} is not served: no CCSD receipt issuer is enrolled"),
                Some(&format!("query:{query}")),
            ));
        };
        let now = self.now_ms();
        let out = match query {
            "attest" => attest_wire::attest(a, &self.journal, req, now),
            "attest_snapshot" => Ok(attest_wire::snapshot(a, &self.journal, now)),
            _ => attest_wire::present_target(req).and_then(|inc| {
                let presented = attest_wire::decode_presented(req).map_err(AttestFail::Refused)?;
                let (done, names) = match presented {
                    attest_wire::Presented::Receipt(receipt) => {
                        (self.present_receipt(&inc, receipt), None)
                    }
                    // The type 71 release: the variables' names are answered, never a value.
                    attest_wire::Presented::WithEnv(receipt, env) => {
                        let names = env.names().to_vec();
                        (
                            self.present_receipt_with_env(&inc, receipt, env),
                            Some(names),
                        )
                    }
                };
                done.map(|()| {
                    let mut v = json!({"incarnation": inc.as_str(), "presented": true});
                    if let Some(n) = names {
                        v["release_env_names"] = json!(n);
                    }
                    v
                })
                .map_err(AttestFail::Refused)
            }),
        };
        match out {
            Ok(v) => json!({"ok": true, "result": v}),
            Err(AttestFail::Refused(r)) => refusal_reply(&r),
            Err(AttestFail::NotFound(m)) => {
                json!({"ok": false, "error": {"kind": "not_found", "message": m}})
            }
        }
    }

    // ---- the native agent volume frames --------------------------------------------

    fn agent_volume_query(&self, principal: &str, query: &str, req: &Value) -> Value {
        use crate::agent_volume_wire::VolumeFail;
        if !self.cfg.agent_volumes {
            return refusal_reply(&Refusal::new(
                "query",
                &format!("{query:?} is not a query this server serves"),
                Some(&format!("query:{query}")),
            ));
        }
        let store = crate::agent_volume_wire::VolumeStore::new(
            crate::agent_volume_wire::store_root(&self.cfg.dir),
            crate::agent_volume_wire::VolumeDefeat::None,
        );
        match store.serve(principal, query, req) {
            Ok(v) => json!({"ok": true, "result": v}),
            Err(VolumeFail::Refused(r)) => refusal_reply(&r),
            Err(VolumeFail::Failed(m)) => {
                json!({"ok": false, "error": {"kind": "failed", "message": m}})
            }
        }
    }

    // ---- the controller and replica family ----------------------------------

    /// Answer one controller or replica line. The epoch, the generation, the
    /// worker-type ceiling and the ancestry budget are all checked by
    /// `reservations`; this only parses the line and names the session.
    fn controller(&self, principal: &str, req: &Value) -> Value {
        let env: ControllerEnvelope = match serde_json::from_value(req.clone()) {
            Ok(e) => e,
            Err(e) => return refusal_reply(&Refusal::new("request", &e.to_string(), None)),
        };
        if !self.caps.protocol_versions.contains(&env.protocol) {
            return refusal_reply(&Refusal::new(
                "protocol",
                &format!(
                    "version {} is not supported (supported {:?})",
                    env.protocol, self.caps.protocol_versions
                ),
                Some("protocol-version"),
            ));
        }
        // The session is durable before anything is reserved, the same as for
        // a lifecycle mutation: a controller that lost its reply reconnects
        // into the same session and its request IDs still mean one thing.
        if let Err(e) = self.journal.open_session(principal, &env.session) {
            return journal_error_reply(&e);
        }
        match self.reservations.serve(principal, &env) {
            Ok(result) => json!({"ok": true, "result": result}),
            Err(e) => {
                let r = e.refusal();
                json!({"ok": false, "error": {
                    "kind": "refused",
                    "message": r.to_string(),
                    "refusal": r,
                }})
            }
        }
    }

    // ---- mutations ----------------------------------------------------------

    fn mutate(
        &self,
        principal: &str,
        admitted: Option<&AdmittedAuthority>,
        env: &Envelope,
    ) -> Value {
        self.mutate_as(principal, admitted, env, None)
    }

    /// `mutate`, for a request that the operator made on a principal's behalf. `actor` names who
    /// (`do_stop` writes it into the incarnation's recorded end). The wire never passes one.
    fn mutate_as(
        &self,
        principal: &str,
        admitted: Option<&AdmittedAuthority>,
        env: &Envelope,
        actor: Option<&str>,
    ) -> Value {
        // An endpoint the table declares and this launcher cannot serve is not advertised. It is
        // refused here as unsupported, by name, before the shared rule would call it undeclared.
        if let Mutation::Create { spec } | Mutation::Replace { spec } = &env.body {
            if let Err(r) = self.admit_ingress_classes(spec) {
                return refusal_reply(&r);
            }
        }
        // The shared admission rule runs first, in the server as in the client,
        // so an unadvertised operation, tier, profile, mode or endpoint is
        // refused by field before any side effect.
        if let Err(r) = self.caps.admit(env) {
            return refusal_reply(&r);
        }
        // The endpoints one incarnation holds must fit one network namespace.
        if let Mutation::Create { spec } | Mutation::Replace { spec } = &env.body {
            if let Err(r) = self.admit_relay_grant(spec) {
                return refusal_reply(&r);
            }
        }
        // A spec's env and files reach the job or the spec is refused here, by field, before any side
        // effect. The server never accepts a field it would drop.
        if let Mutation::Create { spec } | Mutation::Replace { spec } = &env.body {
            #[cfg(debug_assertions)]
            let skip = self.cfg.defeat == Defeat::AcceptAndDropDelivery;
            #[cfg(not(debug_assertions))]
            let skip = false;
            if !skip {
                if let Err(r) = admit_delivery(spec, self.launcher.as_ref()) {
                    return refusal_reply(&r);
                }
            }
        }
        // An exec's argv and limits are checked by field before any side effect. A limit
        // this server does not enforce on an exec is refused, never accepted and dropped.
        if let Mutation::Exec { command, limits } = &env.body {
            if let Err(r) = admit_exec(command, limits) {
                return refusal_reply(&r);
            }
        }
        // A session is durable, and `begin` refuses an unopened one. Opening is
        // idempotent for the principal that owns it, so a caller that lost its
        // reply and reconnected keeps its retry window.
        if let Err(e) = self.journal.open_session(principal, &env.session) {
            return journal_error_reply(&e);
        }
        // The defeated server does not verify the caller's request against the
        // durable record: it treats every line as a new request. A caller that
        // lost its reply and retried then gets its effect a second time.
        #[cfg(debug_assertions)]
        let defeated = (self.cfg.defeat == Defeat::NoDurableRequest)
            .then(|| rerequested(env))
            .flatten();
        #[cfg(debug_assertions)]
        let env = defeated.as_ref().unwrap_or(env);
        // A stop holds its job's gate from before its intent is journaled until `Stopping` is
        // recorded, so nothing else records the job in between and no read answers it `running`.
        let gate = match (&env.body, &env.incarnation) {
            (Mutation::Stop { .. }, Some(inc)) if self.journal.recorded(inc).is_some() => {
                Some(self.gate(inc))
            }
            _ => None,
        };
        #[cfg(debug_assertions)]
        let hold = self.cfg.defeat != Defeat::NoStopHold;
        #[cfg(not(debug_assertions))]
        let hold = true;
        let mut held = gate.as_deref().filter(|_| hold).map(lock_gate);
        let ticket = match self.journal.begin(principal, env) {
            Ok(Begin::Fresh(t)) => t,
            Ok(Begin::Replay(op)) => return json!({"ok": true, "result": op}),
            Err(e) => return journal_error_reply(&e),
        };
        self.crash_if(CrashPoint::AfterIntent, env.body.op());
        // Dropping the claim locks the gate. `do_stop` takes the guard and drops it before it
        // returns, so the guard is always gone by then.
        let _claim = gate.as_ref().map(|g| {
            match held.as_mut() {
                Some(claims) => **claims += 1,
                None => *lock_gate(g) += 1,
            }
            Claim(Arc::clone(g))
        });
        let done = match &env.body {
            Mutation::Create { spec } | Mutation::Replace { spec } => {
                self.do_generation(&ticket, env, spec)
            }
            Mutation::Prepare => self.do_prepare(&ticket, env, admitted, None),
            Mutation::PrepareLaunch { launch_env } => {
                self.do_prepare(&ticket, env, admitted, Some(launch_env))
            }
            Mutation::Activate => self.do_activate(&ticket, env),
            Mutation::Stop { grace_secs } => {
                self.do_stop(&ticket, env, *grace_secs, held.take(), actor)
            }
            Mutation::Exec { command, .. } => self.do_exec(&ticket, env, command),
            Mutation::Remove => self.do_remove(&ticket, env),
            // `Capabilities::admit` refused every other operation above.
            other => Err(StepError::Refused(Refusal::new(
                "op",
                &format!("{} does not implement {}", self.caps.provider, other.op()),
                Some(&format!("op:{}", other.op())),
            ))),
        };
        self.finish(&ticket, done)
    }

    /// Journal the outcome, then reply. A refusal that reached here already had
    /// durable intent, so it is a failed operation and not a bare refusal: the
    /// request ID is spent either way.
    fn finish(&self, ticket: &Ticket, done: Result<Step, StepError>) -> Value {
        self.crash_if(CrashPoint::BeforeResult, &ticket.op);
        let mut note = None;
        let (outcome, lifecycle, refusal) = match done {
            Ok(step) => {
                note = step.note;
                (Outcome::Succeeded(step.result), step.lifecycle, None)
            }
            Err(StepError::Refused(r)) => (Outcome::Failed(r.reason.clone()), None, Some(r)),
            Err(StepError::RefusedWithLifecycle { refusal, lifecycle }) => (
                Outcome::Failed(refusal.reason.clone()),
                Some(lifecycle),
                Some(refusal),
            ),
            Err(StepError::Failed { reason, lifecycle }) => {
                (Outcome::Failed(reason), lifecycle, None)
            }
            Err(StepError::Unknown(reason)) => {
                return match self.journal.mark_unknown(ticket, &reason) {
                    Ok(op) => json!({"ok": true, "result": op}),
                    Err(e) => journal_error_reply(&e),
                }
            }
        };
        match self
            .journal
            .complete_noted(ticket, outcome, lifecycle, note)
        {
            Ok(Completed { operation, durable }) => {
                if let Some(r) = refusal {
                    return json!({"ok": false, "error": {
                        "kind": "refused",
                        "message": r.to_string(),
                        "refusal": r,
                        "operation": operation,
                    }});
                }
                let mut v = json!({"ok": true, "result": operation});
                if !durable {
                    v["result"]["durable"] = json!(false);
                }
                v
            }
            Err(e) => {
                // The journal holds a job whose move it refused as `Uncertain`. The timer retries.
                self.retry_refused_write();
                journal_error_reply(&e)
            }
        }
    }

    /// `create` and `replace`: store an immutable spec and allocate the
    /// generation that names it. `replace` is a compare-and-swap: the journal
    /// compares `expected_generation` with the current one when it records
    /// intent and again, under its lock, when it allocates. No incarnation is
    /// touched: the running one keeps its generation until it is stopped.
    fn do_generation(
        &self,
        ticket: &Ticket,
        env: &Envelope,
        spec: &ServiceSpec,
    ) -> Result<Step, StepError> {
        // The profile is admitted against the storage bound this host proved.
        // An observed bound refuses a hostile-writer profile rather than
        // substituting polling for a bound it does not have.
        self.ledger
            .admit_profile(&spec.profile, self.cfg.storage)
            .map_err(|e| StepError::Refused(e.refusal()))?;
        // The spec is stored before its generation exists, under its own
        // digest, so a daemon that dies once the generation is durable never
        // leaves a generation with no spec. A daemon that dies before the
        // allocation leaves an unreferenced file and no generation.
        self.write_spec(&ticket.principal, env, spec)
            .map_err(|e| StepError::Failed {
                reason: format!("the generation spec cannot be stored: {e}"),
                lifecycle: None,
            })?;
        let generation = self
            .journal
            .allocate_generation(ticket, spec)
            .map_err(journal_step_error)?;
        Ok(Step {
            result: json!({"generation": generation.get()}),
            lifecycle: None,
            note: None,
        })
    }

    fn do_prepare(
        &self,
        ticket: &Ticket,
        env: &Envelope,
        admitted: Option<&AdmittedAuthority>,
        launch_env: Option<&BTreeMap<String, String>>,
    ) -> Result<Step, StepError> {
        // Losing the watchdog closes timed-job admission. This runs before an
        // incarnation is allocated, anything is charged and anything is
        // launched, so a refusal costs the caller nothing.
        self.admit_deadline(ticket, env)?;
        let incarnation = self
            .journal
            .allocate_incarnation(ticket)
            .map_err(journal_step_error)?;
        let generation = self
            .journal
            .incarnation(&incarnation)
            .map(|v| v.generation)
            .ok_or_else(|| StepError::Failed {
                reason: "the incarnation just allocated is not in the journal".to_owned(),
                lifecycle: None,
            })?;
        let spec = self
            .read_spec(&ticket.principal, env, generation)
            .map_err(|e| StepError::Failed {
                reason: format!("the generation spec cannot be read: {e}"),
                lifecycle: Some((incarnation.clone(), Lifecycle::Failed, None)),
            })?;
        let fail = |reason: String| StepError::Failed {
            reason,
            lifecycle: Some((incarnation.clone(), Lifecycle::Failed, None)),
        };
        self.journal
            .transition(&incarnation, Lifecycle::Preparing, None, None)
            .map_err(journal_step_error)?;
        self.enable_telemetry(ticket, env, &incarnation, &spec);

        // A launch environment never overrides a name the spec or the provider already hands the job.
        if let Some(l) = launch_env {
            if let Some(name) = l
                .keys()
                .find(|k| spec.env.contains_key(*k) || spec.incarnation_env.as_deref() == Some(k))
            {
                let refusal = Refusal::new(
                    "launch_env",
                    &format!("{name} is already set by the spec, so a launch environment cannot replace it"),
                    None,
                );
                self.telemetry_refused(&incarnation, &refusal);
                self.release_held(&incarnation);
                return Err(StepError::RefusedWithLifecycle {
                    refusal,
                    lifecycle: (incarnation.clone(), Lifecycle::Failed, None),
                });
            }
        }

        // Descriptor headroom before anything is made for the job: no pipe, no socketpair, no
        // launcher. A server too near its soft open-file limit refuses by name with its count, the
        // limit and the job's need, instead of failing part way with "Too many open files".
        if let Err(refusal) = self.admit_fd_headroom(&spec) {
            self.telemetry_refused(&incarnation, &refusal);
            self.release_held(&incarnation);
            return Err(StepError::RefusedWithLifecycle {
                refusal,
                lifecycle: (incarnation.clone(), Lifecycle::Failed, None),
            });
        }

        // Image admission and volumes come before any charge or launch. A refusal fails the
        // incarnation, gives back whatever was taken, and never falls back to an unadmitted image.
        if let Err(refusal) = self.admit_image(admitted, &incarnation, &spec) {
            self.telemetry_refused(&incarnation, &refusal);
            self.release_held(&incarnation);
            return Err(StepError::RefusedWithLifecycle {
                refusal,
                lifecycle: (incarnation.clone(), Lifecycle::Failed, None),
            });
        }
        if let Err(refusal) = self.check_volumes_named(&spec) {
            self.telemetry_refused(&incarnation, &refusal);
            self.release_held(&incarnation);
            return Err(StepError::RefusedWithLifecycle {
                refusal,
                lifecycle: (incarnation.clone(), Lifecycle::Failed, None),
            });
        }

        // A credentialed job needs every declared slot bound. The attachments freeze here, before any
        // launch, so nothing can be attached once a process exists.
        if let Err(refusal) = self.admit_slots(ticket, env, generation, &spec) {
            self.telemetry_refused(&incarnation, &refusal);
            self.release_held(&incarnation);
            return Err(StepError::RefusedWithLifecycle {
                refusal,
                lifecycle: (incarnation.clone(), Lifecycle::Failed, None),
            });
        }

        // The job's root and volume binds are decided and verified before anything is charged or
        // launched. A tampered tree, a missing mount point or a launcher that cannot mount refuses
        // here, so no code of the image runs.
        let mounts = match self.plan_mounts(&ticket.principal, &incarnation, &spec) {
            Ok(m) => m,
            Err(refusal) => {
                self.telemetry_refused(&incarnation, &refusal);
                self.release_held(&incarnation);
                return Err(StepError::RefusedWithLifecycle {
                    refusal,
                    lifecycle: (incarnation.clone(), Lifecycle::Failed, None),
                });
            }
        };

        // Admission before any launch: memory, CPU, pids, disk and one
        // container slot, charged to the grant and every ancestor in one step.
        // Nothing is charged by a refusal.
        let guarantee = if self.cfg.storage == StorageCapability::Hard {
            DiskGuarantee::Hard
        } else {
            DiskGuarantee::Observed
        };
        self.ledger
            .admit_workload(
                incarnation.as_str(),
                &self.cfg.grant_node,
                &spec.limits,
                &self.cfg.cgroup_root,
                guarantee,
                self.cfg.storage,
            )
            .map_err(|e| {
                let r = e.refusal();
                StepError::Failed {
                    reason: format!("{}: {}", r.field, r.reason),
                    lifecycle: Some((incarnation.clone(), Lifecycle::Failed, None)),
                }
            })?;

        let step = self.launch(&incarnation, &spec, &mounts, launch_env);
        if step.is_err() {
            // The charge is given back only once the cgroup is proven empty. An
            // unproven cleanup keeps it, and the next daemon's sweep retries.
            match recovery::confirm_cleanup(self.probe.as_ref(), &cgroup_name(&incarnation)) {
                recovery::Cleanup::Confirmed(proof) => {
                    let _ = self.ledger.release(incarnation.as_str(), &proof);
                }
                recovery::Cleanup::Pending(why) => {
                    tracing::warn!(incarnation = %incarnation, reason = %why, "a failed launch keeps its charge");
                }
            }
            self.release_held(&incarnation);
        }
        step.map_err(|e| match e {
            StepError::Failed { reason, .. } => fail(reason),
            other => other,
        })?;
        // Kept with the live job: the relay's window is renewed only while this authority stands.
        if let Some(who) = admitted {
            if let Some(job) = self
                .jobs
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_mut(incarnation.as_str())
            {
                job.lease = Some(RelayLease {
                    principal: ticket.principal.clone(),
                    token_id: who.token_id.clone(),
                    timed: deadline_secs(&spec).is_some(),
                    logged: BTreeSet::new(),
                });
            }
        }
        // Volumes attach once the job is held, so an attach refused here abandons a job that ran
        // no code. An exclusive writer is fenced: a live or unknown old writer refuses.
        if let Err(refusal) = self.attach_volumes(ticket, &incarnation, &spec) {
            self.telemetry_refused(&incarnation, &refusal);
            self.abandon_prepared(&incarnation);
            return Err(StepError::RefusedWithLifecycle {
                refusal,
                lifecycle: (incarnation.clone(), Lifecycle::Failed, None),
            });
        }
        // A credentialed job gets its activation nonce before it is `Prepared`. The job is held at
        // its barrier and runs no code until a receipt that names this nonce is verified.
        if let Err(refusal) = self.record_activation(env, &incarnation, generation, &spec) {
            self.telemetry_refused(&incarnation, &refusal);
            self.abandon_prepared(&incarnation);
            return Err(StepError::RefusedWithLifecycle {
                refusal,
                lifecycle: (incarnation.clone(), Lifecycle::Failed, None),
            });
        }
        // The deadline is enrolled with the watchdog, and acknowledged by it,
        // before the incarnation is `Prepared` and so before it can activate.
        // The job is held at its barrier throughout, so losing either half of
        // the acknowledgment leaves it there for cleanup and runs no image code.
        self.enroll_deadline(&incarnation, &spec)?;
        self.journal
            .transition(&incarnation, Lifecycle::Prepared, None, None)
            .map_err(journal_step_error)?;
        let _ = self.ledger.set_phase(incarnation.as_str(), Phase::Prepared);
        let pid = self
            .journal
            .incarnation(&incarnation)
            .and_then(|v| v.identity.map(|i| i.pid))
            .unwrap_or_default();
        Ok(Step {
            result: json!({
                "incarnation": incarnation.to_string(),
                "generation": generation.get(),
                "pid": pid,
            }),
            lifecycle: None,
            note: None,
        })
    }

    // ---- the independent deadline -------------------------------------------

    /// Refuse a timed job while this domain has no live watchdog. It reads the
    /// current generation's immutable spec, because the spec is what says
    /// whether the job is timed; a spec it cannot resolve is left to the
    /// ordinary path, which refuses an absent service by name.
    fn admit_deadline(&self, ticket: &Ticket, env: &Envelope) -> Result<(), StepError> {
        #[cfg(debug_assertions)]
        if self.cfg.defeat == Defeat::NoIndependentDeadline {
            return Ok(());
        }
        let Some(g) = env.expected_generation.or_else(|| {
            self.journal
                .current_generation(&ticket.principal, &env.scope)
        }) else {
            return Ok(());
        };
        let Ok(spec) = self.read_spec(&ticket.principal, env, g) else {
            return Ok(());
        };
        if deadline_secs(&spec).is_none() {
            return Ok(());
        }
        let supervision = self.deadlines.supervision();
        if supervision.live_epoch().is_some() {
            return Ok(());
        }
        Err(StepError::Refused(Refusal::new(
            "limits.wall_clock_secs",
            &format!("watchdog-unavailable: {}", supervision.reason()),
            Some("deadline"),
        )))
    }

    /// Enroll the held job's deadline with the domain watchdog and wait for its
    /// acknowledgment. The pinned identity is the journal's own durable record,
    /// never a second observation. A deadline that is not acknowledged abandons
    /// the held job: the barrier closes, the cgroup goes and the reservation is
    /// released, so no image code ever runs on an unsupervised deadline.
    fn enroll_deadline(&self, inc: &IncarnationId, spec: &ServiceSpec) -> Result<(), StepError> {
        let Some(secs) = deadline_secs(spec) else {
            return Ok(());
        };
        #[cfg(debug_assertions)]
        if self.cfg.defeat == Defeat::NoIndependentDeadline {
            self.defeated_deadline_in_this_daemon(inc, secs);
            return Ok(());
        }
        // Every refusal from here gives the held job and its deadline back
        // before it answers: the barrier closes so no image code runs, the
        // cgroup and the reservation go, and the enrollment is released. The
        // incarnation fails with the refusal, so nothing stays live.
        let refuse = |reason: String| -> StepError {
            let _ = self.deadlines.release(inc);
            self.abandon_prepared(inc);
            StepError::RefusedWithLifecycle {
                refusal: Refusal::new("limits.wall_clock_secs", &reason, Some("deadline")),
                lifecycle: (inc.clone(), Lifecycle::Failed, None),
            }
        };
        let Some(process) = self.journal.incarnation(inc).and_then(|v| v.identity) else {
            return Err(refuse(
                "identity-not-durable: a deadline is pinned to the exact process, and none is \
                 durable"
                    .to_owned(),
            ));
        };
        let supervision = self.deadlines.supervision();
        let Some(epoch) = supervision.live_epoch() else {
            return Err(refuse(format!(
                "watchdog-unavailable: {}",
                supervision.reason()
            )));
        };
        let now = crate::journal::Clock::now_ms(&crate::journal::SystemClock);
        // The deadline is measured from preparation, not from the release of the
        // barrier. The job runs no code until it activates, so a deadline from
        // here can only fire earlier than one from activation, never later: the
        // bound stays a bound.
        let Some(deadline) =
            std::num::NonZeroU64::new(now.saturating_add(secs.saturating_mul(1000)))
        else {
            return Err(refuse(
                "no-clock: the host clock cannot time a deadline".to_owned(),
            ));
        };
        let grace = std::num::NonZeroU64::new(self.cfg.deadline_grace_ms.max(1))
            .unwrap_or(std::num::NonZeroU64::MIN);
        let intent = DeadlineIntent {
            incarnation: inc.clone(),
            process,
            deadline_unix_ms: deadline,
            kill_grace_ms: grace,
        };
        if let Err(e) = self.deadlines.enroll_durably(&intent) {
            return Err(refuse(format!("deadline-not-durable: {e}")));
        }
        if let Err(e) = self.deadlines.await_acknowledgment(
            inc,
            epoch,
            Duration::from_millis(self.cfg.deadline_ack_wait_ms),
        ) {
            return Err(refuse(format!("deadline-not-acknowledged: {e}")));
        }
        Ok(())
    }

    /// A timed job activates only against an acknowledgment from the watchdog
    /// that is live now. An acknowledgment a dead generation wrote is not one.
    fn require_deadline_ack(
        &self,
        ticket: &Ticket,
        env: &Envelope,
        inc: &IncarnationId,
    ) -> Result<(), StepError> {
        #[cfg(debug_assertions)]
        if self.cfg.defeat == Defeat::NoIndependentDeadline {
            return Ok(());
        }
        let Some(view) = self.journal.incarnation(inc) else {
            return Ok(());
        };
        let Ok(spec) = self.read_spec(&ticket.principal, env, view.generation) else {
            return Ok(());
        };
        if deadline_secs(&spec).is_none() {
            return Ok(());
        }
        let refuse = |reason: String| {
            StepError::Refused(Refusal::new(
                "limits.wall_clock_secs",
                &reason,
                Some("deadline"),
            ))
        };
        match self.deadlines.observation(inc) {
            WatchdogObservation::Acknowledged { .. } => Ok(()),
            WatchdogObservation::Unavailable { reason } => {
                Err(refuse(format!("watchdog-unavailable: {reason}")))
            }
            WatchdogObservation::Unknown(why) => {
                Err(refuse(format!("deadline-unknown: {why}")))
            }
            other => Err(refuse(format!(
                "deadline-not-acknowledged: the live watchdog has not acknowledged this deadline ({other:?})"
            ))),
        }
    }

    /// End a job that is still held at its barrier, and give back everything
    /// `prepare` took for it. No image code has run, so nothing of the
    /// workload is lost by it.
    fn abandon_prepared(&self, inc: &IncarnationId) {
        let name = cgroup_name(inc);
        self.close_barrier(inc);
        self.close_relay(inc);
        self.reap(inc);
        // The charge is given back only when the cgroup is proven empty. An
        // unproven cleanup keeps it: the cgroup stays on disk as the durable
        // evidence, and the next daemon's sweep retries and counts it as a holder.
        let cleanup = recovery::confirm_cleanup(self.probe.as_ref(), &name);
        if let Some(proof) = cleanup.proof() {
            let _ = self.ledger.release(inc.as_str(), proof);
        }
        self.jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(inc.as_str());
        // The cgroup was killed and read empty and the job never ran code, so its volume
        // attachments are proven over. An unproven cleanup keeps them.
        if let Some(proof) = cleanup.proof() {
            self.detach_volumes(inc, proof, &Proven { _cleaned: proof });
        }
        self.release_held(inc);
    }

    /// The defeated deadline: a timer inside the request-serving daemon, which
    /// is the design this feature exists to replace. Nothing is enrolled, so
    /// the deadline lives only as long as this process does.
    #[cfg(debug_assertions)]
    fn defeated_deadline_in_this_daemon(&self, inc: &IncarnationId, secs: u64) {
        let Some(pin) = self
            .journal
            .incarnation(inc)
            .and_then(|v| v.identity)
            .and_then(|id| self.probe.pin(id.pid).ok().flatten())
        else {
            return;
        };
        let wait = Duration::from_secs(secs);
        std::thread::spawn(move || {
            std::thread::sleep(wait);
            let _ = pin.kill();
        });
    }

    // ---- the bounded TCP relay ---------------------------------------------

    /// Every `network.ingress` name of `spec` is one this launcher's relay agent can serve.
    fn admit_ingress_classes(&self, spec: &ServiceSpec) -> Result<(), Refusal> {
        spec.network.ingress.iter().try_for_each(|name| {
            admit_ingress_class(self.cfg.relay.as_deref(), name, self.launcher.as_ref())
        })
    }

    /// The endpoints `spec` names, with its health endpoint, are ones one job may hold together
    /// (`relay::Declarations::admit_grant`). A daemon with no table refuses at prepare.
    fn admit_relay_grant(&self, spec: &ServiceSpec) -> Result<(), Refusal> {
        self.cfg.relay.as_deref().map_or(Ok(()), |table| {
            table.admit_grant(&spec.relay_granted(), spec.readiness_port())
        })
    }

    /// The descriptor headroom check of `prepare` (`crate::fd_headroom`): the server's open count
    /// plus the job's need, per job and per relay slot, must be at or below its soft limit.
    fn admit_fd_headroom(&self, spec: &ServiceSpec) -> Result<(), Refusal> {
        #[cfg(debug_assertions)]
        if self.cfg.defeat == Defeat::NoFdHeadroom {
            return Ok(());
        }
        let slots = self.cfg.relay.as_deref().map_or(0, |table| {
            table.slots_for(&spec.relay_granted(), spec.readiness_port())
        });
        let need = fd_headroom::need(slots);
        let soft = fd_headroom::soft_limit().map_err(|e| {
            Refusal::new(
                "fds",
                &format!(
                    "{}: the soft open-file limit cannot be read: {e}",
                    fd_headroom::FD_HEADROOM
                ),
                None,
            )
        })?;
        let open = fd_headroom::open_count(soft).map_err(|e| {
            Refusal::new(
                "fds",
                &format!(
                    "{}: the open files cannot be counted: {e}",
                    fd_headroom::FD_HEADROOM
                ),
                None,
            )
        })?;
        fd_headroom::admit(open, need, soft)
    }

    /// Make every pair this incarnation's spec is granted, charged to the
    /// ledger, before the launcher starts the job. `Ok(None)` is a daemon with
    /// no relay table, or a spec that named no endpoint: the job gets loopback
    /// and nothing else, which is what the grant namespace is without this.
    fn open_relay(
        &self,
        inc: &IncarnationId,
        spec: &ServiceSpec,
    ) -> Result<Option<relay::Pairs>, Refusal> {
        let Some(table) = self.cfg.relay.clone() else {
            // A spec that asked for an endpoint on a daemon that can carry
            // none is refused by field, not launched without it.
            if !spec.network.egress.is_empty() || !spec.network.ingress.is_empty() {
                return Err(Refusal::new(
                    "network.egress",
                    &format!(
                        "{}: this daemon declares no relay table, so it carries no endpoint",
                        relay::ENDPOINT_NOT_DECLARED
                    ),
                    Some("relay"),
                ));
            }
            return Ok(None);
        };
        // Asked again at prepare: a spec journaled under a newer launcher gets no pair from an
        // older one.
        self.admit_ingress_classes(spec)?;
        let granted = spec.relay_granted();
        // Readiness is the daemon's own, so the health endpoint on its port is
        // granted to the daemon and never to the spec.
        let health = spec.readiness_port();
        if granted.is_empty() && health.is_none() {
            return Ok(None);
        }
        let clock: Arc<dyn crate::journal::Clock> = Arc::new(crate::journal::SystemClock);
        let now = clock.now_ms();
        #[cfg(debug_assertions)]
        let defeat = match self.cfg.defeat {
            Defeat::RelayCallerDestination => relay::Defeat::CallerDestination,
            Defeat::RelayLeakControlDescriptor => relay::Defeat::LeakControlDescriptor,
            Defeat::RelayNoEndpointBinding => relay::Defeat::NoEndpointBinding,
            Defeat::RelayNoExpiryCheck => relay::Defeat::NoExpiryCheck,
            Defeat::RelayRefusedProbeSpendsPair => relay::Defeat::RefusedProbeSpendsPair,
            _ => relay::Defeat::None,
        };
        #[cfg(not(debug_assertions))]
        let defeat = relay::Defeat::None;
        relay::Setup {
            incarnation: inc.to_string(),
            declarations: table,
            granted,
            health,
            expires_unix_ms: now.saturating_add(self.cfg.relay_ttl_ms.max(1)),
            clock,
            resolver: Arc::clone(&self.resolver),
            ledger: Some((Arc::clone(&self.ledger), self.cfg.grant_node.clone())),
            defeat,
        }
        .open()
        .map(|mut pairs| {
            // A pair is reused only when the job's agent frames its connections, which the
            // launcher says by listing `relay-pair-reuse`.
            if self.launcher.reuses_relay_pairs() {
                pairs.reuse_pairs();
                eprintln!(
                    "fastenv serve: relay of {inc}: pairs are reused, so slots bounds the \
                     connections at once (the launcher lists relay-pair-reuse)"
                );
            } else {
                eprintln!(
                    "fastenv serve: relay of {inc}: a pair is spent when its connection closes, \
                     so slots bounds the connections in all (the launcher does not list \
                     relay-pair-reuse)"
                );
            }
            // A refused probe gives its pair back only when the job's agent keeps it open for the
            // next probe, which the launcher says by listing `relay-probe-reuse`.
            pairs
                .relay
                .reuse_refused_probes(self.launcher.reuses_refused_probe_pairs());
            Some(pairs)
        })
    }

    /// The daemon's half of one incarnation's relay, while it holds one.
    pub fn relay_of(&self, inc: &IncarnationId) -> Option<relay::Relay> {
        self.jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(inc.as_str())
            .and_then(|j| j.relay.clone())
    }

    /// Revoke one incarnation's relay grant. No pair opens afterwards and
    /// every pair carrying bytes is closed, so revocation reaches work in
    /// flight. `stop` and `remove` do this; an operator may do it alone.
    pub fn revoke_relay(&self, inc: &IncarnationId) -> bool {
        match self.relay_of(inc) {
            Some(r) => {
                r.revoke();
                true
            }
            None => false,
        }
    }

    /// Close one incarnation's relay and kill its agent, if the launcher
    /// started one outside the job's own PID namespace.
    fn close_relay(&self, inc: &IncarnationId) {
        let (relay, agent) = {
            let mut jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
            match jobs.get_mut(inc.as_str()) {
                Some(j) => (j.relay.take(), j.relay_agent.take()),
                None => (None, None),
            }
        };
        if let Some(r) = relay {
            r.revoke();
            r.close();
        }
        kill_relay_agent(&agent);
    }

    /// Give back every descriptor this daemon opened for one job whose end is recorded: the barrier
    /// pipe, the launcher's status pipe, the relay's pairs and listeners, and the relay agent's pidfd.
    /// The job's process is already reaped, or is reaped here, and its cgroup read empty, so nothing
    /// writes to these any more. The journal record, the cgroup directory, the spool and the charge
    /// are not touched: `remove` still gives those back, and finds nothing of this left to close
    /// (`fastenv-serve-releases-job-pipes`).
    fn release_job(&self, inc: &IncarnationId) {
        #[cfg(debug_assertions)]
        if self.cfg.defeat == Defeat::KeepJobDescriptorsUntilRemove {
            return;
        }
        let job = self
            .jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(inc.as_str());
        let Some(mut job) = job else {
            return;
        };
        if let Some(r) = job.relay.take() {
            r.revoke();
            r.close();
        }
        kill_relay_agent(&job.relay_agent.take());
        if let Some(b) = job.barrier.take() {
            b.abort();
        }
        if let Some(reap) = job.reap.take() {
            reap();
        }
    }

    /// Probe the job's readiness through the declared health endpoint its spec
    /// named. A spec with no readiness probe, or one on a daemon with no
    /// relay, reports nothing: a readiness that was not measured is never
    /// reported as ready.
    fn readiness(&self, inc: &IncarnationId, spec: &ServiceSpec) -> Option<Readiness> {
        let probe = spec.readiness.as_ref()?;
        let (port, path, deadline) = match probe {
            crate::backend::ReadinessProbe::Tcp {
                port,
                deadline_secs,
            } => (*port, None, *deadline_secs),
            crate::backend::ReadinessProbe::Http {
                port,
                path,
                deadline_secs,
            } => (*port, Some(path.clone()), *deadline_secs),
            // Refused by `Capabilities::admit`, so it cannot reach here.
            crate::backend::ReadinessProbe::Exec { .. } => return None,
        };
        let relay = self.relay_of(inc)?;
        let h = self
            .caps
            .health_endpoints
            .iter()
            .find(|h| h.port == port)?
            .clone();
        // A `tcp` probe is a TCP connect to the job port and asks for no
        // path, so it never borrows one of the endpoint's scoped paths and
        // runs on an endpoint that scopes none. An `http` probe asks for its
        // own path, which the relay refuses unless the endpoint scopes it
        // (`fastenv-daemon-tcp-probe-is-tcp`).
        let within = readiness_wait(deadline, self.cfg.readiness_wait_ms);
        let measured = match &path {
            None => relay.wait_ready_tcp(&h.name, within),
            Some(want) => relay.wait_ready(&h.name, want, within),
        };
        match measured {
            Ok(r) => Some(r),
            Err(refusal) => Some(Readiness {
                endpoint: h.name,
                path: path.unwrap_or_default(),
                status: 0,
                ready: false,
                status_line: refusal.to_string(),
            }),
        }
    }

    /// Make the cgroup, start the job held at the barrier, place it in the
    /// cgroup, then journal the identity the host reports for it. No image code
    /// has run when this returns.
    fn launch(
        &self,
        inc: &IncarnationId,
        spec: &ServiceSpec,
        mounts: &JobMounts,
        launch_env: Option<&BTreeMap<String, String>>,
    ) -> Result<(), StepError> {
        let name = cgroup_name(inc);
        let limits = run_cgroup::Limits {
            memory: spec.limits.memory_bytes,
            pids: spec.limits.pids,
            cpus: spec.limits.cpus,
            cpu_weight: None,
        };
        let cgroup =
            run_cgroup::create_cgroup(&self.cfg.cgroup_root, &name, &limits).map_err(|r| {
                StepError::Failed {
                    reason: format!("the run cgroup cannot be made: {r}"),
                    lifecycle: None,
                }
            })?;
        // A failure before the job is held leaves only the cgroup to remove.
        let no_job = |reason: String| {
            let _ = self.probe.remove_cgroup(&name);
            StepError::Failed {
                reason,
                lifecycle: None,
            }
        };
        let (mut barrier, read) =
            Barrier::new(inc.clone()).map_err(|e| no_job(format!("the barrier pipe: {e}")))?;
        // Every TCP pair the job will ever have is made here, before the
        // launcher starts it: the daemon keeps the peer ends and installs the
        // job's. A relay that cannot be made or charged is a refusal, and the
        // job does not run with a weaker network instead.
        let pairs = match self.open_relay(inc, spec) {
            Ok(p) => p,
            Err(r) => {
                let _ = self.probe.remove_cgroup(&name);
                return Err(StepError::RefusedWithLifecycle {
                    refusal: r,
                    lifecycle: (inc.clone(), Lifecycle::Failed, None),
                });
            }
        };
        let (job_ends, agent_spec, mut relay) = match pairs {
            Some(p) => (p.job_ends, p.agent, Some(p.relay)),
            None => (Vec::new(), relay::AgentSpec::default(), None),
        };
        #[cfg(debug_assertions)]
        let delivery = if self.cfg.defeat == Defeat::AcceptAndDropDelivery {
            JobDelivery::default()
        } else {
            job_delivery(inc, spec, launch_env)
        };
        #[cfg(not(debug_assertions))]
        let delivery = job_delivery(inc, spec, launch_env);
        let launcher = Arc::clone(&self.launcher);
        let argv = spec.command.clone();
        let job_mounts = mounts.clone();
        let start = move || {
            launcher.prepare_delivered(&argv, read, job_ends, &agent_spec, &job_mounts, &delivery)
        };
        // The launcher is started from the server's launch thread, never from the thread serving
        // this connection, so the job outlives the connection that prepared it.
        #[cfg(debug_assertions)]
        let started = if self.cfg.defeat == Defeat::LaunchOnConnectionThread {
            start()
        } else {
            self.launch.run(start).and_then(|r| r)
        };
        #[cfg(not(debug_assertions))]
        let started = self.launch.run(start).and_then(|r| r);
        let held: Held = started.map_err(|e| {
            if let Some(r) = relay.take() {
                r.close();
            }
            no_job(format!("the launcher did not hold the job: {e}"))
        })?;
        let Held {
            pid,
            status,
            wait: reap,
            output,
            relay_agent,
        } = held;

        // A failure once the job is held closes its barrier, so it exits
        // without running any image code, waits for it, then removes the
        // cgroup. Nothing is left running, unreaped or reserved.
        let mut reap = Some(reap);
        let mut relay_for_abandon = relay.clone();
        let mut abandon = |barrier: &mut Barrier, reason: String| -> StepError {
            barrier.close();
            // The relay goes with the job: every pair closes and the charge is
            // given back, so a job that never ran leaves no network behind.
            if let Some(r) = relay_for_abandon.take() {
                r.close();
            }
            kill_relay_agent(&relay_agent);
            if let Some(f) = reap.take() {
                f();
            }
            let _ = self.probe.kill_cgroup(&name);
            let _ = self.probe.remove_cgroup(&name);
            StepError::Failed {
                reason,
                lifecycle: None,
            }
        };

        // The job is held with every containment layer installed. Placing it in
        // its cgroup now means the limits bind before the entrypoint execs, and
        // the identity journalled below is an observation, not an intention.
        let placed = std::fs::write(cgroup.join("cgroup.procs"), pid.to_string());
        let observed = self.probe.observe(pid);
        let identity = match (placed, observed) {
            (Ok(()), Ok(Some(o))) if o.cgroup.ends_with(&name) => ProcessIdentity {
                boot_id: self.cfg.boot_id.clone(),
                pid,
                start_time: o.start_time,
                cgroup: o.cgroup,
            },
            (Err(e), _) => {
                return Err(abandon(
                    &mut barrier,
                    format!("the job cannot be placed in {name}: {e}"),
                ))
            }
            (_, Ok(Some(o))) => {
                return Err(abandon(
                    &mut barrier,
                    format!("the held job reports cgroup {:?}, not {name}", o.cgroup),
                ))
            }
            (_, Ok(None)) => return Err(abandon(&mut barrier, "the held job is gone".to_owned())),
            (_, Err(e)) => {
                return Err(abandon(
                    &mut barrier,
                    format!("the held job cannot be observed: {e}"),
                ))
            }
        };
        self.crash_if(CrashPoint::AfterLaunch, "prepare");
        if let Err(e) = self.journal.record_identity(inc, identity.clone()) {
            return Err(abandon(
                &mut barrier,
                format!("the identity is not durable: {e}"),
            ));
        }
        if let Err(r) = barrier.bind_identity(identity) {
            return Err(abandon(&mut barrier, format!("the barrier identity: {r}")));
        }
        // The relay starts serving only now, with the job held at its barrier
        // and no image code run: a pair that is open before the job exists
        // could carry nothing, and an ingress listener that is bound before
        // the job is prepared would accept into nothing.
        if let Some(r) = &relay {
            if let Err(refusal) = r.start() {
                let mut barrier = barrier;
                return Err(abandon(
                    &mut barrier,
                    format!("the relay cannot serve: {refusal}"),
                ));
            }
        }
        self.jobs.lock().unwrap_or_else(|p| p.into_inner()).insert(
            inc.to_string(),
            Job {
                barrier: Some(barrier),
                _status: status,
                reap,
                relay,
                relay_agent,
                lease: None,
            },
        );
        // Last, once nothing else here can fail: the job is held at the
        // barrier and has run no image code, so no byte of its output can have
        // been written yet, and the capture cannot miss any of it.
        self.start_capture(inc, output);
        Ok(())
    }

    /// Take over the job's output. With a capture configured its bytes go to
    /// the bounded spool and nowhere else; with none configured the pipe is
    /// drained and discarded, because a job whose output nobody reads blocks
    /// on a full pipe.
    fn start_capture(&self, inc: &IncarnationId, output: Option<std::fs::File>) {
        let Some(mut out) = output else {
            return;
        };
        let (Some(pipeline), Some(capture)) = (self.logs.clone(), self.cfg.capture.as_ref()) else {
            std::thread::spawn(move || {
                let _ = io::copy(&mut out, &mut io::sink());
            });
            return;
        };
        let monitoring = capture.monitoring;
        if let Err(e) = pipeline.open_capture(inc, monitoring) {
            // A spool that cannot be charged is monitoring loss, not silence:
            // the job runs with its output discarded and the capture says so.
            tracing::warn!(incarnation = %inc, error = ?e, "no capture spool for this job");
            std::thread::spawn(move || {
                let _ = io::copy(&mut out, &mut io::sink());
            });
            return;
        }
        let inc = inc.clone();
        std::thread::Builder::new()
            .name("fastenv-capture".to_owned())
            .spawn(move || {
                // `pump` checks the spool's room before it takes a byte off
                // the pipe, so a required-monitor profile backpressures the
                // writer instead of discarding what it cannot store. It
                // returns at EOF, having closed the capture.
                match pipeline.pump(&inc, &mut out) {
                    Ok(p) => tracing::debug!(incarnation = %inc, bytes = p.bytes, "capture ended"),
                    Err(e) => tracing::warn!(incarnation = %inc, error = ?e, "capture ended"),
                }
            })
            .ok();
    }

    /// Wait for the job's capture to take the last of its output and close. The
    /// wait is bounded, so a pipe something outside the job's cgroup still holds
    /// cannot keep an ended job reading `running`. The logs stream of such a job
    /// stays open until its capture closes.
    fn finish_capture(&self, inc: &IncarnationId) {
        let Some(pipeline) = &self.logs else {
            return;
        };
        let deadline = std::time::Instant::now() + CAPTURE_FINISH_WAIT;
        while pipeline.capture(inc).is_some_and(|c| !c.closed) {
            if std::time::Instant::now() >= deadline {
                tracing::warn!(incarnation = %inc, "the job ended before its capture closed");
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn do_activate(&self, ticket: &Ticket, env: &Envelope) -> Result<Step, StepError> {
        let inc = ticket
            .incarnation
            .clone()
            .ok_or_else(|| StepError::Refused(Refusal::new("incarnation", "none named", None)))?;
        // A timed job activates only after its deadline is acknowledged. This
        // runs before any lifecycle move, so a refused activation leaves the
        // job prepared and held, exactly where cleanup can reach it.
        self.require_deadline_ack(ticket, env, &inc)?;
        // The pinned image tree is verified again immediately before the entrypoint may run.
        if let Some(images) = &self.cfg.images {
            if let Err(e) = images.recheck(inc.as_str()) {
                let r = Refusal::new("image", &e, Some("image-admission"));
                self.telemetry_refused(&inc, &r);
                return Err(StepError::Refused(r));
            }
        }
        // The volume grants are proven current again: a writer superseded since `prepare`, or an
        // attachment that was revoked, refuses the activation and the held job runs no code.
        if let Err(r) = self.recheck_volumes(&inc) {
            self.telemetry_refused(&inc, &r);
            return Err(StepError::Refused(r));
        }
        // A credentialed job needs a presented receipt that verifies in full. This runs before any
        // lifecycle move, so a forged or missing receipt leaves the job prepared and held.
        let gate = self.receipt_gate(ticket, env, &inc)?;
        // `Activating` needs the durable identity, so the journal refuses the
        // move before any release can be authorized.
        self.journal
            .transition(&inc, Lifecycle::Activating, None, None)
            .map_err(journal_step_error)?;
        let view = self.journal.incarnation(&inc).ok_or_else(|| {
            StepError::Refused(Refusal::new("incarnation", "unknown-incarnation", None))
        })?;
        let want = view.identity.clone().ok_or_else(|| {
            StepError::Refused(Refusal::new("incarnation", "identity-not-durable", None))
        })?;
        // The identity is read from the host again now. A release is authorized
        // only against what the journal holds and what the daemon sees.
        let observed = match self.probe.observe(want.pid) {
            Ok(Some(o)) => ProcessIdentity {
                boot_id: self.cfg.boot_id.clone(),
                pid: want.pid,
                start_time: o.start_time,
                cgroup: o.cgroup,
            },
            Ok(None) => {
                // The held process is gone, so the job has ended: what was opened for it goes now.
                self.release_job(&inc);
                return Err(StepError::Failed {
                    reason: "the prepared job is gone".to_owned(),
                    lifecycle: Some((inc, Lifecycle::Exited, Some(ExitView::Unobserved))),
                });
            }
            Err(e) => {
                return Err(StepError::Unknown(format!(
                    "the prepared job cannot be observed: {e}"
                )))
            }
        };
        let grant = ActivationGrant::authorize(&self.journal, &inc, &observed)
            .map_err(StepError::Refused)?;
        let mut jobs = self.jobs.lock().unwrap_or_else(|p| p.into_inner());
        let job = jobs.get_mut(inc.as_str()).ok_or_else(|| {
            // Nothing in this daemon holds the barrier. Whatever is prepared was
            // prepared by another instance, and its barrier closed when that
            // instance died. The job cannot be released, and nothing pretends it was.
            StepError::Refused(Refusal::new("incarnation", "barrier-closed", None))
        })?;
        let barrier = job.barrier.as_mut().ok_or_else(|| {
            StepError::Refused(Refusal::new("incarnation", "barrier-closed", None))
        })?;
        // The receipt is consumed durably before the release and never after. A crash between the
        // two leaves a consumed receipt and a closed barrier: no code ran and the nonce cannot be
        // used again.
        // The release environment leaves the activation authority here, whatever happens next: a
        // refused or failed activation drops it, and its bytes are wiped.
        let release_env = self
            .activation
            .as_ref()
            .and_then(|a| a.take_env(inc.as_str()));
        if let Some(e) = &release_env {
            // Bound to the incarnation and nonce this receipt was verified for, and to nothing else.
            let bound = gate.as_ref().is_some_and(|g| {
                g.want.incarnation_id == e.incarnation_id && g.want.nonce == e.nonce
            });
            if !bound {
                return Err(StepError::Refused(Refusal::new(
                    "activation.release_env",
                    "release-env-wrong-incarnation",
                    Some("activation-receipt"),
                )));
            }
        }
        let mut late: Option<ReceiptGate> = None;
        match gate {
            Some(g) if g.verify_after_release => late = Some(g),
            Some(g) => {
                if let Err(r) = self.consume_receipt(&inc, &g) {
                    drop(jobs);
                    self.abandon_prepared(&inc);
                    return Err(StepError::RefusedWithLifecycle {
                        refusal: r,
                        lifecycle: (inc, Lifecycle::Failed, None),
                    });
                }
            }
            None => {}
        }
        // The release is the only external effect of `activate`. A crash after
        // it and before the result leaves the operation `unknown`, which is
        // what the contract says for an effect that cannot be re-run.
        match &release_env {
            Some(e) => barrier.release_with_env(&grant, e.block()),
            None => barrier.release(&grant),
        }
        .map_err(StepError::Refused)?;
        drop(jobs);
        // The record of a CCSD-set variable: names and the lower-security exposure, never a value.
        let env_record = release_env.map(|e| {
            json!({
                "names": e.names(),
                "mode": "ccsd-env",
                "security": "lower",
                "exposure": activation::RELEASE_ENV_EXPOSURE,
            })
        });
        // Only the defeated server reaches here with a receipt unchecked: the job has already run.
        if let Some(g) = late {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if let Some(a) = &self.activation {
                if let Err(f) = a.verify(&g.receipt, &g.want, now) {
                    return Err(StepError::Refused(receipt_refusal(f)));
                }
            }
        }
        let _ = self.ledger.set_phase(inc.as_str(), Phase::Running);
        self.supervise_own_exit(&inc);
        // Readiness, through the declared health endpoint and its scoped
        // paths, once the entrypoint is running. A spec with no readiness
        // probe reports none: a readiness that was not measured is never
        // reported as ready, and a probe that did not answer is reported as
        // not ready with the reason it gave.
        let spec = self.read_spec(&ticket.principal, env, view.generation).ok();
        #[cfg(debug_assertions)]
        let unprobed = self.cfg.defeat == Defeat::HealthyWithoutProbe;
        #[cfg(not(debug_assertions))]
        let unprobed = false;
        let ready = if unprobed {
            None
        } else {
            spec.as_ref().and_then(|spec| self.readiness(&inc, spec))
        };
        // The snapshot's health is what the probe measured, journaled so a reader resuming from a
        // cursor sees it (`fastenv-snapshot-reports-health`). No probe that ran, no record: the
        // incarnation stays `unobserved` and is never reported healthy. A record that could not be
        // written leaves it `unobserved` too, the safe direction.
        let measured = match &ready {
            Some(r) => Some((
                if r.ready {
                    HealthState::Healthy
                } else {
                    HealthState::Unhealthy
                },
                serde_json::to_value(r).ok(),
            )),
            None if unprobed && spec.as_ref().is_some_and(|s| s.readiness.is_some()) => {
                Some((HealthState::Healthy, None))
            }
            None => None,
        };
        if let Some((health, readiness)) = measured {
            let _ = self.journal.record_health(&inc, health, readiness);
        }
        if let Some(t) = self.telemetry_of(&inc) {
            t.lifecycle(runtime_telemetry::Lifecycle::Started);
        }
        let mut result = json!({"incarnation": inc.to_string(), "pid": want.pid});
        if let Some(r) = env_record {
            result["release_env"] = r;
        }
        if let Some(r) = ready {
            result["ready"] = json!(r.ready);
            result["readiness"] = serde_json::to_value(&r).unwrap_or(Value::Null);
        }
        Ok(Step {
            result,
            lifecycle: Some((inc, Lifecycle::Running, None)),
            note: None,
        })
    }

    /// Start the thread that records a job's own exit. It takes the job's reaper, so it blocks until the
    /// launcher's process ends, whatever ended it. It holds the server weakly: a dropped server is not kept alive
    /// by a running job.
    fn supervise_own_exit(&self, inc: &IncarnationId) {
        #[cfg(debug_assertions)]
        if self.cfg.defeat == Defeat::NoNaturalExit {
            return;
        }
        let reap = self
            .jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_mut(inc.as_str())
            .and_then(|j| j.reap.take());
        let Some(reap) = reap else {
            return;
        };
        let me = self.me.clone();
        let owned = inc.clone();
        let spawned = std::thread::Builder::new()
            .name("fastenv-exit".to_owned())
            .spawn(move || {
                let code = reap();
                if let Some(server) = me.upgrade() {
                    server.record_own_exit(&owned, code);
                }
            });
        if let Err(e) = spawned {
            tracing::warn!(incarnation = %inc, error = %e, "no thread records this job's own exit");
        }
    }

    /// The job ended and was reaped. Record its exit when nothing else has: a job `stop` is ending records its
    /// own exit, and a job in any other state is left to whoever moved it. The cgroup directory stays for
    /// `remove`, which is what `agent_inventory` reads. Members the entrypoint left are killed by cgroup, and
    /// the charge, the volumes and the deadline are given back only once the cgroup reads empty. Otherwise the
    /// incarnation is held `Uncertain` with the reason and keeps all three.
    fn record_own_exit(&self, inc: &IncarnationId, code: i32) {
        // A job that exits at once can be reaped before `activate` returns, while the incarnation is still
        // `Activating`. `activate` moves it to `Running` as its last step, so wait for that.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let lifecycle = loop {
            let Some(view) = self.journal.incarnation(inc) else {
                return;
            };
            if view.lifecycle != Lifecycle::Activating || std::time::Instant::now() >= deadline {
                break view.lifecycle;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        if lifecycle != Lifecycle::Running {
            return;
        }
        // Every move below is made under the job's gate, and only while it still reads `Running`: a
        // `stop` that has begun records the end itself.
        let gate = self.gate(inc);
        let still_running = || {
            self.journal
                .incarnation(inc)
                .is_some_and(|v| v.lifecycle == Lifecycle::Running)
        };
        // The kernel's limit counters are read before the cgroup is touched, so a group OOM kill, CPU
        // throttling or a refused fork is reported with the exit and never left for the client to guess
        // from an exit code (`limits-oom-cpu-pids-and-observed-disk`).
        let note = run_cgroup::limit_note(&run_cgroup::events_between(
            &run_cgroup::LimitCounters::default(),
            &run_cgroup::read_counters(&self.cfg.cgroup_root.join(cgroup_name(inc))),
        ));
        // `cgroup.kill` is asynchronous, so the exit is not over until the cgroup reads empty.
        let proof = match recovery::confirm_members_gone(self.probe.as_ref(), &cgroup_name(inc)) {
            recovery::Cleanup::Confirmed(proof) => proof,
            recovery::Cleanup::Pending(why) => {
                // Unresolved: the charge, the volumes and the deadline stay, and a later stop or
                // sweep retries. The exit code is kept in the reason.
                let why = format!("the job exited with code {code}; {why}");
                let _held = lock_gate(&gate);
                if still_running()
                    && self
                        .journal
                        .transition(inc, Lifecycle::Uncertain, None, Some(why))
                        .is_ok()
                {
                    self.close_relay(inc);
                } else {
                    self.retry_refused_write();
                }
                return;
            }
        };
        // The cgroup is empty, so every writer is gone. The job is not reported ended
        // before the output it left in the pipe is in the spool.
        self.finish_capture(inc);
        let held = lock_gate(&gate);
        if !still_running() {
            // Another path moved the incarnation first. It records the exit.
            return;
        }
        if let Err(e) =
            self.journal
                .transition(inc, Lifecycle::Exited, Some(ExitView::Code(code)), note)
        {
            // The journal refused the exit. It shows the job `Uncertain`, with the charge, the volumes
            // and the deadline kept, and the timer decides it again from the process and the cgroup.
            tracing::warn!(incarnation = %inc, error = %e, "a job's own exit is not recorded");
            drop(held);
            self.retry_refused_write();
            return;
        }
        drop(held);
        self.close_relay(inc);
        // The end is recorded and the cgroup read empty: the job's pipes go now, not at a
        // `remove` that may never come.
        self.release_job(inc);
        let _ = self.ledger.release(inc.as_str(), &proof);
        // The process was reaped and its cgroup read empty, so the writer is proven over and its
        // volumes detach. The data stays.
        self.detach_volumes(inc, &proof, &Proven { _cleaned: &proof });
        let _ = self.deadlines.release(inc);
        self.release_held(inc);
    }

    fn do_stop(
        &self,
        _ticket: &Ticket,
        env: &Envelope,
        grace_secs: u64,
        beginning: Option<MutexGuard<'_, u32>>,
        actor: Option<&str>,
    ) -> Result<Step, StepError> {
        let named = env
            .incarnation
            .clone()
            .ok_or_else(|| StepError::Refused(Refusal::new("incarnation", "none named", None)))?;
        let target = self.stop_target(env, &named)?;
        #[cfg(debug_assertions)]
        if let Some(dir) = &self.cfg.stop_pause {
            pause_at(dir);
        }
        // The recorded state: a move is decided from it, never from an unrecorded hold.
        let view = self.journal.recorded(&target).ok_or_else(|| {
            StepError::Refused(Refusal::new("incarnation", "unknown-incarnation", None))
        })?;
        let identity = view.identity.clone().ok_or_else(|| {
            StepError::Refused(Refusal::new("incarnation", "identity-not-durable", None))
        })?;

        // A job this daemon still holds at the barrier has never run image
        // code. Closing the barrier ends it without a signal.
        let held = self
            .jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_mut(target.as_str())
            .and_then(|j| j.barrier.as_mut().map(|b| b.is_held()))
            .unwrap_or(false);

        // `Stopping` is only on the lifecycle diagram from `Running`,
        // `Prepared` through `Uncertain`, or `Uncertain`. A prepared job that
        // never activated goes straight to `Exited`, which the diagram allows,
        // and no state is invented for it.
        if crate::journal::can_transition(view.lifecycle, Lifecycle::Stopping) {
            self.journal
                .transition(&target, Lifecycle::Stopping, None, None)
                .map_err(|e| {
                    // The journal shows the job `Uncertain` and the timer decides it again.
                    self.retry_refused_write();
                    journal_step_error(e)
                })?;
            let _ = self.ledger.set_phase(target.as_str(), Phase::Stopping);
        }
        // `Stopping` is recorded: reads may go on.
        drop(beginning);

        let exit = if held {
            // The barrier closes, the job reads EOF and exits 125 with
            // `prepare barrier: ECANCELED`. No image code ever ran, and
            // nothing was signalled.
            self.close_barrier(&target);
            ExitView::Code(crate::ns::SETUP_FAILED)
        } else {
            self.signal_proven(&target, &identity, grace_secs)?
        };
        // `signal_proven` reports `Unobserved` only for a process that was already gone.
        let mut note = (exit == ExitView::Unobserved)
            .then(|| "the process was already gone when the stop reached it".to_owned());
        // An operator's stop says so in the record of the end: who asked, and by which socket.
        if let Some(who) = actor {
            let by = format!("stopped by the operator ({who}) through the operator socket");
            note = Some(match note {
                Some(n) => format!("{by}; {n}"),
                None => by,
            });
        }
        // The cgroup takes whatever the entrypoint left behind. A member is
        // killed by cgroup, never by a PID the daemon read from a file.
        let name = cgroup_name(&target);
        // The first kill lets the job's own process be reaped. `confirm_cleanup` kills again and
        // is the verdict: the charge, the volumes and the deadline go back only once the cgroup
        // reads empty.
        let _ = self.probe.kill_cgroup(&name);
        self.reap(&target);
        let cleanup = recovery::confirm_cleanup(self.probe.as_ref(), &name);
        // The relay grant is revoked and closed with the job: every pair ends,
        // including one carrying bytes, and the relay's own charge is given
        // back. This is before the ledger release so that nothing of the
        // reservation outlives the pairs it paid for.
        self.close_relay(&target);
        let proof = match cleanup {
            recovery::Cleanup::Confirmed(proof) => proof,
            // Unresolved: held `Uncertain` with the reason, still charged, still attached,
            // still under its deadline. A later stop or sweep retries.
            recovery::Cleanup::Pending(why) => {
                return Err(StepError::Failed {
                    reason: why,
                    lifecycle: Some((target, Lifecycle::Uncertain, None)),
                })
            }
        };
        // As for a job's own exit: the output is in the spool before the job reads ended.
        self.finish_capture(&target);
        // The job is reaped and its cgroup read empty: its pipes go with the stop, whether or not
        // a `remove` follows.
        self.release_job(&target);
        let _ = self.ledger.release(target.as_str(), &proof);
        // The cgroup was killed, reaped and read empty, so the writer is proven over and its
        // volumes detach. The data stays.
        self.detach_volumes(&target, &proof, &Proven { _cleaned: &proof });
        // The job is over, so its deadline is given back. Any terminal record
        // the watchdog already wrote for it stays readable.
        let _ = self.deadlines.release(&target);
        self.release_held(&target);
        Ok(Step {
            result: json!({"incarnation": target.to_string(), "exit": exit}),
            lifecycle: Some((target, Lifecycle::Exited, Some(exit))),
            note,
        })
    }

    /// Which incarnation a `stop` acts on. Only the one the request named, and
    /// only when the journal holds it under this principal and scope: `begin`
    /// already refused anything else. The defeated server resolves the
    /// service's live process instead, which is what makes a stale stop land
    /// on the replacement.
    fn stop_target(
        &self,
        env: &Envelope,
        named: &IncarnationId,
    ) -> Result<IncarnationId, StepError> {
        #[cfg(debug_assertions)]
        if self.cfg.defeat == Defeat::NoIncarnationVerification {
            let live = self
                .journal
                .live_incarnations()
                .into_iter()
                .find(|v| v.scope == env.scope);
            if let Some(v) = live {
                return Ok(v.id);
            }
        }
        let _ = env;
        Ok(named.clone())
    }

    /// Signal the pinned process of `identity`, and nothing else. The pidfd is
    /// opened for the journalled PID and then checked again: a start time or a
    /// cgroup that is not the journalled one is a foreign process and is never
    /// signalled.
    fn signal_proven(
        &self,
        inc: &IncarnationId,
        identity: &ProcessIdentity,
        grace_secs: u64,
    ) -> Result<ExitView, StepError> {
        let pin = match self.probe.pin(identity.pid) {
            Ok(Some(p)) => p,
            Ok(None) => return Ok(ExitView::Unobserved),
            Err(e) => {
                return Err(StepError::Unknown(format!(
                    "the target cannot be pinned: {e}"
                )))
            }
        };
        match pin.observed() {
            Ok(Some(o)) if o.start_time == identity.start_time && o.cgroup == identity.cgroup => {}
            Ok(None) => return Ok(ExitView::Unobserved),
            Ok(Some(o)) => {
                tracing::warn!(
                    incarnation = %inc,
                    pid = identity.pid,
                    "the journalled PID is another process now; nothing is signalled"
                );
                let _ = o;
                return Err(StepError::Refused(Refusal::new(
                    "incarnation",
                    "identity-mismatch",
                    None,
                )));
            }
            Err(e) => {
                return Err(StepError::Unknown(format!(
                    "the target cannot be re-observed: {e}"
                )))
            }
        }
        if grace_secs > 0 && pin.signal(libc::SIGTERM).is_ok() {
            let deadline = std::time::Instant::now()
                + Duration::from_secs(grace_secs.min(crate::backend::MAX_STOP_GRACE_SECS));
            while std::time::Instant::now() < deadline {
                match pin.observed() {
                    Ok(None) => return Ok(ExitView::Signal(libc::SIGTERM)),
                    _ => std::thread::sleep(Duration::from_millis(20)),
                }
            }
        }
        match pin.kill() {
            Ok(()) => Ok(ExitView::Signal(libc::SIGKILL)),
            Err(e) => Err(StepError::Unknown(format!(
                "the target cannot be ended: {e}"
            ))),
        }
    }

    /// `exec`: run `command` once in the named running incarnation's containment and report its
    /// exit. `begin` already proved the incarnation is this principal's, in this scope, and
    /// `running`, and made the intent durable, so a repeat of this request ID never reaches here.
    ///
    /// The command is launched through the incarnation's own launcher, with its generation's
    /// root, volumes, environment and files, held at a barrier of its own. It is placed in the
    /// incarnation's cgroup, so its limits bind it and `stop` ends it, and only then released.
    /// Before the release nothing has run, so every failure there is `failed`. After the release
    /// the command may have run, so an exit that cannot be observed is `unknown`.
    fn do_exec(
        &self,
        ticket: &Ticket,
        env: &Envelope,
        command: &[String],
    ) -> Result<Step, StepError> {
        let inc = ticket
            .incarnation
            .clone()
            .ok_or_else(|| StepError::Refused(Refusal::new("incarnation", "none named", None)))?;
        let view = self.journal.incarnation(&inc).ok_or_else(|| {
            StepError::Refused(Refusal::new("incarnation", "unknown-incarnation", None))
        })?;
        let identity = view.identity.clone().ok_or_else(|| {
            StepError::Refused(Refusal::new("incarnation", "identity-not-durable", None))
        })?;
        let not_run = |reason: String| StepError::Failed {
            reason,
            lifecycle: None,
        };
        // The incarnation's own process must be the journalled one, now. A PID that is gone or
        // that is another process is not this incarnation, and nothing is run on its behalf.
        match self.probe.observe(identity.pid) {
            Ok(Some(o)) if o.start_time == identity.start_time && o.cgroup == identity.cgroup => {}
            Ok(Some(_)) => {
                return Err(StepError::Refused(Refusal::new(
                    "incarnation",
                    "identity-mismatch",
                    None,
                )))
            }
            Ok(None) => return Err(not_run("the incarnation's process is gone".to_owned())),
            Err(e) => {
                return Err(not_run(format!(
                    "the incarnation's process cannot be observed: {e}"
                )))
            }
        }
        let spec = self
            .read_spec(&ticket.principal, env, view.generation)
            .map_err(|e| not_run(format!("the generation spec cannot be read: {e}")))?;
        let mounts = self
            .plan_mounts(&ticket.principal, &inc, &spec)
            .map_err(StepError::Refused)?;
        let delivery = job_delivery(&inc, &spec, None);
        let name = cgroup_name(&inc);
        let cgroup = self.cfg.cgroup_root.join(&name);

        // The exec's own barrier: the daemon holds the only write end.
        let mut fds = [0i32; 2];
        // SAFETY: fds is a valid two-int buffer.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
            return Err(not_run(format!(
                "the exec barrier pipe: {}",
                io::Error::last_os_error()
            )));
        }
        // SAFETY: pipe2 returned two new descriptors nobody else owns.
        let (read, release) = unsafe {
            use std::os::fd::FromRawFd;
            (
                std::os::fd::OwnedFd::from_raw_fd(fds[0]),
                std::fs::File::from_raw_fd(fds[1]),
            )
        };
        let launcher = Arc::clone(&self.launcher);
        let argv = command.to_vec();
        let start = move || {
            launcher.prepare_delivered(
                &argv,
                read,
                Vec::new(),
                &relay::AgentSpec::default(),
                &mounts,
                &delivery,
            )
        };
        // From the server's launch thread, as every job is, so the command outlives the
        // connection that asked for it exactly as long as the incarnation does.
        let held: Held = self
            .launch
            .run(start)
            .and_then(|r| r)
            .map_err(|e| not_run(format!("the launcher did not hold the exec: {e}")))?;
        let Held {
            pid,
            status,
            wait,
            output,
            relay_agent,
        } = held;
        // A failure before the release closes the barrier: the held command exits without
        // running, and is reaped.
        let abandon =
            |release: std::fs::File, wait: Box<dyn FnOnce() -> i32 + Send>, why: String| {
                drop(release);
                kill_relay_agent(&relay_agent);
                wait();
                not_run(why)
            };
        // Appended, with whitespace on both sides: the kernel strips it, and a fixture tree, whose
        // `cgroup.procs` is an ordinary file, keeps the service's own PID beside the exec's.
        let placed = std::fs::OpenOptions::new()
            .append(true)
            .open(cgroup.join("cgroup.procs"))
            .and_then(|mut f| f.write_all(format!("\n{pid}\n").as_bytes()));
        if let Err(e) = placed {
            return Err(abandon(
                release,
                wait,
                format!("the exec cannot be placed in {name}: {e}"),
            ));
        }
        match self.probe.observe(pid) {
            Ok(Some(o)) if o.cgroup.ends_with(&name) => {}
            other => {
                return Err(abandon(
                    release,
                    wait,
                    format!("the held exec is not in {name}: {other:?}"),
                ))
            }
        }
        let mut release = release;
        if let Err(e) = release.write_all(&[crate::ns::BARRIER_RELEASE]) {
            // The held command closed its end before it read the release byte, so it never ran.
            return Err(abandon(
                release,
                wait,
                format!("the exec barrier closed before its release: {e}"),
            ));
        }
        drop(release);
        if let Some(mut out) = output {
            std::thread::spawn(move || {
                let _ = io::copy(&mut out, &mut io::sink());
            });
        }
        let code = wait();
        drop(status);
        kill_relay_agent(&relay_agent);
        if code < 0 {
            return Err(StepError::Unknown(
                "the exec was released and its exit was not observed".to_owned(),
            ));
        }
        Ok(Step {
            result: json!({"incarnation": inc.to_string(), "exit": code}),
            lifecycle: None,
            note: None,
        })
    }

    fn do_remove(&self, ticket: &Ticket, env: &Envelope) -> Result<Step, StepError> {
        let inc = ticket
            .incarnation
            .clone()
            .ok_or_else(|| StepError::Refused(Refusal::new("incarnation", "none named", None)))?;
        // `begin` refused anything but an exited or failed incarnation, so
        // nothing here can end a running process.
        let name = cgroup_name(&inc);
        // The first kill lets the job's own process be reaped. `confirm_cleanup` kills again and
        // is the verdict.
        let _ = self.probe.kill_cgroup(&name);
        self.reap(&inc);
        let proof = match recovery::confirm_cleanup(self.probe.as_ref(), &name) {
            recovery::Cleanup::Confirmed(proof) => proof,
            // Unresolved: the incarnation is not removed. Its charge, its deadline, its volumes
            // and its spool stay, and the failed operation records the reason. A later remove
            // retries.
            recovery::Cleanup::Pending(why) => {
                return Err(StepError::Failed {
                    reason: why,
                    lifecycle: None,
                })
            }
        };
        self.close_relay(&inc);
        let _ = self.ledger.release(inc.as_str(), &proof);
        let _ = self.deadlines.release(&inc);
        // `begin` refused anything but an exited or failed incarnation, so the journal can prove
        // the writer terminated. The data stays: removing a service detaches and never deletes.
        self.detach_volumes(&inc, &proof, &JournalLiveness(&self.journal));
        self.disk_watch
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(inc.as_str());
        self.release_held(&inc);
        // The spool goes with the incarnation: its files are removed and both
        // its reservations released. Cleanup takes no work budget.
        if let Some(p) = &self.logs {
            let _ = p.release_capture(&inc);
        }
        self.jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(inc.as_str());
        self.drop_file_store_if_last(&ticket.principal, &env.scope, &inc);
        Ok(Step {
            result: json!({"incarnation": inc.to_string()}),
            lifecycle: Some((inc, Lifecycle::Removed, None)),
            note: None,
        })
    }

    // ---- the integrated foundation: images, volumes, telemetry ----------------

    fn telemetry_of(&self, inc: &IncarnationId) -> Option<Arc<RuntimeTelemetry>> {
        self.telemetry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(inc.as_str())
            .cloned()
    }

    fn telemetry_refused(&self, inc: &IncarnationId, r: &Refusal) {
        if let Some(t) = self.telemetry_of(inc) {
            t.admission_refused(&r.field, r.missing_capability.as_deref());
        }
    }

    /// Enable this incarnation's exporter when the daemon has a collector and the spec's own egress
    /// grant lists `collector`. Any refusal leaves telemetry off: observability never blocks a job,
    /// and nothing is exported to a destination the operator did not enroll.
    fn enable_telemetry(
        &self,
        ticket: &Ticket,
        env: &Envelope,
        inc: &IncarnationId,
        spec: &ServiceSpec,
    ) {
        let Some(cfg) = &self.cfg.telemetry else {
            return;
        };
        let egress = spec.network.egress.clone();
        let Ok(attribution) = runtime_telemetry::Attribution::new(
            &ticket.principal,
            inc.as_str(),
            &spec.tier,
            &cfg.tenant,
            &cfg.project,
            env.scope.deployment_id.as_str(),
            env.scope.service_id.as_str(),
        ) else {
            return;
        };
        let attrs = serde_json::Map::new();
        let req = runtime_telemetry::Request {
            collector_id: &cfg.collector_id,
            egress: &egress,
            traceparent: None,
            attributes: &attrs,
        };
        let made = match &cfg.sink {
            Some(f) => {
                RuntimeTelemetry::enable_with(&cfg.policy, attribution, &req, cfg.limits, |d| {
                    f(d).map(BoxedSink)
                })
            }
            None => RuntimeTelemetry::enable(&cfg.policy, attribution, &req, cfg.limits),
        };
        if let Ok(t) = made {
            self.telemetry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(inc.to_string(), Arc::new(t));
        }
    }

    /// Authorize and pin the spec's image for this incarnation. A daemon with no image admission
    /// admits by form only, as before, and publishes that it cannot.
    fn admit_image(
        &self,
        admitted: Option<&AdmittedAuthority>,
        inc: &IncarnationId,
        spec: &ServiceSpec,
    ) -> Result<(), Refusal> {
        let Some(images) = &self.cfg.images else {
            return Ok(());
        };
        let Some(who) = admitted else {
            return Err(Refusal::new(
                "image",
                "no-verified-authority: image admission needs the gate's verified authority",
                Some("image-admission"),
            ));
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        images
            .admit(who, &spec.image, inc.as_str(), now)
            .map_err(|name| Refusal::new("image", &name, Some("image-admission")))
    }

    /// A spec that names a volume on a daemon with none is refused by name: a mount that cannot be
    /// served is never silently dropped.
    fn check_volumes_named(&self, spec: &ServiceSpec) -> Result<(), Refusal> {
        // An agent volume (`ctl-agent-`) is served by the agent store, never by the operator's volumes.
        let operator = spec
            .volumes
            .iter()
            .any(|m| !crate::agent_volume_wire::is_agent_volume_name(&m.name));
        if !operator || self.cfg.volumes.is_some() {
            return Ok(());
        }
        Err(Refusal::new(
            "volumes",
            "volumes-not-served: this daemon has no operator volumes",
            Some("volumes"),
        ))
    }

    /// Attach every named volume: read-only mounts as readers, the rest as the one exclusive writer.
    /// The expected generation is the volume's current one, so the fence is the liveness proof of
    /// the old writer, never a caller's number.
    fn attach_volumes(
        &self,
        ticket: &Ticket,
        inc: &IncarnationId,
        spec: &ServiceSpec,
    ) -> Result<(), Refusal> {
        let Some(vols) = &self.cfg.volumes else {
            return Ok(());
        };
        let scope = format!(
            "{}/{}",
            ticket.scope.deployment_id.as_str(),
            ticket.scope.service_id.as_str()
        );
        let life = JournalLiveness(&self.journal);
        for m in spec
            .volumes
            .iter()
            .filter(|m| !crate::agent_volume_wire::is_agent_volume_name(&m.name))
        {
            let access = if m.read_only {
                Access::ReadOnly
            } else {
                Access::ExclusiveWrite
            };
            let Some(rec) = vols.get(&m.name) else {
                return Err(Refusal::new(
                    "volumes",
                    &format!("unknown-volume: {}", m.name),
                    Some("volumes"),
                ));
            };
            let token = match &m.before_service {
                // The setup-job hand-over: the writer is this job, and the volume stays the
                // service's. It detaches with the job, as every writer does.
                Some(service) if access == Access::ExclusiveWrite => {
                    let deployment = ticket.scope.deployment_id.as_str();
                    let live = || self.live_incarnation_of(&ticket.principal, deployment, service);
                    vols.attach_hand_over(
                        &ticket.principal,
                        &scope,
                        &m.name,
                        inc.as_str(),
                        rec.generation,
                        &life,
                        &HandOver {
                            service_scope: &format!("{deployment}/{service}"),
                            service_live: &live,
                        },
                    )
                }
                _ => vols.attach(
                    &ticket.principal,
                    &scope,
                    &m.name,
                    inc.as_str(),
                    access,
                    rec.generation,
                    &life,
                ),
            }
            .map_err(|e| e.refusal())?;
            self.volume_grants
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entry(inc.to_string())
                .or_default()
                .push(VolumeGrant {
                    volume: m.name.clone(),
                    access,
                    token,
                });
            if access == Access::ExclusiveWrite {
                self.disk_watch
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entry(inc.to_string())
                    .or_insert_with(|| DiskWatch {
                        volumes: Vec::new(),
                        limit_bytes: spec.limits.disk_bytes,
                        last: None,
                    })
                    .volumes
                    .push(m.name.clone());
            }
        }
        Ok(())
    }

    /// An incarnation of the service that is not proven ended. A `Failed` one that still holds a
    /// volume is caught by the volume's own attachment.
    fn live_incarnation_of(
        &self,
        principal: &str,
        deployment: &str,
        service: &str,
    ) -> Option<String> {
        self.journal
            .all_incarnations()
            .into_iter()
            .find(|v| {
                v.principal == principal
                    && v.scope.deployment_id.as_str() == deployment
                    && v.scope.service_id.as_str() == service
                    && !matches!(
                        v.lifecycle,
                        Lifecycle::Exited | Lifecycle::Removed | Lifecycle::Failed
                    )
            })
            .map(|v| v.id.to_string())
    }

    // ---- the root pid -----------------------------------------------------------

    /// The host pid of `inc`'s root process, only while `inc` is `Running` and the journalled process
    /// is still that process now (same start time and cgroup). Any other state, a gone process or a
    /// reused pid is `None`: a stopped incarnation never reports a pid, and a pid is never invented
    /// (`fastenv-incarnation-root-pid`).
    fn root_pid(&self, inc: &IncarnationId) -> Option<u32> {
        let view = self.journal.incarnation(inc)?;
        if view.lifecycle != Lifecycle::Running {
            return None;
        }
        let id = view.identity?;
        match self.probe.observe(id.pid) {
            Ok(Some(o)) if o.start_time == id.start_time && o.cgroup == id.cgroup => {
                #[cfg(debug_assertions)]
                if self.cfg.defeat == Defeat::RootPidIsServer {
                    return Some(std::process::id());
                }
                Some(id.pid)
            }
            _ => None,
        }
    }

    // ---- observed disk use ------------------------------------------------------

    /// Walk the writable volumes of `inc` now. `None` when the incarnation holds no writable
    /// volume, or a walk fails: not observed, never zero. The bound reported is the one this
    /// server declares, so a server that declares `observed` never reports a hard bound.
    fn observe_disk(&self, w: &DiskWatch, final_reading: bool) -> Option<DiskUsage> {
        let vols = self.cfg.volumes.as_ref()?;
        let bound = self.caps.disk?;
        let (mut bytes, mut inodes, mut budget_over) = (0u64, 0u64, false);
        for id in &w.volumes {
            let u = vols.observe_usage(id).ok()?;
            bytes = bytes.saturating_add(u.bytes);
            inodes = inodes.saturating_add(u.inodes);
            budget_over |= u.over_bytes || u.over_inodes;
        }
        Some(DiskUsage {
            bound,
            bytes,
            inodes,
            limit_bytes: w.limit_bytes,
            over: budget_over || w.limit_bytes.is_some_and(|l| bytes > l),
            final_reading,
        })
    }

    /// The observed disk use of `inc` for the snapshot: the frozen last reading of an incarnation
    /// whose volumes detached, else a walk now.
    fn observed_disk(&self, inc: &IncarnationId) -> Option<DiskUsage> {
        let watch = self.disk_watch.lock().unwrap_or_else(|p| p.into_inner());
        let w = watch.get(inc.as_str())?;
        match &w.last {
            Some(last) => Some(last.clone()),
            None => self.observe_disk(w, false),
        }
    }

    /// Freeze the last reading of `inc`, before its volumes detach and another writer may follow.
    fn freeze_disk(&self, inc: &IncarnationId) {
        let mut watch = self.disk_watch.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(w) = watch.get(inc.as_str()) {
            if w.last.is_none() {
                let last = self.observe_disk(w, true);
                if let Some(w) = watch.get_mut(inc.as_str()) {
                    w.last = last;
                }
            }
        }
    }

    /// Prove every grant `prepare` took is still the current one. A writer is current only while
    /// its token is the volume's one exclusive writer (`check_write`). A reader is current only
    /// while its attachment exists. Anything else is a revoked grant.
    fn recheck_volumes(&self, inc: &IncarnationId) -> Result<(), Refusal> {
        let Some(vols) = &self.cfg.volumes else {
            return Ok(());
        };
        let grants = self.volume_grants.lock().unwrap_or_else(|p| p.into_inner());
        let Some(held) = grants.get(inc.as_str()) else {
            return Ok(());
        };
        for g in held {
            let current = match g.access {
                Access::ExclusiveWrite => vols.check_write(&g.token).is_ok(),
                Access::ReadOnly => vols
                    .get(&g.volume)
                    .is_some_and(|r| r.attachments.iter().any(|a| a.incarnation == inc.as_str())),
            };
            if !current {
                return Err(Refusal::new(
                    "volumes",
                    &format!(
                        "grant-revoked: {} is no longer attached to this incarnation",
                        g.volume
                    ),
                    Some("volumes"),
                ));
            }
        }
        Ok(())
    }

    /// Decide what the launcher mounts, before anything is charged. The root is the pinned image
    /// tree, verified now. Each spec volume is a bind of the operator's data directory at the
    /// spec's path, read-only exactly when the spec says so. A job needing any mount on a launcher
    /// that mounts nothing is refused as unsupported: it is never started in the launcher's own
    /// root or without its volume.
    fn plan_mounts(
        &self,
        principal: &str,
        inc: &IncarnationId,
        spec: &ServiceSpec,
    ) -> Result<JobMounts, Refusal> {
        let refuse =
            |field: &str, reason: String, cap: &str| Refusal::new(field, &reason, Some(cap));
        let makes_points = self.launcher.makes_mount_points();
        let check_point = |root: &Path, target: &Path| {
            if makes_points {
                mount_points::present(root, target, false).map(|_| ())
            } else {
                check_mount_point(root, target)
            }
        };
        let mut mounts = JobMounts::default();
        if let Some(images) = &self.cfg.images {
            #[cfg(debug_assertions)]
            let verify = self.cfg.defeat != Defeat::NoMountVerification;
            #[cfg(not(debug_assertions))]
            let verify = true;
            mounts.root = images
                .job_root(inc.as_str(), verify)
                .map_err(|e| refuse("image", e, "image-admission"))?;
        }
        // An agent volume (`ctl-agent-`) is the presenting principal's own, found in the agent store by the
        // principal the gate named. A name that is not in that principal's store, or another principal's, is
        // `unknown-volume`, and a daemon without the volume frames serves none. The grant named the volume at
        // `create` (the gate checks `mounts`), so an unnamed volume never reaches here.
        for m in spec
            .volumes
            .iter()
            .filter(|m| crate::agent_volume_wire::is_agent_volume_name(&m.name))
        {
            let bad = |why: &str| {
                refuse(
                    "volumes",
                    format!("mount-refused: {}: {why}", m.name),
                    "volumes",
                )
            };
            if !self.cfg.agent_volumes {
                return Err(bad("unknown-volume"));
            }
            let source = crate::agent_volume_wire::tree_dir(
                &crate::agent_volume_wire::store_root(&self.cfg.dir),
                principal,
                &m.name,
            )
            .ok_or_else(|| bad("unknown-volume"))?;
            let target = PathBuf::from(&m.path);
            if let Some(root) = &mounts.root {
                check_point(root, &target).map_err(|w| bad(&w))?;
            }
            mounts.binds.push(crate::ns::Bind {
                source,
                target,
                read_only: m.read_only,
            });
        }
        if let Some(vols) = &self.cfg.volumes {
            for m in spec
                .volumes
                .iter()
                .filter(|m| !crate::agent_volume_wire::is_agent_volume_name(&m.name))
            {
                let bad = |why: &str| {
                    refuse(
                        "volumes",
                        format!("mount-refused: {}: {why}", m.name),
                        "volumes",
                    )
                };
                if vols.get(&m.name).is_none() {
                    return Err(bad("unknown-volume"));
                }
                let target = PathBuf::from(&m.path);
                let source = vols.data_dir(&m.name);
                if !source.is_dir() {
                    return Err(bad("the data directory is missing"));
                }
                // The mount point must already be a real directory of the verified tree. Making
                // it would change the immutable tree, so a missing one is refused, unless the
                // launcher makes it outside the tree.
                if let Some(root) = &mounts.root {
                    check_point(root, &target).map_err(|w| bad(&w))?;
                }
                mounts.binds.push(crate::ns::Bind {
                    source,
                    target,
                    read_only: m.read_only,
                });
            }
        }
        if makes_points {
            // Decided again here for all of them together, so the launcher's own refusal comes before
            // anything is charged.
            mount_points::missing(&mounts, spec.files.iter().map(|f| Path::new(&f.path)))
                .map_err(|w| refuse("volumes", format!("mount-refused: {w}"), "volumes"))?;
        }
        if let Some(pool) = &self.cfg.project_pool {
            admit_hard_disk(pool, spec, &mounts)?;
        }
        // A file a pinned tree is to show must already be a plain file of the tree: the launcher binds
        // onto it and never creates one, because that would change the verified tree. A missing one is
        // refused here, before anything is charged or launched, rather than failing inside the setup.
        if let Some(root) = mounts.root.as_ref().filter(|_| !makes_points) {
            for f in &spec.files {
                check_file_point(root, Path::new(&f.path)).map_err(|w| {
                    refuse("files.path", format!("file-refused: {w}"), "file-delivery")
                })?;
            }
        }
        mounts
            .check_shape()
            .map_err(|e| refuse("volumes", format!("mount-refused: {e}"), "volumes"))?;
        if !mounts.is_empty() && !self.launcher.mounts_job_root_and_volumes() {
            return Err(refuse(
                "launcher",
                format!(
                    "launcher {} mounts no job root or volume",
                    self.launcher.name()
                ),
                "job-root-and-volume-mounts",
            ));
        }
        Ok(mounts)
    }

    /// Detach `inc` from every volume it is attached to. Best effort: a writer that cannot be proven
    /// terminated stays attached, which is the safe side.
    /// Detach every volume `inc` holds. It takes the proof of a confirmed
    /// cleanup, so no attachment is given back while a member may still write.
    fn detach_volumes(
        &self,
        inc: &IncarnationId,
        _cleaned: &recovery::CleanupProof,
        life: &dyn Liveness,
    ) {
        let Some(vols) = &self.cfg.volumes else {
            return;
        };
        self.freeze_disk(inc);
        self.volume_grants
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(inc.as_str());
        for id in vols.ids() {
            if let Some(rec) = vols.get(&id) {
                if rec
                    .attachments
                    .iter()
                    .any(|a| a.incarnation == inc.as_str())
                {
                    let _ = vols.detach(&rec.owner, &id, inc.as_str(), life);
                }
            }
        }
    }

    // ---- credential activation ------------------------------------------------

    fn generation_key(&self, principal: &str, scope: &Scope, g: Generation) -> String {
        format!(
            "{principal}/{}/{}/{}",
            scope.deployment_id,
            scope.service_id,
            g.get()
        )
    }

    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Every declared slot bound, then the generation's attachments frozen. A mode that needs no
    /// receipt passes with nothing to do. A mode that needs one on a daemon with no activation is
    /// refused, never defaulted on.
    fn admit_slots(
        &self,
        ticket: &Ticket,
        env: &Envelope,
        g: Generation,
        spec: &ServiceSpec,
    ) -> Result<(), Refusal> {
        if !activation::requires_receipt(&spec.credentials.mode) {
            return Ok(());
        }
        let Some(a) = &self.activation else {
            return Err(Refusal::new(
                "credentials.mode",
                "no CCSD receipt issuer is enrolled",
                Some(&format!("credentials:{}", spec.credentials.mode)),
            ));
        };
        let key = self.generation_key(&ticket.principal, &env.scope, g);
        if let Some(slot) = a.unbound(&key).first() {
            return Err(Refusal::new(
                "credentials.slots",
                &format!("slot-unbound: {slot}"),
                Some("bind_resource"),
            ));
        }
        a.freeze(&key).map_err(|e| {
            Refusal::new(
                "credentials.slots",
                &format!("the attachments cannot be frozen durably: {e}"),
                Some("bind_resource"),
            )
        })
    }

    /// Record the prepare of a credentialed job: the nonce, the digest and the identities a receipt
    /// must name. On disk before the incarnation is `Prepared`.
    fn record_activation(
        &self,
        env: &Envelope,
        inc: &IncarnationId,
        g: Generation,
        spec: &ServiceSpec,
    ) -> Result<(), Refusal> {
        if !activation::requires_receipt(&spec.credentials.mode) {
            return Ok(());
        }
        let a = self.activation.as_ref().ok_or_else(|| {
            Refusal::new(
                "credentials.mode",
                "no CCSD receipt issuer is enrolled",
                Some(&format!("credentials:{}", spec.credentials.mode)),
            )
        })?;
        let digest = activation::digest_bytes(&crate::journal::spec_digest(spec))
            .ok_or_else(|| Refusal::new("activation", "the spec digest is not a sha256", None))?;
        a.record_prepared(
            inc.as_str(),
            digest,
            env.scope.service_id.as_str(),
            env.scope.deployment_id.as_str(),
            g.get(),
            self.now_ms(),
        )
        .map(|_| ())
        .map_err(|e| {
            Refusal::new(
                "activation",
                &format!("the prepared record cannot be stored: {e}"),
                Some("activation-receipt"),
            )
        })
    }

    /// Check the presented receipt for an incarnation. `None` is a job that needs none.
    fn receipt_gate(
        &self,
        ticket: &Ticket,
        env: &Envelope,
        inc: &IncarnationId,
    ) -> Result<Option<ReceiptGate>, StepError> {
        let refuse = |field: &str, reason: &str, cap: &str| {
            StepError::Refused(Refusal::new(field, reason, Some(cap)))
        };
        let Some(view) = self.journal.incarnation(inc) else {
            return Ok(None);
        };
        let spec = self
            .read_spec(&ticket.principal, env, view.generation)
            .map_err(|e| StepError::Failed {
                reason: format!("the generation spec cannot be read: {e}"),
                lifecycle: None,
            })?;
        if !activation::requires_receipt(&spec.credentials.mode) {
            return Ok(None);
        }
        let a = self.activation.as_ref().ok_or_else(|| {
            refuse(
                "credentials.mode",
                "no CCSD receipt issuer is enrolled",
                &format!("credentials:{}", spec.credentials.mode),
            )
        })?;
        let rec = a.prepared(inc.as_str()).ok_or_else(|| {
            refuse(
                "activation.receipt",
                "no-prepared-record: this daemon holds no activation nonce for the incarnation",
                "activation-receipt",
            )
        })?;
        let receipt = a.presented(inc.as_str()).ok_or_else(|| {
            refuse(
                "activation.receipt",
                "activation-receipt-required: no receipt was presented",
                "activation-receipt",
            )
        })?;
        let want = activation::Expected {
            incarnation_id: rec.incarnation_id,
            nonce: rec.nonce,
            digest: rec.digest,
            service_id: rec.service_id,
            deployment: rec.deployment.clone(),
            generation: rec.generation,
            policy_epoch: rec.policy_epoch,
        };
        #[cfg(debug_assertions)]
        if self.cfg.defeat == Defeat::ReleaseBeforeReceipt {
            return Ok(Some(ReceiptGate {
                receipt,
                want,
                verify_after_release: true,
            }));
        }
        let now = self.now_ms() / 1_000;
        a.verify(&receipt, &want, now)
            .map_err(|f| StepError::Refused(receipt_refusal(f)))?;
        Ok(Some(ReceiptGate {
            receipt,
            want,
            verify_after_release: false,
        }))
    }

    fn consume_receipt(&self, inc: &IncarnationId, g: &ReceiptGate) -> Result<(), Refusal> {
        let a = self.activation.as_ref().ok_or_else(|| {
            Refusal::new(
                "credentials.mode",
                "no CCSD receipt issuer is enrolled",
                None,
            )
        })?;
        match a.consume(&g.want.nonce, inc.as_str()) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(f)) => Err(receipt_refusal(f)),
            Err(e) => Err(Refusal::new(
                "activation.receipt",
                &format!("consumption-not-durable: {e}"),
                Some("activation-receipt"),
            )),
        }
    }

    /// The activation authority, when the operator enrolled one.
    pub fn activation(&self) -> Option<&Arc<Activation>> {
        self.activation.as_ref()
    }

    /// `bind_resource`, in process: attach a registered resource to a declared slot of a created
    /// generation. It is not on the wire: the operation has no wire message number
    /// (`service-seam.md`, "Credential activation, as implemented").
    pub fn bind_resource(
        &self,
        principal: &str,
        scope: &Scope,
        generation: Generation,
        slot: &str,
        resource: &str,
    ) -> Result<(), Refusal> {
        let a = self.activation.as_ref().ok_or_else(|| {
            Refusal::new(
                "op",
                "bind_resource is not served: no CCSD receipt issuer is enrolled",
                Some("op:bind_resource"),
            )
        })?;
        if self
            .journal
            .spec_digest_of(principal, scope, generation)
            .is_none()
        {
            return Err(Refusal::new("generation", "unknown-generation", None));
        }
        let key = self.generation_key(principal, scope, generation);
        match a.bind_resource(&key, slot, resource) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(f)) => Err(Refusal::new(
                "bind_resource",
                f.name(),
                Some("bind_resource"),
            )),
            Err(e) => Err(Refusal::new(
                "bind_resource",
                &format!("the attachment cannot be stored durably: {e}"),
                Some("bind_resource"),
            )),
        }
    }

    /// The prepared record CCSD's lifecycle watcher reads for a credentialed incarnation. The
    /// `attest` frame serves it on the wire (`attest_wire.rs`).
    pub fn prepared_activation(&self, inc: &IncarnationId) -> Option<activation::PreparedRecord> {
        self.activation.as_ref()?.prepared(inc.as_str())
    }

    /// Hand the daemon a receipt for the next `activate` of this incarnation. Nothing is verified
    /// or consumed here: `activate` does both, before the barrier is released.
    pub fn present_receipt(
        &self,
        inc: &IncarnationId,
        receipt: activation::ActivationReceipt,
    ) -> Result<(), Refusal> {
        let a = self.activation.as_ref().ok_or_else(|| {
            Refusal::new(
                "activation.receipt",
                "no CCSD receipt issuer is enrolled",
                Some("activation-receipt"),
            )
        })?;
        if a.prepared(inc.as_str()).is_none() {
            return Err(Refusal::new(
                "activation.receipt",
                "no-prepared-record",
                Some("activation-receipt"),
            ));
        }
        a.present(inc.as_str(), receipt);
        Ok(())
    }

    /// Hand the daemon a receipt and a release environment for the next `activate` of this
    /// incarnation: the lower-security environment opt-in of runtime chapter 7 (owner decision,
    /// 6 November 2026, `ccsd-env-delivery-opt-in`). CCSD decided the variables under its policy,
    /// which must name the opt-in per rule. This daemon only carries them to the one incarnation they
    /// are bound to: the environment must name the incarnation and nonce of this daemon's prepared
    /// record, and so must the receipt. A launcher that cannot hand variables over at the release is
    /// refused here, before anything is held. Nothing is verified or consumed here, and nothing is
    /// set: `activate` verifies and consumes the receipt, then sets the variables in the same write
    /// that releases the barrier, and never before.
    pub fn present_receipt_with_env(
        &self,
        inc: &IncarnationId,
        receipt: activation::ActivationReceipt,
        env: activation::ReleaseEnv,
    ) -> Result<(), Refusal> {
        let refuse = |reason: &str| {
            Refusal::new("activation.release_env", reason, Some("activation-receipt"))
        };
        let a = self.activation.as_ref().ok_or_else(|| {
            Refusal::new(
                "activation.receipt",
                "no CCSD receipt issuer is enrolled",
                Some("activation-receipt"),
            )
        })?;
        let rec = a.prepared(inc.as_str()).ok_or_else(|| {
            Refusal::new(
                "activation.receipt",
                "no-prepared-record",
                Some("activation-receipt"),
            )
        })?;
        if !self.launcher.delivers_release_env() {
            return Err(refuse(&format!(
                "release-env-unsupported: launcher {} cannot set variables at the release",
                self.launcher.name()
            )));
        }
        if env.is_empty() {
            return Err(refuse("release-env-empty"));
        }
        if env.incarnation_id != rec.incarnation_id
            || env.nonce != rec.nonce
            || receipt.body.incarnation_id != rec.incarnation_id
            || receipt.body.nonce != rec.nonce
        {
            return Err(refuse("release-env-wrong-incarnation"));
        }
        a.present(inc.as_str(), receipt);
        a.present_env(inc.as_str(), env);
        Ok(())
    }

    /// Abandon every credentialed job still held at its barrier after the operator's prepare
    /// bound. Its process is killed through its cgroup, its charges are returned, and the
    /// incarnation fails. A consumed receipt stays consumed. Returns what it abandoned.
    pub fn reap_abandoned(&self, now_ms: u64) -> Vec<IncarnationId> {
        let Some(a) = &self.activation else {
            return Vec::new();
        };
        let ttl = a.config().prepare_ttl_ms;
        let mut out = Vec::new();
        for rec in a.prepared_all() {
            let Ok(inc) = IncarnationId::parse(&rec.incarnation) else {
                continue;
            };
            let held = self
                .journal
                .incarnation(&inc)
                .is_some_and(|v| v.lifecycle == Lifecycle::Prepared);
            if !held || now_ms < rec.prepared_at_ms.saturating_add(ttl) {
                continue;
            }
            self.abandon_prepared(&inc);
            if self
                .journal
                .transition(
                    &inc,
                    Lifecycle::Failed,
                    None,
                    Some("no verified activation receipt before the preparation bound".into()),
                )
                .is_err()
            {
                self.retry_refused_write();
            }
            a.forget(inc.as_str());
            out.push(inc);
        }
        out
    }

    /// Consumed receipts whose incarnation did not reach `Running`: the activation outcome is
    /// unknown, or the release never happened. They are retained for the operator to reconcile and
    /// are never retried by this daemon.
    pub fn unresolved_activations(&self) -> Vec<(IncarnationId, Lifecycle)> {
        let Some(a) = &self.activation else {
            return Vec::new();
        };
        a.consumed_all()
            .into_values()
            .filter_map(|i| IncarnationId::parse(&i).ok())
            .filter_map(|i| {
                let l = self.journal.incarnation(&i)?.lifecycle;
                matches!(
                    l,
                    Lifecycle::Prepared | Lifecycle::Activating | Lifecycle::Uncertain
                )
                .then_some((i, l))
            })
            .collect()
    }

    /// Give back the pins and the exporter of a finished or abandoned incarnation.
    fn release_held(&self, inc: &IncarnationId) {
        if let Some(images) = &self.cfg.images {
            images.release(inc.as_str());
        }
        let t = self
            .telemetry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(inc.as_str());
        if let Some(t) = t {
            t.lifecycle(runtime_telemetry::Lifecycle::Stopped(
                runtime_telemetry::StopCause::Requested,
            ));
            let _ = t.shutdown(Duration::from_millis(500));
        }
    }

    fn close_barrier(&self, inc: &IncarnationId) {
        if let Some(job) = self
            .jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_mut(inc.as_str())
        {
            if let Some(b) = job.barrier.take() {
                b.abort();
            }
        }
    }

    fn reap(&self, inc: &IncarnationId) {
        let reap = self
            .jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_mut(inc.as_str())
            .and_then(|j| j.reap.take());
        if let Some(f) = reap {
            f();
        }
    }

    // ---- the immutable generation spec --------------------------------------

    /// Where a daemon before `fastenv-native-server-replace` stored a
    /// generation's spec: keyed by the generation, written after allocation.
    /// Read only, so a journal those daemons wrote keeps its specs.
    fn legacy_spec_path(&self, principal: &str, env: &Envelope, g: Generation) -> PathBuf {
        self.legacy_spec_path_of(principal, &env.scope, g)
    }

    fn legacy_spec_path_of(&self, principal: &str, scope: &Scope, g: Generation) -> PathBuf {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(principal.as_bytes());
        h.update([0]);
        h.update(scope.deployment_id.as_str().as_bytes());
        h.update([0]);
        h.update(scope.service_id.as_str().as_bytes());
        h.update([0]);
        h.update(g.get().to_le_bytes());
        self.cfg
            .dir
            .join("specs")
            .join(format!("{}.json", hex::encode(h.finalize())))
    }

    /// Where a spec is stored: keyed by the scope and the spec's own digest, so
    /// it can be written before its generation is allocated and is the same
    /// bytes whatever generation comes to name it.
    fn spec_path(&self, principal: &str, env: &Envelope, digest: &str) -> PathBuf {
        self.spec_path_of(principal, &env.scope, digest)
    }

    fn spec_path_of(&self, principal: &str, scope: &Scope, digest: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(b"spec-by-digest");
        h.update([0]);
        h.update(principal.as_bytes());
        h.update([0]);
        h.update(scope.deployment_id.as_str().as_bytes());
        h.update([0]);
        h.update(scope.service_id.as_str().as_bytes());
        h.update([0]);
        h.update(digest.as_bytes());
        self.cfg
            .dir
            .join("specs")
            .join(format!("{}.json", hex::encode(h.finalize())))
    }

    /// The directory a service's delivered file bytes live in, `<state>/secret-files/<scope hash>`.
    /// The journaled spec holds a digest of each file, never its bytes; the bytes are here so a
    /// restart, a replace or a watchdog recovery can deliver them with no client present. The
    /// directory is `0700`, each file `0600`, and the directory goes when the service's last
    /// incarnation is removed (`do_remove`).
    fn file_store_dir(&self, principal: &str, scope: &Scope) -> PathBuf {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(b"secret-files");
        h.update([0]);
        h.update(principal.as_bytes());
        h.update([0]);
        h.update(scope.deployment_id.as_str().as_bytes());
        h.update([0]);
        h.update(scope.service_id.as_str().as_bytes());
        self.cfg
            .dir
            .join("secret-files")
            .join(hex::encode(h.finalize()))
    }

    fn write_spec(&self, principal: &str, env: &Envelope, spec: &ServiceSpec) -> io::Result<()> {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let path = self.spec_path(principal, env, &crate::journal::spec_digest(spec));
        // The journaled spec keeps a digest in place of each file's bytes. The bytes go to the
        // file store first, so a spec file never names bytes that are not stored.
        let mut value = serde_json::to_value(spec).map_err(io::Error::other)?;
        #[cfg(debug_assertions)]
        let digests_only = self.cfg.defeat != Defeat::JournalKeepsFileBytes;
        #[cfg(not(debug_assertions))]
        let digests_only = true;
        if !spec.files.is_empty() && digests_only {
            let store = self.file_store_dir(principal, &env.scope);
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&store)?;
            let entries = value
                .get_mut("files")
                .and_then(Value::as_array_mut)
                .ok_or_else(|| io::Error::other("the spec's files are not a list"))?;
            for (entry, f) in entries.iter_mut().zip(&spec.files) {
                let name = hex::encode(Sha256::digest(f.content.as_bytes()));
                let blob = store.join(&name);
                if !blob.exists() {
                    let tmp = store.join(format!("{name}.{}.tmp", env.request));
                    {
                        let mut file = std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(0o600)
                            .open(&tmp)?;
                        file.write_all(f.content.as_bytes())?;
                        file.sync_all()?;
                    }
                    std::fs::rename(&tmp, &blob)?;
                }
                let obj = entry
                    .as_object_mut()
                    .ok_or_else(|| io::Error::other("a spec file entry is not an object"))?;
                obj.remove("content");
                obj.insert("content_sha256".into(), Value::String(name));
            }
            if let Ok(d) = std::fs::File::open(&store) {
                let _ = d.sync_all();
            }
        }
        // Two requests may store the same spec at once: each writes its own
        // temporary file, and the rename leaves the same bytes either way.
        let tmp = path.with_extension(format!("{}.tmp", env.request));
        let bytes = serde_json::to_vec(&value).map_err(io::Error::other)?;
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &path)?;
        if let Some(dir) = path.parent() {
            let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
        }
        Ok(())
    }

    /// Put each file's bytes back from the file store. A spec stored before this change holds
    /// `content` and has no digest to resolve. A missing blob refuses by name.
    fn restore_file_bytes(
        &self,
        principal: &str,
        env: &Envelope,
        value: &mut Value,
    ) -> io::Result<()> {
        let Some(entries) = value.get_mut("files").and_then(Value::as_array_mut) else {
            return Ok(());
        };
        let store = self.file_store_dir(principal, &env.scope);
        for entry in entries {
            let Some(obj) = entry.as_object_mut() else {
                continue;
            };
            let Some(name) = obj.remove("content_sha256") else {
                continue;
            };
            let name = name.as_str().unwrap_or_default().to_owned();
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(io::Error::other("a spec file digest is not a digest"));
            }
            let bytes = std::fs::read(store.join(&name)).map_err(|e| {
                io::Error::other(format!(
                    "delivered file {name} is not in the file store ({e}): the service must be created again by a client that holds it"
                ))
            })?;
            let content = String::from_utf8(bytes).map_err(io::Error::other)?;
            obj.insert("content".into(), Value::String(content));
        }
        Ok(())
    }

    /// Remove a service's stored file bytes once none of its incarnations is left to remove.
    fn drop_file_store_if_last(&self, principal: &str, scope: &Scope, removing: &IncarnationId) {
        let others = self.journal.all_incarnations().into_iter().any(|i| {
            i.principal == principal
                && &i.scope == scope
                && &i.id != removing
                && i.lifecycle != Lifecycle::Removed
        });
        if !others {
            let _ = std::fs::remove_dir_all(self.file_store_dir(principal, scope));
        }
    }

    fn read_spec(&self, principal: &str, env: &Envelope, g: Generation) -> io::Result<ServiceSpec> {
        let bytes = match self.journal.spec_digest_of(principal, &env.scope, g) {
            Some(d) => match std::fs::read(self.spec_path(principal, env, &d)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    std::fs::read(self.legacy_spec_path(principal, env, g))?
                }
                other => other?,
            },
            None => std::fs::read(self.legacy_spec_path(principal, env, g))?,
        };
        let mut value: Value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        self.restore_file_bytes(principal, env, &mut value)?;
        let spec: ServiceSpec = serde_json::from_value(value).map_err(io::Error::other)?;
        // The spec that comes back must be the one the generation was
        // allocated for, or the journal and the store disagree and nothing runs.
        match self.journal.spec_digest_of(principal, &env.scope, g) {
            Some(d) if d == crate::journal::spec_digest(&spec) => Ok(spec),
            other => Err(io::Error::other(format!(
                "the stored spec digests to {}, and the journal holds {other:?}",
                crate::journal::spec_digest(&spec)
            ))),
        }
    }
}

/// A presented receipt and what it must say, once checked.
/// `target` must name a real directory under `root`, reached without a symlink, so a bind
/// cannot be steered outside the tree and the tree is never written to make a mount point.
/// The environment and files a launch hands the job: the spec's `env`, the incarnation under the name
/// the spec chose in `incarnation_env`, and the spec's `files` with the default mode `0400`.
/// `admit_delivery` already refused anything here the launcher cannot deliver.
fn job_delivery(
    inc: &IncarnationId,
    spec: &ServiceSpec,
    launch_env: Option<&BTreeMap<String, String>>,
) -> JobDelivery {
    let mut env: Vec<(String, String)> = spec
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(name) = &spec.incarnation_env {
        env.push((name.clone(), inc.to_string()));
    }
    // The launch environment is the caller's per-incarnation values. It never replaces a name the spec or the
    // provider already set: a clash is refused at `create`/`prepare` admission below, so a name here is new.
    if let Some(l) = launch_env {
        env.extend(l.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    JobDelivery {
        user: spec.image_user.map(|u| (u.uid, u.gid)),
        env,
        files: spec
            .files
            .iter()
            .map(|f| DeliveredFile {
                path: PathBuf::from(&f.path),
                content: f.content.clone().into_bytes(),
                mode: f.mode.unwrap_or(DEFAULT_FILE_MODE),
            })
            .collect(),
    }
}

/// Refuse, by field and before any side effect, an exec this server cannot run as asked: an empty
/// argv, an argument with a NUL byte, or any limit. An exec runs inside its incarnation's cgroup and
/// is bound by the incarnation's own limits; a limit of its own would not be enforced, so it is
/// refused naming `exec-limits` rather than accepted and dropped.
fn admit_exec(command: &[String], limits: &crate::backend::Limits) -> Result<(), Refusal> {
    if command.first().is_none_or(String::is_empty) || command.iter().any(|a| a.contains('\0')) {
        return Err(Refusal::new(
            "command",
            "an exec needs an argv that names a program and holds no NUL byte",
            None,
        ));
    }
    if command.len() > 256 || command.iter().map(String::len).sum::<usize>() > 64 * 1024 {
        return Err(Refusal::new(
            "command",
            "an exec argv is at most 256 arguments and 64 KiB",
            None,
        ));
    }
    if *limits != crate::backend::Limits::default() {
        return Err(Refusal::new(
            "limits",
            "an exec is bound by its incarnation's limits; a limit of its own is not enforced, so it is not accepted",
            Some("exec-limits"),
        ));
    }
    Ok(())
}

/// The mode a delivered file has when the spec names none: readable by the job's own user only.
pub const DEFAULT_FILE_MODE: u32 = 0o400;

/// The top-level directories a delivered file may not name. The launcher mounts `/proc`, `/dev` and
/// `/tmp` after the files, which would hide a file there, and `/sys` is never the job's.
const FILE_PATH_RESERVED: [&str; 4] = ["proc", "sys", "dev", "tmp"];

/// A `datagram_ingress` endpoint needs a relay agent that serves the class, which a launcher says by
/// listing `relay-datagram-ingress`. Any other name passes: the shared admission rule judges it.
fn admit_ingress_class(
    table: Option<&relay::Declarations>,
    name: &str,
    launcher: &dyn HoldLauncher,
) -> Result<(), Refusal> {
    let class = table.and_then(|t| t.get(name)).map(|d| d.class);
    if class == Some(relay::Class::DatagramIngress) && !launcher.serves_datagram_ingress() {
        return Err(Refusal::new(
            "network.ingress",
            &format!(
                "endpoint {name:?} is unsupported: it is a datagram_ingress endpoint and launcher {} \
                 does not list relay-datagram-ingress",
                launcher.name()
            ),
            Some("relay-datagram-ingress"),
        ));
    }
    Ok(())
}

/// Refuse, by field and before any side effect, an `env` or `files` this daemon's launcher cannot
/// deliver, and an entry no launcher could deliver as asked. `incarnation_env` is refused by
/// `Capabilities::admit`, which declares it only where the launcher delivers the environment.
fn admit_delivery(spec: &ServiceSpec, launcher: &dyn HoldLauncher) -> Result<(), Refusal> {
    if !spec.env.is_empty() && !launcher.delivers_env() {
        return Err(Refusal::new(
            "env",
            &format!(
                "launcher {} delivers no job environment, so env cannot reach the job",
                launcher.name()
            ),
            Some("env-delivery"),
        ));
    }
    for (k, v) in &spec.env {
        if k.is_empty() || k.contains(['=', '\0']) || v.contains('\0') {
            return Err(Refusal::new(
                "env",
                &format!(
                    "environment entry {k:?} cannot be delivered: a name is non-empty with no '=' \
                     or NUL, and a value holds no NUL"
                ),
                None,
            ));
        }
    }
    if !spec.files.is_empty() && !launcher.delivers_files() {
        return Err(Refusal::new(
            "files",
            &format!(
                "launcher {} delivers no job file, so files cannot reach the job",
                launcher.name()
            ),
            Some("file-delivery"),
        ));
    }
    let mut seen: Vec<&Path> = Vec::new();
    for f in &spec.files {
        let path = Path::new(&f.path);
        let bad = |why: &str| {
            Refusal::new(
                "files.path",
                &format!("file {:?} cannot be delivered: {why}", f.path),
                None,
            )
        };
        if !file_path_is_clean(&f.path) {
            return Err(bad(
                "a file path is absolute, below the root, with no '.', '..', empty part or NUL",
            ));
        }
        let top = f.path[1..].split('/').next().unwrap_or("");
        if FILE_PATH_RESERVED.contains(&top) {
            return Err(bad(
                "proc, sys, dev and tmp at the root are the launcher's own mounts",
            ));
        }
        if seen.contains(&path) {
            return Err(bad("it is named twice"));
        }
        seen.push(path);
        for v in &spec.volumes {
            let vp = Path::new(&v.path);
            if path.starts_with(vp) || vp.starts_with(path) {
                return Err(bad(&format!(
                    "it overlaps the volume mounted at {}",
                    v.path
                )));
            }
        }
        if let Some(mode) = f.mode {
            if mode & !0o777 != 0 {
                return Err(Refusal::new(
                    "files.mode",
                    &format!(
                        "file {:?} asks for mode {mode:o}: only permission bits, at most 0777, \
                         are delivered",
                        f.path
                    ),
                    None,
                ));
            }
        }
    }
    Ok(())
}

/// Absolute, below the root, with only plain parts: no `.`, `..`, empty part, NUL, or trailing `/`.
fn file_path_is_clean(p: &str) -> bool {
    p.len() > 1
        && p.len() <= 4096
        && p.starts_with('/')
        && !p.contains('\0')
        && p[1..]
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

/// A delivered file's path in a pinned tree: every parent a plain directory of the tree and the last
/// part a plain file of it. Nothing is created.
fn check_file_point(root: &Path, target: &Path) -> Result<(), String> {
    use std::path::Component;
    let parts: Vec<_> = target.components().collect();
    let mut at = root.to_path_buf();
    for (i, c) in parts.iter().enumerate() {
        match c {
            Component::RootDir => {}
            Component::Normal(n) => {
                at.push(n);
                let last = i + 1 == parts.len();
                let md = std::fs::symlink_metadata(&at).map_err(|_| {
                    format!(
                        "{} is not in the image, and a pinned tree is never written",
                        target.display()
                    )
                })?;
                let plain = if last { md.is_file() } else { md.is_dir() };
                if md.file_type().is_symlink() || !plain {
                    return Err(format!(
                        "{} is not a plain {} of the image",
                        target.display(),
                        if last { "file" } else { "directory path" }
                    ));
                }
            }
            _ => return Err(format!("the file path {} is not clean", target.display())),
        }
    }
    Ok(())
}

/// Hold a server that declares a hard disk bound to it: every place `mounts` lets the job write has a proven
/// limit, and together they fit the job's own disk limit. Memory-backed places count as memory.
fn admit_hard_disk(
    pool: &crate::quota::projects::ProjectPool,
    spec: &ServiceSpec,
    mounts: &JobMounts,
) -> Result<(), Refusal> {
    let refuse = |field: &str, why: String| {
        Refusal::new(
            field,
            &format!("disk-not-bounded: {why}"),
            Some("hard-disk-bound"),
        )
    };
    if mounts.root.is_none() {
        return Err(refuse(
            "image",
            "a job with no admitted image writes the shared workspace".to_owned(),
        ));
    }
    let mut total = 0u64;
    for b in mounts.binds.iter().filter(|b| !b.read_only) {
        let bytes = pool
            .bound_of(&b.source)
            .map_err(|e| refuse("volumes", format!("{}: {e}", b.target.display())))?;
        total = total.saturating_add(bytes);
    }
    match spec.limits.disk_bytes {
        Some(limit) if total <= limit => Ok(()),
        Some(limit) => Err(refuse(
            "limits.disk_bytes",
            format!(
                "the job's writable volumes hold up to {total} bytes, over its limit of {limit}"
            ),
        )),
        None => Err(refuse(
            "limits.disk_bytes",
            "the job states no limit".to_owned(),
        )),
    }
}

fn check_mount_point(root: &Path, target: &Path) -> Result<(), String> {
    use std::path::Component;
    let mut at = root.to_path_buf();
    for c in target.components() {
        match c {
            Component::RootDir => {}
            Component::Normal(n) => {
                at.push(n);
                let md = std::fs::symlink_metadata(&at).map_err(|_| {
                    format!("the mount point {} is not in the image", target.display())
                })?;
                if md.file_type().is_symlink() || !md.is_dir() {
                    return Err(format!(
                        "the mount point {} is not a plain directory of the image",
                        target.display()
                    ));
                }
            }
            _ => return Err(format!("the mount path {} is not clean", target.display())),
        }
    }
    Ok(())
}

struct ReceiptGate {
    receipt: activation::ActivationReceipt,
    want: activation::Expected,
    /// Set only by `Defeat::ReleaseBeforeReceipt`: the check runs after the release.
    verify_after_release: bool,
}

fn receipt_refusal(f: activation::ReceiptFault) -> Refusal {
    Refusal::new("activation.receipt", f.name(), Some("activation-receipt"))
}

/// What one operation's effect produced.
struct Step {
    result: Value,
    lifecycle: Option<(IncarnationId, Lifecycle, Option<ExitView>)>,
    /// The reason recorded with the incarnation's move.
    note: Option<String>,
}

/// The `stop` pause of a test ([`Config::stop_pause`]).
#[cfg(debug_assertions)]
fn pause_at(dir: &std::path::Path) {
    if std::fs::write(dir.join("paused"), b"1").is_err() {
        return;
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !dir.join("resume").exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Why one operation's effect did not produce a result.
enum StepError {
    /// Refused by field. The operation is recorded as failed.
    Refused(Refusal),
    /// Refused by field after an incarnation was allocated. The operation is
    /// recorded as failed with the refusal, and the incarnation moves with it,
    /// so a refusal never leaves a live incarnation nothing can use.
    RefusedWithLifecycle {
        refusal: Refusal,
        lifecycle: (IncarnationId, Lifecycle, Option<ExitView>),
    },
    Failed {
        reason: String,
        lifecycle: Option<(IncarnationId, Lifecycle, Option<ExitView>)>,
    },
    /// The effect may or may not have happened. Never retried, never success.
    Unknown(String),
}

/// Kill a relay agent the launcher started outside the job's own PID
/// namespace, through the pidfd the launcher opened while the agent was its
/// unreaped child. The signal reaches that process only, never a PID the
/// number was reused for. On the fastenv-ns path there is none to kill: the
/// agent is a child of the job's PID 1 and the kernel reaps it with the
/// namespace.
fn kill_relay_agent(agent: &Option<OwnedFd>) {
    let Some(fd) = agent else {
        return;
    };
    // SAFETY: a pidfd this value owns; no siginfo, no flags. ESRCH means the
    // agent already ended, and the pidfd cannot name anything else.
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        );
    }
    // Wait, bounded, for the pidfd to read exited, then reap it if it is this
    // process's child. The agent sets PDEATHSIG, so this is a cleanup and not
    // the only thing that ends it.
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd; then waitid on the same pidfd, which reaps only
    // the process it names and fails with ECHILD for one that is not a child.
    unsafe {
        libc::poll(&mut p, 1, 1000);
        let mut info: libc::siginfo_t = std::mem::zeroed();
        libc::waitid(
            libc::P_PIDFD,
            fd.as_raw_fd() as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG,
        );
    }
}

/// The same mutation under a request ID nobody has seen. Only the defeat run
/// in `mutate` calls it: it is what "no durable request verification" means.
#[cfg(debug_assertions)]
fn rerequested(env: &Envelope) -> Option<Envelope> {
    let mut next = env.clone();
    next.request = crate::backend::RequestId::parse(&crate::journal::fresh_uuid().ok()?).ok()?;
    Some(next)
}

/// The wall clock a spec asks for, in seconds, or `None` when it is not a timed
/// job. Zero is a service, not an unbounded deadline (`backend::Limits`).
fn deadline_secs(spec: &ServiceSpec) -> Option<u64> {
    spec.limits.wall_clock_secs.filter(|s| *s > 0)
}

/// Decide one previously admitted deadline at restart, before the first reply.
///
/// A deadline whose incarnation the journal no longer holds live is released. A
/// deadline the watchdog that is live now acknowledges again stays enforced. A
/// deadline nobody will acknowledge terminates its job: the alternative is a
/// timed job running on a bound no process holds, which is the silence this
/// feature exists to prevent.
#[allow(clippy::too_many_arguments)]
fn reconcile_deadline(
    journal: &Arc<Journal>,
    probe: &(dyn ProcessProbe + Send + Sync),
    ledger: &Arc<Ledger>,
    deadlines: &Arc<watchdog::Enroller>,
    cfg: &Config,
    live: &std::collections::BTreeSet<String>,
    enrollment: &watchdog::Enrollment,
    view: &mut RecoveryView,
) {
    let inc = enrollment.incarnation.clone();
    if !live.contains(inc.as_str()) {
        let _ = deadlines.release(&inc);
        view.deadlines_released.push(inc);
        return;
    }
    let supervised = match deadlines.supervision().live_epoch() {
        Some(epoch) => deadlines
            .await_acknowledgment(&inc, epoch, Duration::from_millis(cfg.deadline_ack_wait_ms))
            .is_ok(),
        None => false,
    };
    if supervised {
        view.deadlines_supervised.push(inc);
        return;
    }
    // Job policy: terminate. Members go by cgroup, by name, never by a PID read
    // from a file, so nothing outside this incarnation's own cgroup is touched.
    let name = cgroup_name(&inc);
    let note = "the timed job's deadline had no live watchdog at restart; terminated by job policy";
    let current = journal.incarnation(&inc).map(|v| v.lifecycle);
    let proof = match recovery::confirm_cleanup(probe, &name) {
        recovery::Cleanup::Confirmed(proof) => proof,
        recovery::Cleanup::Pending(why) => {
            // Not terminated until the cgroup reads empty. The charge stays, the
            // enrollment stays, and the incarnation is held unresolved.
            if let Some(l) = current {
                if l != Lifecycle::Uncertain
                    && crate::journal::can_transition(l, Lifecycle::Uncertain)
                {
                    let _ = journal.transition(&inc, Lifecycle::Uncertain, None, Some(why.clone()));
                }
            }
            view.deadlines_unknown.push(format!("{inc}: {why}"));
            return;
        }
    };
    let _ = ledger.release(inc.as_str(), &proof);
    let moved = match current {
        Some(l) if crate::journal::can_transition(l, Lifecycle::Exited) => journal.transition(
            &inc,
            Lifecycle::Exited,
            Some(ExitView::Signal(libc::SIGKILL)),
            Some(note.to_owned()),
        ),
        // `Created` and `Preparing` have no exit the daemon can speak for.
        _ => journal.transition(&inc, Lifecycle::Failed, None, Some(note.to_owned())),
    };
    match moved {
        Ok(()) => {
            let _ = deadlines.release(&inc);
            view.deadlines_terminated_unsupervised.push(inc);
        }
        // The termination happened and the journal would not record it. That is
        // an unknown deadline, never a met one.
        Err(e) => view
            .deadlines_unknown
            .push(format!("{inc}: the termination is not durable: {e}")),
    }
}

fn journal_step_error(e: JournalError) -> StepError {
    match e.refusal() {
        Some(r) => StepError::Refused(r),
        None => StepError::Failed {
            reason: e.to_string(),
            lifecycle: None,
        },
    }
}

fn write_line(w: &mut impl Write, v: &Value) -> io::Result<()> {
    let mut out = serde_json::to_string(v).map_err(io::Error::other)?;
    out.push('\n');
    w.write_all(out.as_bytes())
}

/// What the daemon knows, as `agent_wire` reads it: the relay table, the journal, the cgroup tree and the log
/// pipeline's redacted public stream.
struct ServerAgentSource<'a> {
    journal: &'a Journal,
    cgroup_root: &'a std::path::Path,
    relay: Option<&'a relay::Declarations>,
    logs: Option<&'a Pipeline>,
}

impl crate::agent_wire::AgentSource for ServerAgentSource<'_> {
    fn endpoint(&self, name: &str) -> Option<(String, Vec<String>)> {
        let d = self.relay?.get(name)?;
        let hosts = match &d.to {
            relay::Target::Connect { hosts, .. } => hosts.clone(),
            _ => vec![],
        };
        Some((d.class.name().to_owned(), hosts))
    }

    fn incarnation(
        &self,
        principal: &str,
        scope: &crate::backend::Scope,
    ) -> Option<(crate::backend::IncarnationId, crate::backend::Lifecycle)> {
        self.journal
            .all_incarnations()
            .into_iter()
            .filter(|v| v.principal == principal && &v.scope == scope)
            .max_by_key(|v| v.generation)
            .map(|v| (v.id, v.lifecycle))
    }

    fn output(
        &self,
        inc: &crate::backend::IncarnationId,
    ) -> Result<Option<crate::agent_wire::CapturedOutput>, String> {
        let Some(pipeline) = self.logs else {
            return Ok(None);
        };
        let Some(start) = pipeline.public_start(inc) else {
            return Ok(None);
        };
        // Publication runs only for an open log stream. Without it a finished job's output sits unpublished in
        // the spool and `read_public` reports an empty stream as ended. Publish to the cut first, until it stops
        // moving, so the frame answers what the job printed and never a silently short reply.
        loop {
            let published = pipeline.publish(inc).map_err(|e| e.to_string())?;
            if published.through_raw <= published.from_raw {
                break;
            }
        }
        let mut cursor = start;
        let mut bytes = Vec::new();
        loop {
            let batch = pipeline
                .read_public(&cursor, 64 << 10)
                .map_err(|e| e.to_string())?;
            bytes.extend_from_slice(batch.text.as_bytes());
            let ended = batch.end_of_stream;
            let advanced = batch.through != cursor.position;
            cursor.position = batch.through;
            if ended || !advanced || bytes.len() > crate::agent_wire::MAX_OUTPUT_BYTES {
                return Ok(Some(crate::agent_wire::CapturedOutput {
                    bytes,
                    complete: ended,
                    gaps: !pipeline.gaps(inc).is_empty(),
                }));
            }
        }
    }

    fn descendants(
        &self,
        inc: &crate::backend::IncarnationId,
        lifecycle: crate::backend::Lifecycle,
    ) -> Result<Vec<u32>, String> {
        crate::agent_wire::inventory_of_dir(
            &self.cgroup_root.join(crate::journal::cgroup_name(inc)),
            lifecycle,
            crate::agent_wire::AgentDefeat::None,
        )
    }
}

fn refusal_reply(r: &Refusal) -> Value {
    json!({"ok": false, "error": {"kind": "refused", "message": r.to_string(), "refusal": r}})
}

fn error_reply(e: &crate::backend::BackendError) -> Value {
    use crate::backend::BackendError;
    match e {
        BackendError::Refused(r) => refusal_reply(r),
        other => json!({"ok": false, "error": {
            "kind": "bad_request",
            "message": other.to_string(),
        }}),
    }
}

fn journal_error_reply(e: &JournalError) -> Value {
    match e.refusal() {
        Some(r) => refusal_reply(&r),
        None => json!({"ok": false, "error": {"kind": "failed", "message": e.to_string()}}),
    }
}

// ---- the fixture host -------------------------------------------------------

/// A fixture of the parts of a host the server needs and an ordinary uid
/// cannot have: cgroup v2 delegation.
///
/// It is not a launch path and makes no containment claim. The journal, the
/// admission ledger, the grant, the socket, the barrier, the launcher and every
/// process are real; only cgroup *membership* is simulated. The fixture keeps a
/// file per placed PID under its own directory, and reports that path in place
/// of what `/proc/<pid>/cgroup` says, so the identity the journal records and
/// the identity recovery proves are the fixture's, not the kernel's. Start
/// times, pidfds, signals and kills are the kernel's throughout.
///
/// Grant-tier proof is the same server against [`recovery::LinuxProbe`] and a
/// delegated cgroup subtree (`crates/fastenv/tests/grant_host.rs`).
pub mod fixture {
    use super::*;
    use crate::recovery::{Observed, Pin};

    /// The fixture's record of the host: which PID it placed in which
    /// `inc-<id>`, and which PID it was told to report as another process.
    #[derive(Clone)]
    struct Lens {
        root: PathBuf,
        placed: PathBuf,
        foreign: PathBuf,
        /// A file whose content names the cleanup fault in force, if any.
        fault: PathBuf,
        reported: String,
    }

    impl Lens {
        /// The `inc-<id>` the fixture placed `pid` in, if any. The daemon writes
        /// the PID into `<cgroup>/inc-<id>/cgroup.procs`, which on this host is
        /// an ordinary file, so the fixture reads those files back. A placement
        /// is also kept beside the tree, so a restarted daemon sees the same
        /// host it left.
        fn placement(&self, pid: u32) -> Option<String> {
            if let Ok(dir) = std::fs::read_dir(&self.root) {
                for e in dir.filter_map(Result::ok) {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if !name.starts_with("inc-") {
                        continue;
                    }
                    let procs =
                        std::fs::read_to_string(e.path().join("cgroup.procs")).unwrap_or_default();
                    if procs.split_whitespace().any(|p| p == pid.to_string()) {
                        let _ = std::fs::write(self.placed.join(pid.to_string()), &name);
                        return Some(name);
                    }
                }
            }
            let kept = std::fs::read_to_string(self.placed.join(pid.to_string())).ok()?;
            Some(kept.trim().to_owned())
        }

        fn is_foreign(&self, pid: u32) -> bool {
            self.foreign.join(pid.to_string()).exists()
        }

        fn fault(&self) -> Option<CleanupFault> {
            match std::fs::read_to_string(&self.fault).ok()?.trim() {
                "fail-kill" => Some(CleanupFault::FailKill),
                "keep-members" => Some(CleanupFault::KeepMembers),
                _ => None,
            }
        }

        /// What the fixture says the host reports for `pid`.
        fn skew(&self, pid: u32, o: Option<Observed>) -> Option<Observed> {
            let mut o = o?;
            if self.is_foreign(pid) {
                // A reused PID: the process is live, and it is not the one any
                // identity names. Both the start time and the cgroup differ.
                o.start_time = o.start_time.wrapping_add(1);
                o.cgroup = format!("{}/not-this-daemons", self.reported);
                return Some(o);
            }
            if let Some(name) = self.placement(pid) {
                o.cgroup = format!("{}/{name}", self.reported);
            }
            Some(o)
        }
    }

    /// Tell the fixture host laid out under `dir` to report `pid` as another
    /// process from now on: a different start time, and no membership of any
    /// `inc-<id>`. That is what a reused PID looks like to the daemon. The real
    /// process is untouched, so a test can show the daemon never signals it.
    /// A test calls this while the daemon runs, so the daemon's next
    /// observation is the changed one.
    pub fn report_as_reused(dir: &Path, pid: u32) -> io::Result<()> {
        let foreign = dir.join("foreign");
        std::fs::create_dir_all(&foreign)?;
        std::fs::write(foreign.join(pid.to_string()), b"1")
    }

    /// A cleanup the fixture host refuses, so a test can show what the daemon
    /// keeps when the cgroup is not proven empty.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum CleanupFault {
        /// `kill_cgroup` returns an error and signals nothing.
        FailKill,
        /// `kill_cgroup` succeeds and signals nothing, and every PID placed in a
        /// cgroup stays listed as a member, alive or not.
        KeepMembers,
    }

    impl CleanupFault {
        pub fn name(self) -> &'static str {
            match self {
                CleanupFault::FailKill => "fail-kill",
                CleanupFault::KeepMembers => "keep-members",
            }
        }
    }

    /// Set (or, with `None`, clear) the cleanup fault of the fixture host laid
    /// out under `dir`. A test calls it while the daemon runs, so the daemon's
    /// next kill sees the change.
    pub fn set_cleanup_fault(dir: &Path, fault: Option<CleanupFault>) -> io::Result<()> {
        let path = dir.join("cleanup-fault");
        match fault {
            Some(f) => std::fs::write(path, f.name()),
            None => match std::fs::remove_file(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    }

    /// A fixture cgroup tree: a directory that answers `cgroup.controllers`,
    /// plus a record of which PID was placed in which `inc-<id>`.
    pub struct Host {
        lens: Lens,
    }

    impl Host {
        /// Lay out a fixture cgroup root under `dir` with `cpu`, `memory` and
        /// `pids` "delegated", and an empty placement record.
        pub fn new(dir: &Path) -> io::Result<Host> {
            let root = dir.join("cgroup");
            let placed = dir.join("placed");
            let foreign = dir.join("foreign");
            std::fs::create_dir_all(&root)?;
            std::fs::create_dir_all(&placed)?;
            std::fs::create_dir_all(&foreign)?;
            std::fs::write(root.join("cgroup.controllers"), "cpu memory pids\n")?;
            std::fs::write(root.join("cgroup.subtree_control"), "cpu memory pids\n")?;
            Ok(Host {
                lens: Lens {
                    root,
                    placed,
                    foreign,
                    fault: dir.join("cleanup-fault"),
                    reported: "/fastenv-fixture".to_owned(),
                },
            })
        }

        pub fn cgroup_root(&self) -> &Path {
            &self.lens.root
        }

        /// The root as a member reports it. A fixture name, chosen so it cannot
        /// be mistaken for a real delegated path.
        pub fn reported_root(&self) -> String {
            self.lens.reported.clone()
        }

        /// Report `pid` as another process from now on. See the free function
        /// [`report_as_reused`], which a test calls while the daemon runs.
        pub fn report_as_reused(&self, pid: u32) -> io::Result<()> {
            std::fs::write(self.lens.foreign.join(pid.to_string()), b"1")
        }

        /// A probe that reads real `/proc` for start times and real pidfds for
        /// pins, and substitutes the fixture's cgroup for a placed PID.
        pub fn probe(&self) -> Probe {
            Probe {
                inner: recovery::LinuxProbe::new(&self.lens.root, ""),
                lens: self.lens.clone(),
            }
        }
    }

    /// The fixture's view of the host. Every PID, start time, pidfd and signal
    /// is the kernel's; the cgroup of a placed PID is the fixture's.
    pub struct Probe {
        inner: recovery::LinuxProbe,
        lens: Lens,
    }

    impl ProcessProbe for Probe {
        fn boot_id(&self) -> io::Result<String> {
            self.inner.boot_id()
        }

        fn observe(&self, pid: u32) -> io::Result<Option<Observed>> {
            Ok(self.lens.skew(pid, self.inner.observe(pid)?))
        }

        fn pin(&self, pid: u32) -> io::Result<Option<Box<dyn Pin>>> {
            let Some(inner) = self.inner.pin(pid)? else {
                return Ok(None);
            };
            Ok(Some(Box::new(FixturePin {
                inner,
                pid,
                lens: self.lens.clone(),
            })))
        }

        fn cgroup_pids(&self, name: &str) -> io::Result<Vec<u32>> {
            let procs =
                match std::fs::read_to_string(self.lens.root.join(name).join("cgroup.procs")) {
                    Ok(s) => s,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
                    Err(e) => return Err(e),
                };
            let keep = self.lens.fault() == Some(CleanupFault::KeepMembers);
            // Only a PID that is still alive, and that the fixture has not
            // been told is another process now, is a member. Under
            // `KeepMembers` every placed PID stays one.
            Ok(procs
                .split_whitespace()
                .filter_map(|p| p.parse::<u32>().ok())
                .filter(|p| !self.lens.is_foreign(*p))
                .filter(|p| {
                    keep || matches!(recovery::observe_proc(Path::new("/proc"), *p), Ok(Some(_)))
                })
                .collect())
        }

        fn kill_cgroup(&self, name: &str) -> io::Result<()> {
            match self.lens.fault() {
                Some(CleanupFault::FailKill) => {
                    return Err(io::Error::other("fixture: the cgroup kill fails"))
                }
                Some(CleanupFault::KeepMembers) => return Ok(()),
                None => {}
            }

            // The fixture has no `cgroup.kill`, so it ends each member through
            // its own pidfd. A PID that is gone is not signalled.
            for pid in self.cgroup_pids(name)? {
                if let Some(p) = self.inner.pin(pid)? {
                    let _ = p.kill();
                }
            }
            Ok(())
        }

        fn remove_cgroup(&self, name: &str) -> io::Result<()> {
            // The fixture's controller files are ordinary files, which `rmdir`
            // would refuse, so the whole directory goes. A live member is never
            // forced out: the caller killed the cgroup first, and a member that
            // is still alive keeps its own placement record.
            if !self.cgroup_pids(name)?.is_empty() {
                return Err(io::Error::other("the fixture cgroup still has members"));
            }
            match std::fs::remove_dir_all(self.lens.root.join(name)) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }

        fn list_reserved(&self) -> io::Result<Vec<String>> {
            self.inner.list_reserved()
        }
    }

    struct FixturePin {
        inner: Box<dyn Pin>,
        pid: u32,
        lens: Lens,
    }

    impl Pin for FixturePin {
        fn observed(&self) -> io::Result<Option<Observed>> {
            Ok(self.lens.skew(self.pid, self.inner.observed()?))
        }
        fn kill(&self) -> io::Result<()> {
            self.inner.kill()
        }
        fn signal(&self, sig: i32) -> io::Result<()> {
            self.inner.signal(sig)
        }
    }
}

/// A liveness proof for a job whose cgroup the daemon killed and read empty. It
/// holds the [`recovery::CleanupProof`], which only a confirmed cleanup builds.
struct Proven<'a> {
    _cleaned: &'a recovery::CleanupProof,
}

impl Liveness for Proven<'_> {
    fn life(&self, _incarnation: &str) -> Life {
        Life::Terminated
    }
}

/// How long `activate` waits for a probe: the service's own `deadline_secs` when it names one, else the
/// daemon default. A deadline of 0 is no deadline. One above `MAX_READINESS_DEADLINE_SECS` is refused at
/// admission, and is capped here so a spec that skipped admission cannot wait longer.
fn readiness_wait(deadline_secs: Option<u64>, default_ms: u64) -> Duration {
    match deadline_secs {
        Some(secs) if secs > 0 => {
            Duration::from_secs(secs.min(crate::backend::MAX_READINESS_DEADLINE_SECS))
        }
        _ => Duration::from_millis(default_ms),
    }
}

#[cfg(test)]
mod readiness_wait_tests {
    use super::readiness_wait;
    use crate::backend::MAX_READINESS_DEADLINE_SECS;
    use std::time::Duration;

    #[test]
    fn a_deadline_of_60_waits_60_seconds_not_the_daemon_default() {
        assert_eq!(readiness_wait(Some(60), 10_000), Duration::from_secs(60));
    }

    #[test]
    fn no_deadline_waits_the_daemon_default() {
        assert_eq!(readiness_wait(None, 10_000), Duration::from_millis(10_000));
    }

    #[test]
    fn a_deadline_of_zero_is_no_deadline() {
        assert_eq!(
            readiness_wait(Some(0), 10_000),
            Duration::from_millis(10_000)
        );
    }

    #[test]
    fn a_deadline_above_the_maximum_is_capped_at_it() {
        assert_eq!(
            readiness_wait(Some(MAX_READINESS_DEADLINE_SECS + 1), 10_000),
            Duration::from_secs(MAX_READINESS_DEADLINE_SECS)
        );
    }
}
