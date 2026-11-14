# flowd: sealed capability and secret resolution for step execution

> **Superseded for behaviour.** The canonical specification of the flowd
> daemon is [`daemon.md`](daemon.md); this document is the design rationale
> for the module-shaped design that preceded the daemon and explains the
> reasoning that survived the revision. See the [documentation
> index](../README.md) for the full owner map.

**Status: shipped, 2026-09-08.** All seven phased-migration features this
document and `daemon.md` describe — `flowd-bound-scaffold`,
`flowd-switch-run-executor`, `flowd-secrets`, `flowd-network-egress` (plus
`flowd-network-egress-self-provisioned`), `flowd-ci-workflow-executor` and
`flowd-gate-authority` — are merged to trunk; `flowd-adoption` is the
coordination feature that tracked them to closure and did this doc-currency
pass. The definitive specification is [`daemon.md`](daemon.md); this document
is the design rationale, and the [Open questions and
risks](#open-questions-and-risks) section below has been checked item by
item against the shipped code (see the annotation at the top of that
section). See [Revision: flowd is a daemon](#revision-2026-09-03-flowd-is-a-daemon)
for what changed and why the module shape was abandoned in the first place.
Companions: [`statemachine-dsl-unification.md`](statemachine-dsl-unification.md)
(what drives a step), [`multimaster-forge.md`](multimaster-forge.md) (where
state lives), and [`capability-grants.md`](capability-grants.md) (the CLI
gate problem this daemon now also answers). The body of this document below
the revision section is the original module-shaped proposal, kept intact:
its arguments for the sealed `Bound` type, the single `RunExecutor` seam,
and every secrets/egress choice still hold; what changed is *where*
resolution and confinement happen, and the revision section says exactly
what moves.

## Revision 2026-09-03: flowd is a daemon

This document originally said, in its header, its [Non-goals](#non-goals)
and its [Alternatives](#alternatives-considered) table, that flowd is "not a
process — no listener, no socket, now and not later either." That stance is
reversed here, deliberately and with the reason written down, because the
module shape cannot be what this document claimed it was.

### Why the module was a guardrail, not a boundary

`bound.rs` as a module runs inside `ci-exec`, `ci-worker` and workctl's flow
engine — all as the operator's own uid. Its grants live in
`~/.config/forgectl/config.yaml`; a `SecretGrant`'s source is a file or an
env var under that same uid. So the module protects the **container** from
the **step's committed YAML** (a real boundary: docker's namespace), and
protects nothing from the **agent** that wrote the YAML and runs
`forgectl`: that agent can `cat` every secret source and set every grant.
This is Constraint 2 of `capability-grants.md` stated for this document's
own mechanism, and it is why that document's Option 3 — the only option
that could be a boundary rather than a guardrail — was blocked on "a
flowd-shaped process boundary existing at all." The operator chose Option 3
and confirmed that flowd is that boundary. One daemon, not two.

### What flowd is

A per-node daemon, `crates/flowd` (binary `flowd`), listening on a unix
socket (its `socket`, `$XDG_RUNTIME_DIR/flowd/flowd.sock` by default,
[`daemon.md`](daemon.md) §5.0). It identifies each caller by `SO_PEERCRED`
(uid, gid, pid). Its configuration and secret sources live in its config
directory (`~/.config/flowd/` by default), mode `0600`. The boundary this
document argues for needs flowd to run as its own system user (`flowd`),
which is the system install (`daemon.md` §9.0): there the socket is
`0660`, group `flowd-clients` — the operator adds the agent's uid to that
group once, out of band — and the config directory is `flowd:flowd`,
unreadable by the agent's uid. It is the only member of the `docker` group
that the CI/flow path uses; the agent's uid is removed from it.

flowd **performs** privileged actions; it does not return permissions. A
daemon that answers "yes, you may" to uid `lucas` is a self-settable
environment variable with extra steps, because `SO_PEERCRED` cannot tell the operator's shell from an
agent's shell under the same uid. What it can do is hold the things that
must never exist inside that uid — secret plaintext, push credentials, the
docker socket — and act with them itself under operator policy.

Two request kinds, one framing (length-prefixed JSON, one request per
connection):

```
RunStep  { request: BoundRequest, sandbox: SandboxConfig, repo: PathBuf,
           worktree: PathBuf, step_id, project }
  -> Refused { reason, fix }          // names the missing grant and the
                                       // exact config.yaml entry to add
  -> Ran     { exit_code, stdout, stderr, cost }   // stdout/stderr already
                                                    // scrubbed
Gate     { command: set-ci|merge-feature|set-default-branch|import,
           feature_id, args, repo: PathBuf }
  -> Refused { reason, fix }
  -> Done    { output }               // the action was performed by flowd
```

For `RunStep`, flowd resolves capabilities, secrets and network grants as
one combined set (the order the original [Proposed design](#proposed-design)
gives), builds the `SandboxConfig` (`Bound`'s construction, now
daemon-side), populates the per-run secret tmpfs, spawns `docker run`
itself, scrubs the captured output of every resolved secret value, and
returns it. The caller's process never holds a secret value and never
touches the docker socket. For `Gate`, flowd checks operator policy in
`~/.config/flowd/policy.yaml` (which uids may request which gate commands, for
which projects, with an optional expiry that mirrors the four-hour claim
lease), performs the action under its own git identity and credentials, and
appends one line — time, caller uid/pid, command, feature id, outcome — to
`~/.local/state/flowd/log/gate-audit.jsonl`, which the agent's uid cannot write.

What this **is not**: a fleet coordinator, a status API, or an observability
endpoint. flowd is node-local and isomorphic across nodes exactly as every
other part of `multimaster-forge.md` is — it holds no cross-node state and
answers no remote query. The multimaster document's *no-coordinator*
property is untouched; only its *no-daemon* sentence is reversed, and that
document now says so beside the sentence. The standing guard adopted from
the rejected "Embedded flowd" alternative stays in force: if a future
revision adds a status socket "just for observability," that is the signal
something has drifted.

### Separation of concerns, as a contract

- **flowd** owns operator policy and everything that must not exist inside
  the agent's uid: grant resolution, secret delivery, container spawn,
  output scrubbing, gate-family execution, the gate audit log. Per-node.
  No plan model and no feature DAG. flowd does schedule two kinds of work.
  It owns CI triggers: its trigger scheduler starts a project's `schedule:`
  profiles on the clock and its `on_tag:` profiles when flowd pushes a
  matching release tag (operator ruling of 2026-10-19,
  `crates/flowd/src/triggers.rs:1-5`, started at `crates/flowd/src/main.rs:1040`).
  It runs context operations: bounded, sequential, namespaced plans with
  admission, leases and budgets, which refuse fan-out (the flowd transport
  paper's amendment of 2026-10-09, `crates/flowd-authority/src/context_ops/mod.rs:1-3`,
  hosted by `crates/flowd/src/context_host.rs`).
  **The gate lane runs on the shared flow driver** (design step 14 of
  `control-flow-design.md`, `flowd-gate-lane-on-the-flow-driver`). `AttemptEngine` no longer chooses the
  next gate step, ends an attempt on a failed step, or decides that the last
  step starts finalization. It builds the attempt's flow from the manifest it
  resolved at `BeginExecution` (the gate file pinned by path and digest, read
  from trunk, never from the candidate), asks `forge_flow::Driver` for the one
  command in flight through its `step` entry, and reads what the reducer
  concluded. flowd supplies the driver's two ports. `GateRunPort` is the
  confined spawn, sandbox, secret delivery, watchdog and output scrubbing that
  `submit_step` had. `GateLog` is the attempt's event log,
  `attempts/<execution_id>.events.jsonl` in the durable store, beside the
  `AttemptRecord`, which is written as a projection of it. Grants, the session
  and lease checks, the lifecycle states (`Preparing`, `Stopping`,
  `Reconciling`, `Finalizing`), receipts and the audit log stay flowd's. A
  caller still sends only a pin and never its own scope. The driver sees steps,
  not authority.

  The gate attempt is client paced and synchronous, so the port never answers
  `Pending`. A step blocks its `SubmitStep` call until it ends. A port that
  cannot attempt a step, or cannot report it, answers `Aborted`: nothing is
  logged, the step stays in flight, and the attempt goes to `Reconciling` with
  its slot held. A refusal (the secret or identity check) is a `Refused`
  conclusion and is never retried.

  After a restart, `reconcile` replays each live attempt's log. A step that was
  running is issued again under its attempt key, and the port adopts it by the
  persisted runtime name. It never starts the step a second time, and nothing
  the port answers can pass the attempt. A live record with no log was written
  before this lane ran on the driver. It is stopped with `StopCause::Interrupted`
  and its slot is freed, because the log, not a lifecycle field, is what says
  what was in flight. A terminal record with no log is returned unchanged. A
  `Ready` record the log does not agree with is not continued. A result the log
  holds that the record lacks (a crash between the two writes) is not used to
  pass the attempt. The step takes the lost-step path and the attempt cannot pass.
  A stop that comes from authority alone (a deadline, a lease, a cancel between
  steps) is in the record and the audit log, not in the step log.
- **Cancellation never waits on workspace teardown inside the control RPC.**
  A cancel of a running step records the request and answers `STOPPING` at
  once. A cancel of a prepared attempt (begun, no step running) persists
  `Stopping(Cancelled)` and answers `STOPPING` too. A background thread then
  takes the attempt lock, terminates the runtime, removes the workspace and
  settles `Cancelled`. The slot is freed and `Cancelled` is reported only
  after removal is confirmed. A failed removal leaves the attempt
  `Reconciling` for the reaper. `STOPPING` is a success result, not an error:
  the client returns it as a `CancelResult` and a caller polls the attempt for
  `Cancelled`. This keeps a cancel inside the 5 s `control_rpc_deadline_secs`
  on a loaded host (`forge-flowd-execution-probe-cancel-tests-fail`).
- **forgectl** stays a stateless CLI over the plan model. `spec`, `plan`
  and `replan` remain local — they are the agent's legitimate work, and
  since 4 November 2026 forgectl gates none of them and reshaping a plan an agent can already
  edit by hand is not what a boundary is for. The `gate` family becomes
  `Gate` requests. `ci-exec`/`ci-worker` send `RunStep`. No loop, no sleep,
  no daemon in forgectl. When flowd is not running, every command that
  needs it refuses by name with the operator action to take — the
  `refuse_without_docker` shape — and never falls back to an in-process
  path.
- **workctl** stays the agent loop and worker lifecycle. Its `run` steps
  reach flowd through the same `RunExecutor` seam forgectl uses; its merge
  path calls `forgectl merge-feature`, which sends `Gate`; the
  self-grant of `gate` through the capability variable in `governance.rs`
  is deleted.
  workctl never links flowd's server side and never opens the socket
  directly — the boundary stays one hop wide.

### Developer profile limitations on resident bearer credentials

Under the Developer profile (`docs/flowd-transports.md` §3.1), flowd, workctl,
and worker processes operate within a single user account without OS privilege
separation. Bearer credentials reside in process memory or local filesystem
paths accessible to all processes under that UID.

- **No hostile same-user isolation**: Any process running under the user's account
  (including third-party scripts, compromised build dependencies, or adversarial subagents)
  can read or reuse resident bearer credentials.
- **Accidental misuse vs. isolation**: Scoped child delegations and bounded lifetimes
  prevent accidental misuse by cooperating processes, but do not provide cryptographic
  isolation against same-user attackers.
- **Compromise budget**: The compromise budget of any running component in the developer
  profile is the full set of resident bearer credentials present in the environment.
- **Production requirement**: Environments requiring hostile worker isolation must deploy
  under the **Isolated local** profile (dedicated `flowd` user with filesystem/IPC controls)
  or the **External authority** profile (independently administered remote host).

### Production conformance audit (`flowd-v2-decisions-recorded`)

The v2 production conformance audit and finalized architectural decisions
(single gRPC carrier over server TLS, pure-Rust in-repo capability authority,
Kubelet-style atomic checkpointing, JCS RFC 8785 canonicalization, Ed25519
receipt signing, numeric budgets, and platform qualification matrix) are
recorded in [`docs/flowd-transports.md` §11](../flowd-transports.md#11-production-conformance-audit--recorded-decisions).

### Phased implementation plan

### What moves in the phased migration

Each step still ships independently and leaves the tree green. The ledger
features carry the full criteria; this is the delta from the module plan:

0. **`flowd-daemon-design`** — this section, plus the amendments to
   `multimaster-forge.md` and `README.md`.
1. **Scaffold** — `crates/flowd` binary crate with the resolution logic
   ported from `container_capability.rs` and a socket skeleton;
   `crates/core/src/bound.rs` becomes the *client*: `BoundRequest`, the
   sealed `Bound`, `resolve_bound` speaking to the socket. The original
   objection to a separate crate — "a verbatim port with no behavior
   change" — no longer applies: a daemon has to be its own binary.
2. **Switch `RunExecutor`** — sends `RunStep`; docker is no longer spawned
   from the caller's process for run steps. Blast radius as before: both
   forgectl and workctl's flow engine, one seam.
3. **Secrets** — `SecretGrant` lives in flowd's `config.yaml`; tmpfs population and
   output scrubbing happen inside flowd. Every leak vector the Secrets
   section argues from is unchanged; the plaintext simply never enters the
   caller's uid now.
4. **Network egress** — `NetworkGrant` lives in flowd's `config.yaml`; flowd applies
   it when it builds the container. Otherwise as written.
5. **`ci.workflow` executor** — unchanged; it goes through the same seam.
6. **`flowd-gate-authority`** — new: the `Gate` request, the policy file,
   the audit log, the capability variable no longer granting `gate`, workctl's
   self-grant deleted. This is `capability-grants.md`'s Option 3.

### Installation and operation

Shipped with step 1 and refined through step 6. The default is the
same-user install ([`daemon.md`](daemon.md) §5.0): `config.yaml` and
`policy.yaml` under `~/.config/flowd/` with modes enforced at startup
(flowd refuses to start if either is group- or world-readable), logs under
`~/.local/state/flowd/log/`, and a `systemctl --user` unit. The system
install (`daemon.md` §9.0, `--system`) adds a `systemd` unit
(`flowd.service`, `User=flowd`, `Group=flowd`,
`SupplementaryGroups=docker`, `RuntimeDirectory=flowd`) and the
`flowd-clients` group, with the same files owned by `flowd`. Upgrade is a binary
swap and `systemctl restart flowd`; in-flight `RunStep` requests are
allowed to finish (`KillMode=mixed`, generous `TimeoutStopSec`). Rollback
is the previous binary. There is no migration of state — flowd holds no
durable state beyond its config and its append-only audit log.

### Still open

*This section was written 2026-09-03, before implementation. As of
2026-09-08, with all seven phased-migration features shipped, the
[Open questions and risks](#open-questions-and-risks) section below has been
re-checked against the actual code — several items there are now resolved or
narrowed, not merely "still open with two changes" as this paragraph
originally said. Read this paragraph as the day-one prediction and the
annotations below each bullet as what actually happened.*

Everything in [Open questions and risks](#open-questions-and-risks) below
remains open under the daemon, with two changes. The `docker inspect`
exposure of `Config.Env`/`Mounts` is closed rather than mitigated, because
the agent's uid no longer has docker-socket access on the CI path. And
one item is added: `SO_PEERCRED` gives flowd a uid, not an intent — the
policy file can say "uid 1000 may merge in project X until Friday," and
that is the whole of what it can say. An agent under uid 1000 that decides
to merge can still ask, and will be allowed if policy allows. What has
changed is that it cannot do so *silently* (the audit log is not its to
edit), cannot do so *without* policy (there is no env var to set), and
cannot obtain the credentials or secrets to do it any other way.

## Motivation

Two crates already compute "is this step allowed to do what it asked for,
and what does it get to do it with" — `container_capability::resolve` in
`crates/core`, called from exactly one place, `RunExecutor::run_full_env_with_grants`
in `crates/ci/src/exec.rs`. That one call site is shared by forgectl's
`ci-exec`/`ci-worker` and, transitively, by workctl's flow engine (which
links `forge-ci` for `run` steps), so the logic itself is not duplicated.
What's missing is coverage: `CiSection.workflow: Vec<CiStep>` already parses
and validates a `capabilities:` field per step — `config.rs`'s own doc
comment on the field says "nothing executes these yet" — so a project that
writes `ci.workflow` gets its capability requests silently ignored, not
enforced, because there is no executor that ever calls `resolve()` for that
path. And there is no way for a step to request a secret at all: every
credential a `run` step needs today has to already be sitting in whatever
environment the confining process happens to run in, which is exactly the
process-wide, un-auditable channel the capability system was built to move
`network` off of. Extending the same enforcement point to close both gaps —
rather than adding a second one — is what this document is about; the harder
half of it, walked through below, is making sure a secret's *value* doesn't
leak through the channels the capability system never had to worry about
(docker's own inspection surface, the run log, a later LLM prompt).

A third gap sits next to those two, already latent in the one enforcement
point this document extends: `network` is `ContainerCapability`'s only
member today, and granting it is currently all-or-nothing to the entire
internet — `apply_granted_capabilities` (`crates/ci/src/exec.rs:819`) flips
`SandboxConfig.network` from `none` straight to `bridge`, docker's default
bridge network, with no notion of *which* destination a step actually needed
reachable. That is exactly the over-broad grant shape the secrets work below
refuses to repeat for credentials (a wildcard secret grant, rejected in
favor of per-project scoping) — left unfixed for network only because
nothing had yet forced the question. This document fixes it too, not as a
bolt-on but as the same principle applied a second time: a grant should be
scoped to what a step actually needs, not to "the internet" any more than to
"every project's credentials."

## Current state

- `crates/core/src/container_capability.rs`: `ContainerCapability` is a
  closed enum with one member, `Network`. `resolve(step_id, requested,
  grants) -> Result<Granted, String>` is all-or-nothing: any requested
  capability without a grant refuses the whole set, never a subset.
- `crates/core/src/config.rs`: `GlobalConfig.capability_grants:
  Vec<CapabilityGrant>` (`{capability, step}`, empty `step` = every step on
  this node) lives in `GLOBAL_SECTIONS` only; `check_layer_keys` refuses a
  committed `.forgectl.yaml` that tries to set it. `CiSection.command:
  String` is "the only form anything runs today"; `CiSection.workflow:
  Vec<CiStep>` parses, validates `capabilities:` against
  `ContainerCapability::parse`, and folds `name`+`run` (not `capabilities`)
  into `ci_workflow_hash()` — but nothing executes it.
- `crates/ci/src/exec.rs`: `RunExecutor::run_full_env_with_grants` calls
  `resolve()` first, before `sandbox_for_step` is even computed; on `Err` it
  returns `capability_refusal(reason)` with zero cost and no container ever
  started. `apply_granted_capabilities` is the only place a `Granted` value
  does anything: if `granted.network()`, it flips `cfg.network` from the
  harness's deny-by-default `none` to `bridge`. A step with `capabilities:`
  set but no `container:` (step-level or caller-supplied image) is refused
  by name — "a capability without a container has nothing to grant it in."
- `crates/sandbox/src/lib.rs`: `docker_argv`/`confine` is the one path to a
  `docker run` invocation for both workctl agent sandboxes and forgectl CI
  steps. Env only crosses in as a value-less `-e NAME`, pulled from the
  spawning process's own environment at container-create time — there is no
  value-carrying channel today, which matters below.
- `crates/ci/src/worker.rs`: `run_once` folds `ci_queue::candidates` over
  the node's own plan store and every named peer's, dedupes by `job_id`,
  claims via `claim_ack::attempt_claim`, and calls the same stateless
  `crate::exec::ci_exec` the CLI arm calls. Grants are read from node-local
  `GlobalConfig`, never synced — correct for capabilities, and (below) a
  real constraint on how secrets can be scoped.
- Step kinds and scheduling are settled elsewhere and this proposal doesn't
  reopen them: `forge-flow` parses `prompt`/`run`/(planned) `flow` steps
  into one engine with two scheduling modes (routed, scheduled); `forgectl`
  executes only `run` steps (`RunExecutor::supports` refuses `prompt`);
  `CiStep` today has no `needs:` — scheduled (DAG) mode is phase 3 of
  `statemachine-dsl-unification.md` and is not built.

## Proposed design

### Process model

*Superseded 2026-09-03 — flowd is a per-node daemon; see
[Revision: flowd is a daemon](#revision-2026-09-03-flowd-is-a-daemon). The
paragraphs below are the original module-shaped reasoning, kept for the
argument about the sealed type and the single seam, which still stands.*

No new process. `flowd` is a module, `crates/core/src/bound.rs`, that
supersedes `container_capability.rs` in place — the file is renamed and its
logic ported, not duplicated into a second crate. It is called in-process
exactly where `container_capability::resolve` is called today: inside
`RunExecutor::run_full_env_with_grants` (forgectl's `ci-exec`/`ci-worker`,
and, transitively, workctl's flow engine for `run` steps). Nothing here
opens a socket, listens on a port, or adds an API — the `sshd` + forced
command in the multimaster design stays the only server-shaped thing in the
system.

This is a deliberate reversal of the shape "flowd" first took in review: an
earlier direction stood up a new crate, `crates/flowd` (`forge-flowd`),
depending on `forge_core` and `forge_sandbox`, with `resolve_bound`'s first
migration step described as porting `resolve()`'s logic in *unchanged*. A
verbatim move with no behavior difference is a tell that the abstraction
isn't earning a new compilation unit yet — the two gaps this proposal
actually closes (no `ci.workflow` executor, one-member capability
vocabulary) are closeable entirely inside `crates/core`/`crates/ci`, and the
sealed-type property (below) needs a private constructor, not a crate
boundary. A new crate also adds a third party to what is today a two-crate
relationship (`forge_core` owns vocabulary, `crates/ci` owns enforcement) —
every future capability/secret change would have to stay in sync across
three crates instead of two, in a codebase that already took one real bug
(the duplicated condition evaluator, fixed in
`statemachine-dsl-unification.md`'s Consolidation) from exactly that kind of
avoidable duplication. So: extend in place. Re-open extraction only if a
real third consumer appears outside `crates/core`/`crates/ci` (workctl
linking it directly, see [Non-goals](#non-goals)) or the module's own
dependency footprint grows past what `forge_core` should carry — and if that
day comes, the crate does not get a `-d` name; this document's title is the
name of the design, not a reservation on the name of a binary.

### API surface

Direct call, same as today — no CLI subcommand, no IPC:

```rust
// crates/core/src/bound.rs

pub struct BoundRequest<'a> {
    pub step_id: &'a str,
    pub capabilities: &'a [String],
    pub secrets: &'a [String],
    /// The SandboxConfig the caller would use if the request is granted —
    /// None if there is no step-level `container:` and no caller-supplied
    /// image. Passed in, not recomputed inside Bound, so the container
    /// decision resolve_bound saw is provably the same one spawn will use.
    pub confining_container: Option<&'a SandboxConfig>,
}

/// Unconstructible outside this module. The only way to get one is
/// resolve_bound() succeeding.
pub struct Bound {
    sandbox: SandboxConfig,
    secret_mounts: Vec<SecretMount>, // never empty secret *values* in a public field
}

impl Bound {
    /// The only way to use a Bound: consumes it and returns exactly what
    /// run_confined needs, so a caller cannot fetch secret_mounts and the
    /// sandbox config as two independent steps and let them drift apart
    /// (see Open questions — this was flagged as a real gap in an earlier
    /// draft of the sealing property).
    pub fn into_sandbox_and_mounts(self) -> (SandboxConfig, Vec<SecretMount>);
}

pub fn resolve_bound(request: BoundRequest, config: &GlobalConfig) -> Result<Bound, Refusal>;
```

`grants` is not a pre-loaded, process-lifetime cache — callers pass
`&GlobalConfig` and are expected to have read it recently. `ci-exec` (a
one-shot process) already does this naturally. `ci-worker` (a long-running
pull loop, `crates/ci/src/worker.rs`) must re-read `GlobalConfig` from disk
once per `run_once` iteration rather than once at process start; the file is
small (the same class of config `local.json` already is), so this is not a
performance concession, and it closes a real gap an earlier draft left open:
a `GrantStore` cached at worker startup means an operator's live revocation
of a grant silently does nothing until the worker restarts. Re-reading per
iteration bounds staleness to one poll interval instead of one process
lifetime.

### Capability vocabulary: two new members

`ContainerCapability` gains `Image(String)` and `DockerArg(String)`,
resolving the second named gap — an operator can now grant a step a
non-default image or an extra `docker_args` entry the same way `network` is
granted, applied inside `Bound`'s construction rather than a new per-lever
function. This didn't need a new crate to be cheap; it's two enum variants
and two branches in what is now `bound.rs`'s construction logic, exactly
where `apply_granted_capabilities` already lives.

`Network` itself gains no third variant here and no parameter — see
[Network egress](#network-egress-from-all-or-nothing-to-destination-scoped)
below for why the scoping that closes its own gap lives entirely in the
grant, never in the step's request, the same asymmetry the Secrets
subsection right below draws between a request and what it resolves to.

### Secrets: not "the same shape as capabilities"

The grafted-in version of this proposal described secrets as reusing
capability grants' shape verbatim. That elides a real asymmetry: a leaked
`network` grant lets an unexpected process talk to the internet; a leaked
secret is a credential. Two things follow from taking that difference
seriously rather than restating it as a caveat.

**Scoping is per-project, not just per-step.** `CapabilityGrant` matches by
step id or wildcard only, with no project dimension, because every node in
the multimaster design is isomorphic and may run CI for several repos.
That's fine for `network` — worth granting broadly, low blast radius if
wrong. It is not fine for a wildcard secret grant, which would hand any
committed workflow YAML on that node access to a credential meant for one
project's deploy step, including a project accepting external
contributions. So:

```rust
pub struct SecretGrant {
    pub name: String,
    pub step: String,       // "" = every step in this project
    pub project: String,    // no default; "*" must be written explicitly
    pub source: SecretSource,
}

pub enum SecretSource {
    EnvVar(String),
    File(PathBuf),
}
```

`project: ""` is a config validation error at load time, not an implicit
wildcard — an operator who actually wants a fleet-wide secret grant writes
`project: "*"` and gets to see that choice sitting in their own config file
rather than getting it for free by omission.

**Delivery is a file mount, not an environment variable.** `docker_argv`'s
existing `-e NAME` channel forwards the value from the spawning process's
own environment — but Docker itself then stores the resolved `NAME=VALUE`
pair in the container's `Config`, which `docker inspect` (already called by
`run_confined`, for `--size`, before the retained container is removed)
exposes in plaintext to anyone with docker-socket access on that node during
the retention window. That's true regardless of whether the value reached
the container via `-e NAME` or `--env-file` — both end up materialized into
the container's stored config the same way. Switching the transport doesn't
close this leak; only not using env for secrets does. So `Bound` mounts a
per-run tmpfs directory into the container instead:

```
--mount type=tmpfs,destination=/run/secrets,tmpfs-mode=0700
```

populated, before `docker run`, with one 0600 file per requested secret
(`/run/secrets/<name>` on the host side of a bind used only for the
population step, tmpfs on the container side so nothing touches durable
disk) under the run's own `slot_dir` — already per-run-isolated in `ci_exec`
— and torn down alongside the rest of that run's worktree/slot cleanup.
`docker inspect`'s `Config.Env` stays empty for anything requested via
`secrets:`; its `Mounts` entry shows a destination path and a tmpfs type,
never a value. This is the same shape Docker's own `--secret` and
Kubernetes Secrets use, for the same reason. **The step author's contract
changes accordingly**: a `run` step that requests `secrets: [name]` reads
`/run/secrets/name` from a file, not `$NAME` from its environment — this is
called out explicitly in the schema section below, since it's a real,
visible difference from how `capabilities:` behaves and needs to be
documented as such, not left for someone to discover by grepping their own
failing script.

**Output is scrubbed, not just excluded from `Bound`'s own serialization.**
The earlier draft's promise — the secret map is "never written into
`RunOutput.value()`, the JSONL run log, or the plan repo" — only covered
`Bound`'s own fields. It says nothing about the step's *command output*,
which is a much easier leak: a crash dump, a `set -x` trace embedding a
command line, a build tool dumping its environment on failure, all put the
secret's plaintext value into stdout/stderr the moment the step does
something ordinary. The JSONL run log keeps stdout/stderr fully untruncated
by existing, unrelated design; `RunOutput.value()` (truncated to
`RUN_OUTPUT_LIMIT`) is explicitly interpolated into later prompts sent to an
external LLM vendor. So: whenever a step's `Bound` carries a non-empty
`secret_mounts`, captured stdout/stderr is passed through a scrub step —
literal substring replacement of each resolved secret value with
`***REDACTED:<name>***` — **before** either sink (the JSONL append and
`RunOutput::value()`'s truncation) ever sees it, not as an optional
follow-up. This is the same failure mode GitHub Actions and GitLab CI both
had to build masking for; it is required here for the same reason, not
offered as a nice-to-have.

**Prompt steps do not get secrets in this proposal.** An earlier draft's
own refusal rule — a step requesting a capability or secret that resolves
to no confining container is refused by name, "nothing to grant it into" —
directly contradicts that same draft's proposed use case of a `prompt` step
getting a per-step vendor credential, since `prompt` steps have no
`container:` field and never run inside `forge_sandbox` at all. Special-
casing the container check for `prompt` steps to make that use case work
would reopen exactly the unconfined-leak risk the rule exists to prevent —
workctl's own process, which shells out to `forgectl` and inherits its
environment into children, is precisely the "unbounded environment" the
rule is written against. Rather than resolve that by carving an exception,
this proposal removes the use case: `secrets:` is only ever honored for a
`run` step with a real confining container, full stop, no exception for
`prompt`. A `prompt` step's own vendor credentials stay exactly where they
are today (workctl's own vendor config). Per-step prompt-step credentials
are not this proposal's problem to solve; see
[Non-goals](#non-goals) and [Open questions](#open-questions-and-risks).

> **Decision, 2026-10-08 (`workctl-credential-config`).** "workctl's own
> vendor config" is now a file: `${XDG_CONFIG_HOME:-~/.config}/workctl/config.yaml`,
> whose `credentials:` section names, per vendor, a source with a `kind`.
> `file`, `vault` and `ccsd` are the kinds (`workctl-credential-manager`,
> decision record `credential-sources.md`); an unknown kind is refused by name
> so a further manager adds a variant, not a format. With no entry, `claude` resolves to
> `$CLAUDE_CONFIG_DIR/.credentials.json` when that variable is set, else
> `~/.claude/.credentials.json`, matching the claude CLI. The sandbox mounts
> exactly the resolved file and sets `CLAUDE_CONFIG_DIR` inside the container
> to the mount directory, so login detection and the agent agree; a "login
> not found" refusal names the file it tried and what chose it. See
> `crates/agent/src/credentials.rs`. flowd is not involved: this is the
> host-side login a `prompt` step's vendor runs on, never a `secrets:` grant.

### Network egress: from all-or-nothing to destination-scoped

The same asymmetry the Secrets subsection just took seriously — a leaked
secret is a credential, so its grant has to be scoped, not broadcast — has a
mirror image on the network side that this document has so far left
unfixed: `apply_granted_capabilities` (`crates/ci/src/exec.rs:819-824`)
grants `network` by flipping `cfg.network` from `none` to `bridge`, docker's
own default bridge network, with full outbound NAT to the open internet. A
step granted `network` today can reach anything on the internet, not "the
package registry it needed `cargo fetch` to reach" — the exact
all-or-nothing shape the secrets section rejected for credentials ("worth
granting broadly, low blast radius if wrong" is not true of network the way
it is true of, say, `Image`), just not yet fixed for network. Closing that
gap is this subsection.

**The mechanism this extends, unchanged.** `crates/sandbox/src/lib.rs`
already treats `SandboxConfig.network` as an opaque string `docker run
--network` understands — `effective_network` (line 164) reads it,
`docker_argv` (lines 384-391) emits `--network=<that value>` unless the
operator already supplied `--network`/`--net` themselves via `docker_args`
(the same escape-hatch trust model as every other default in that file: an
operator's own explicit flag always wins, and this proposal does not change
that). Neither `effective_network` nor `docker_argv` needs to change at all
for this proposal — they already accept any network name, not only
`none`/`bridge`; only the *value* `Bound`'s construction (the
`apply_granted_capabilities` successor, still living in `bound.rs`) picks
when `network` is granted changes, from the literal `"bridge"` to an
operator-configured egress network name. `docker_args` is likewise already
capable of carrying a literal `NAME=VALUE` env push — `docker_argv` itself
already does exactly this for the private login `HOME` when nothing else
set it, bypassing `config.env`'s name-only, pulled-from-the-spawning-
process's-own-environment channel described in
[Current state](#current-state). `Bound` reuses that same literal-push idiom
for `HTTP_PROXY`/`HTTPS_PROXY`, not a new one.

**The shape: a per-node forward proxy, reached over an egress-only docker
network.** An operator provisions, outside forgectl entirely — the same
relationship this system already has with `docker` itself
(`refuse_without_docker`, `crates/sandbox/src/lib.rs:238-249`): forgectl
does not start `dockerd`, it only refuses cleanly by name when it is not
there — two pieces of pre-existing host infrastructure: (1) a forward proxy
process (Squid, nginx's `stream` module, Envoy, or a small purpose-built
one; this proposal specifies the contract it must satisfy, not which binary
implements it — see [Non-goals](#non-goals)) that enforces a destination
allowlist, and (2) a docker network, created with `docker network create
--internal <name>` (`forgectl-egress` by default), which Docker itself
refuses to route to the outside world at all except through whatever is
attached as its gateway — the proxy, dual-homed onto both `forgectl-egress`
and a normal network with real internet access. A step granted `network`
gets `cfg.network` set to that egress-only network name instead of
`"bridge"`, and gets `HTTP_PROXY`/`HTTPS_PROXY` (pointed at the proxy's
address on that network) pushed into `docker_args` as literal env, the same
way `HOME` already is. The container can reach the proxy; it cannot reach
anything else — not because forgectl enforces that from inside the
container (nothing does, the same way nothing today stops a step from
ignoring `HTTP_PROXY` and dialing out directly; it is that on
`forgectl-egress` there is nowhere else for a direct dial to go), but
because Docker's own `--internal` network has no other route out. This is
host state, resolved once per node the same way `docker_available` already
is — not per-run state `Bound` creates or tears down, which keeps
[Non-goals](#non-goals)'s "no new process, listener, socket" restated for
`flowd` itself true: the proxy is bring-your-own infrastructure `flowd`
depends on and refuses without, exactly like `docker`, never infrastructure
`flowd` stands up.

**The grant carries the policy; the proxy enforces it.** Reusing
`CapabilityGrant`'s existing `network` entry unchanged, as the *gate* (is
this step allowed network at all, on this node), is still the right
question to ask first — it costs nothing to keep. What changes is that a
`network` grant is no longer sufficient on its own; it now also needs a
matching `NetworkGrant`, supplying which proxy and which destinations that
proxy is configured to allow:

```rust
pub struct NetworkGrant {
    pub step: String,        // "" = every step on this node
    pub proxy: String,       // e.g. "http://forgectl-egress-proxy:3128"
    pub allow: Vec<String>,  // documentary — what `proxy` is configured to
                              // allow; not verified against its live ACL,
                              // see Open questions
}
```

`allow` is written for the operator reading their own config back, and for
whatever audit surface (`describe`/`describe_lines`,
`container_capability.rs:198-250`, ported into `bound.rs` unchanged) prints
alongside a granted step — it is not enforced by `resolve_bound` or by
anything in this crate. The destination allowlist lives once, in the
proxy's own ACL config (Squid's `acl`/`http_access`, nginx's `stream {map}`,
Envoy's SNI dynamic-forward-proxy cluster), because `resolve_bound` deciding
what a step *may reach* and a proxy actually deciding, per connection,
whether to relay it are different jobs at different trust boundaries —
exactly the same posture this document already takes toward Docker: `Bound`
computes `docker_argv`'s inputs, it does not reimplement container
isolation. Keeping `allow` in sync with the proxy's real ACL is a real,
named gap — see [Open questions](#open-questions-and-risks).

Note what does *not* get a new `ContainerCapability` variant here, unlike
`Image`/`DockerArg` above: a step's request stays exactly `capabilities:
[network]`, unparameterized. `Image(String)`/`DockerArg(String)` are
parameterized because the step is asking for one specific value it names
itself, matched exactly against a grant naming the same value. A step
choosing its own destination allowlist would be exactly the "an operator's
grant, or a committed file's request" confusion `container_capability.rs`'s
module doc already exists to prevent (lines 9-19) — the committed,
untrusted-author `capabilities:` list gets to ask for the *capability*,
never for the *scope* of what it is granted, the same way `secrets: [name]`
never carries a `SecretSource` — only the grant does. This is one more
instance of the same rule, not a new one.

**SNI-based allowlisting for HTTPS, not TLS interception.** A proxy
receiving a `CONNECT registry.npmjs.org:443` request has two ways to decide
whether to allow it. Terminating TLS — presenting the container a
proxy-forged certificate, decrypting, inspecting, re-encrypting to the real
destination — needs a private CA injected as trusted into every sandboxed
image (a new per-image build burden this repo does not otherwise have,
since today's images are plain toolchain images with no forgectl-specific
trust material at all), breaks any client that pins the destination's real
certificate, and — worth naming given the paragraph right below — increases
what the proxy's own logs and memory hold, since it would then see full
decrypted request bodies rather than only a hostname. SNI-based
allowlisting does neither: the destination hostname is sent in cleartext in
the TLS `ClientHello`'s SNI extension before the handshake completes, by
design, which is exactly what lets a proxy peek at it and decide
allow-or-deny on the `CONNECT` before relaying the rest of the byte stream
opaquely, unmodified, still fully encrypted end-to-end between the container
and the real destination — Squid's `ssl_bump peek`, nginx's `stream
{ssl_preread}`, and Envoy's SNI dynamic-forward-proxy filter all already do
exactly this, and there is nothing forgectl-specific about it: this
proposal asks the operator's proxy to be configured this way, it does not
build a proxy. `HTTP_PROXY` (plain HTTP, no SNI to peek at — the proxy reads
the `Host` header instead, same idea) is the minor path here; none of
[Motivation](#motivation)'s three example destinations (`index.crates.io`,
`registry.npmjs.org`, `github.com`) are fetched over plain HTTP in practice.

**Relationship to `ci-command-network-grant`.** That feature (in progress at
the time of writing — `forgectl show-feature ci-command-network-grant`)
wires `ci_command_step()`'s hardcoded `capabilities: Vec::new()`
(`crates/ci/src/exec.rs`) so this repo's own plain `ci.command` string form
can request the `network` capability at all — today it structurally cannot,
which is why this repo's own `cargo fetch` fails confined. That feature and
this subsection are not two designs for the same problem: it is entirely
about *whether* a desugared `ci.command` step can carry a `capabilities:
[network]` request through to `resolve_bound` in the first place; this
subsection is about *what granting `network` now means* once any step —
`ci.command`-desugared or an explicit `FlowStep`/`CiStep` — gets there. Once
both land, granting this repo's own `ci.command` network access means
granting it `forgectl-egress` and a `NetworkGrant` naming
`index.crates.io`, not unrestricted bridge — the fix that feature exists to
unblock arrives scoped from day one rather than needing a second pass
later.

**Superseded, 2026-09: self-provisioning, not bring-your-own.** Everything
above through this point described the proxy and `egress_network` as
pre-existing operator infrastructure flowd only names and refuses without —
deliberately, for the reasons stated (parity with `docker` itself, keeping
flowd free of a new standing process/listener, a proxy's own hardening
being the operator's call). The operator has since directed the opposite:
a host should need no specialized configuration beyond the `flowd` binary
itself. `flowd-network-egress-self-provisioned` (`daemon.md` §5.1, §11, the
implementation map) is the resulting design: flowd creates `egress_network`
itself if missing, and spawns and manages its own default proxy, with
`network_grants[].allow` rendered into that proxy's real SNI allowlist
(closing the "documentary only" gap named below) rather than merely
described by it. `network_grants[].proxy` stays as an explicit
bring-your-own override for an operator who wants one, but is no longer
required for the feature to work at all. `daemon.md` is authoritative on
the current design; read the rest of this subsection as the historical
record of why "operator provides it" was the original choice, not as
current behavior.

**A new place a secret can leak: the proxy's own access log.** The Secrets
subsection's scrub step redacts a resolved secret value out of captured
stdout/stderr before either sink sees it — but a proxy access log is a
third sink this proposal introduces that the scrub step never touches,
because it is not `Bound`'s output and not this repo's log at all; it is
the operator's own proxy infrastructure. SNI-based relaying keeps this
bounded for HTTPS — the proxy only ever sees a hostname, never a path or
query string, since it never decrypts anything — but a plain HTTP request
(or a misconfigured proxy actually terminating TLS, which this design does
not require but also cannot prevent an operator from choosing to run) that
embeds a secret in a URL's query string lands that value, verbatim, in
whatever access-log line the proxy binary writes, with nothing in this
proposal scrubbing it. This is a genuine gap this proposal does not close —
see [Open questions](#open-questions-and-risks).

### On-disk / wire format

`FlowStep` and `CiStep` both gain `secrets: Vec<String>` alongside the
existing `capabilities: Vec<String>` — parsed under the same
`deny_unknown_fields` policy already in `parse.rs`/`config.rs`:

```yaml
name: deploy
steps:
  - id: push-image
    run:
      - "docker push $(cat /run/secrets/registry-token >/dev/null; echo built)"
    capabilities: [network]
    secrets: [registry-token]
    container: { image: "ci-deploy:latest" }
```

```yaml
ci:
  workflow:
    - name: publish
      run: ["./scripts/publish.sh"]
      capabilities: [network]
      secrets: [npm-token]
```

`ci_workflow_hash()` today hashes only `ci_command` plus each step's
`name`+`run` — `capabilities` was never folded in, a pre-existing gap in the
same function this proposal edits. Since `results::StepResultFile` is keyed
on this hash, a step whose `capabilities:` request changed with `name`/`run`
unchanged is invisible to the cache key, so a stale "ran fine unconfined"
result could be misread as satisfying a newly added capability requirement.
This proposal folds `capabilities` and `secrets` (names only, never values)
into the hash together, closing both the pre-existing gap and the one it
would otherwise have introduced.

Operator-side grant config, `~/.config/forgectl/config.yaml`,
`GLOBAL_SECTIONS`-only exactly like `capability_grants` today:

```yaml
capability_grants:
  - capability: network
    step: ""
  - capability: { image: "ci-deploy:latest" }
    step: push-image
network_grants:
  - step: ""
    proxy: "http://forgectl-egress-proxy:3128"
    allow: ["index.crates.io", "static.crates.io"]
  - step: publish
    proxy: "http://forgectl-egress-proxy:3129"
    allow: ["registry.npmjs.org"]
secret_grants:
  - name: registry-token
    project: myrepo
    step: push-image
    source: { env_var: REGISTRY_TOKEN }
  - name: npm-token
    project: myrepo
    step: publish
    source: { file: /home/alice/.config/flowd/secrets/npm-token }
```

`resolve_bound`'s order, extending the existing `resolve()` order by one
merged step rather than two sequential ones: (1) parse every requested
capability name against the closed `ContainerCapability` vocabulary,
hard-refusing an unrecognized one exactly as today; secret *names* are not
matched against a closed vocabulary (operators define their own secret
names per project, there is no fixed enum to check against) — a secret name
with no matching grant simply fails step (3) below, same outcome, different
reason string; (2) match capability, secret, and network grants by step id or
wildcard, requiring project match for secrets; (3) require every requested
capability **and** every requested secret to have a grant, evaluated as one
combined set — a step granted its capability but not its secret gets
neither, and a granted `network` capability additionally requires a
matching `NetworkGrant`, refused by the same missing-grant path as an
ungranted secret when the boolean gate matches but no `NetworkGrant` does
(see [Network egress](#network-egress-from-all-or-nothing-to-destination-scoped));
(4) refuse with the exact config key and shape to add, naming whichever of
capability/secret/network-grant config is missing; (5) refuse a step
requesting either kind with no confining container, no exception for
`prompt` steps (they never reach this function at all, since only `run`
steps go through `RunExecutor`).

## How forgectl gets rebuilt on top of it

`RunExecutor::run_full_env_with_grants` (`crates/ci/src/exec.rs`) calls
`bound::resolve_bound` in place of `container_capability::resolve`, as its
first action, before `sandbox_for_step` is computed — the guard ordering
`ci_exec` already documents (kind support → image non-empty → refuse-
without-docker + resolve-image → capability/secret resolve → capacity/slot
→ worktree → log) is unchanged, with the fourth guard now also carrying
secret resolution and the tmpfs mount setup happening immediately after it
succeeds, still before a worktree is made or a log opened. `Bound`'s
`into_sandbox_and_mounts()` output feeds `run_confined` directly; the mount
population and its 0600 files under `slot_dir` are torn down in the same
place the worktree already is (best-effort, reported not failed, matching
existing behavior). On a capability/secret refusal, `ci_exec` returns the
same zero-cost `capability_refusal` shape as today, now naming whichever of
capability/secret was missing.

A new module, `crates/ci/src/workflow.rs`, closes the first named gap: it
runs `CiSection.workflow: Vec<CiStep>` as one chain of run steps on the
forge-flow driver (the one engine for CI since design step 13, see
`architecture.md`), builds one `BoundRequest` per step, and runs each through
the existing `RunExecutor` — the same enforcement point
`ci_command`-desugared single steps already go through, not a parallel path. **v1 executes `ci.workflow` steps strictly sequentially,
inside one `ci_exec` invocation, holding one worktree/slot for the whole
workflow's duration.** This is a real, stated architectural choice, not an
oversight: `CiStep` carries no `needs:` today, and true DAG fan-out for
workflow steps depends on scheduled (`needs:`) mode landing per
`statemachine-dsl-unification.md` phase 3, which is not built. Making
`ci.workflow` a de facto third scheduling mode by inventing ad hoc
parallelism here is exactly the outcome that document exists to prevent.
Sequential-single-slot is a stated interim restriction, sized for short
glue/admin workflows (a handful of steps), not a substitute for parallel CI
fan-out — anything wanting real parallelism stays on today's path
(independent flows/steps each getting their own `ci_queue` entry). Once
phase 3 lands, `ci.workflow` should be revisited to desugar into a scheduled
flow (each step its own queue entry, chained by inferred `needs:`) so it
gets a slot each, matching today's one-step-per-slot capacity model instead
of this interim one-slot-per-workflow shape; that revisit is not part of
this proposal (see [Open questions](#open-questions-and-risks)).

`worker.rs`'s claim-outcome contract for a post-claim capability/secret
refusal: the claim is released (not held), **no** `StepResultFile` is
written, so another node — one that might actually hold the grant — can
claim and try; the refusal reason is written to that node's local JSONL log
only. This means a step nobody's fleet grants anything for thrashes
silently around the fleet with no terminal, operator-visible state, which
is a real gap this proposal does not fully close — see
[Open questions](#open-questions-and-risks) for the fleet-visibility
mechanism it's missing.

## How workctl gets rebuilt on top of it

Mostly, it doesn't change. workctl already links `forge-ci` for exactly
`run` steps and calls through `RunExecutor` for them; once step 2 below
ships, every `run` step workctl dispatches automatically gets sealed
`Bound` resolution, the tmpfs secret delivery, and output scrubbing with
zero workctl-side code change, the same way it picked up the original
`network` capability grant — and, once step 4 in the phased migration path
ships, the proxy-mediated, destination-scoped egress that grant now means —
without workctl needing to know `flowd` exists.
`prompt` steps are explicitly untouched: per the resolved contradiction
above, prompt-step secrets are cut from this proposal's scope entirely, so
workctl gains no new direct dependency on `bound.rs` and no new call site.
workctl's existing subprocess boundary to `forgectl` (`governance.rs`'s
five call sites, and `merge-feature`'s self-grant of `gate`) is
an unrelated mechanism — a different gate, for a different purpose
(gating forgectl's own subcommands, not step confinement) — and this
proposal does not touch it.

## Phased migration path

Each step ships independently and leaves the tree green; no step depends on
a later one landing to be correct on its own.

1. **Scaffold `bound.rs` in `crates/core`.** Rename
   `container_capability.rs`, port `resolve()`'s logic (seal `Bound`'s
   constructor, private fields, no public `Granted` equivalent), add
   `Image`/`DockerArg` capability variants and their branches in `Bound`
   construction, port the existing tests unchanged. Purely additive — no
   caller switched yet, so nothing observably changes.
2. **Switch `RunExecutor` to `bound::resolve_bound`.** Move
   `sandbox_for_step`/`apply_granted_capabilities` bodily into `Bound`'s
   construction. This single commit changes the confinement enforcement
   path for both forgectl (`ci-exec`/`ci-worker`) and workctl's flow engine
   at once, since both already go through this one seam — that blast radius
   is the point of naming it here rather than letting "pure refactor" imply
   low stakes. Required before merge, not optional: (a) the existing
   capability test suite passing, (b) two new regression tests — a step
   with a granted capability but no container, and a step with a partially
   granted capability set, both must still refuse — and (c) a defeat run:
   temporarily revert the refactor and confirm the pre-existing tests
   actually fail, so "tests pass unchanged" is demonstrated, not assumed.
3. **Secrets.** Add `secrets: Vec<String>` to `FlowStep`/`CiStep`
   (`parse.rs`, `config.rs`), `secret_grants: Vec<SecretGrant>` (with
   mandatory `project:`) to `GlobalConfig`, extend `resolve_bound` to
   enforce capabilities and secrets as one combined all-or-nothing set, add
   the tmpfs mount delivery path, add output scrubbing at the JSONL-append
   and `RunOutput::value()` boundary for any step with non-empty
   `secret_mounts`, and fold `capabilities`+`secrets` into
   `ci_workflow_hash()`. Two things ship as explicit sub-tasks of this step,
   not left implicit: `worker.rs`'s peer-store candidate fold must skip and
   log a single record it fails to deserialize (a newer `secrets:` field
   from a peer running ahead) rather than fail the whole fold — verify
   today's behavior first, since this is required either way; and the
   rollout itself needs an operator-facing runbook line, not just a code
   comment: **every node must be upgraded past this step before any project
   commits a flow or `ci.workflow` using `secrets:`**, because
   `deny_unknown_fields` means an older node hard-refuses to parse that
   record at all, and this proposal does not add a schema-version escape
   hatch for it (see [Open questions](#open-questions-and-risks) — this is
   flagged as a real, unresolved gap, not solved here).
4. **Network egress.** Extend `Bound`'s construction (the
   `apply_granted_capabilities` successor) so a granted `network` capability
   also requires a matching `NetworkGrant`, sets `cfg.network` to the
   operator-configured egress-only docker network instead of the literal
   `"bridge"`, and pushes `HTTP_PROXY`/`HTTPS_PROXY` into `docker_args` as
   literal env — the same idiom `docker_argv` already uses for the private login `HOME`.
   Add `network_grants: Vec<NetworkGrant>` to `GlobalConfig`
   (`GLOBAL_SECTIONS`-only, same layer as `capability_grants`). Ships with
   an operator-facing runbook line of its own, distinct from step 3's
   secrets rollout note: an operator upgrading past this step who already
   had `capability_grants: [{capability: network}]` configured will see
   every previously-granted step start refusing with a missing-`NetworkGrant`
   error the moment they upgrade, until they add a matching `network_grants`
   entry — a deliberate fail-closed migration (a step that used to get
   unrestricted bridge access does not silently keep it), not a bug, but an
   operator-visible break that has to be called out plainly rather than
   discovered. `crates/sandbox/src/lib.rs` (`effective_network`,
   `docker_argv`) needs no code change at all — see
   [Network egress](#network-egress-from-all-or-nothing-to-destination-scoped).
5. **`ci.workflow` executor.** `crates/ci/src/workflow.rs` per
   [How forgectl gets rebuilt](#how-forgectl-gets-rebuilt-on-top-of-it),
   sequential/single-slot, documented as an interim restriction pending
   scheduled mode.
6. **(Not in this proposal.)** Per-step prompt-step secrets, and any
   workctl-direct dependency on `bound.rs`, are cut — see
   [Non-goals](#non-goals). If a concrete need for prompt-step credentials
   shows up later, it gets its own proposal once workctl has some
   confinement primitive for vendor calls to hang the same refuse-before-
   spawn discipline on; pre-wiring a dependency edge for that now, before
   it exists, is exactly the kind of premature scope this document is
   trying not to repeat.

## Alternatives considered

| Option | Why it lost |
|---|---|
| **Standalone `forge-flowd` crate** (the design this document started from) | *Reopened 2026-09-03: a daemon must be its own binary, so `crates/flowd` now exists — see the revision section.* Original reasoning: Its own first migration step was a verbatim port with no behavior change — evidence the abstraction wasn't earning a new compilation unit. Both named gaps close entirely inside `crates/core`/`crates/ci`; a third crate adds a sync burden across three crates for a boundary the sealed type gets for free with a private constructor. Superseded by extending `bound.rs` in place, above. |
| **Per-node standalone daemon / supervisor with a status socket** | *Reversed in part 2026-09-03: the daemon is adopted (see the revision section); the status socket is still rejected.* Original reasoning: Directly contradicts multimaster-forge.md's explicit "no daemon, no API" stance and its stated preference for pull-based, isomorphic nodes over any central or per-node service surface. Its docker-label-plus-`docker ps`-reconciliation idea for `worker.rs`'s slot-peek race is genuinely worth having — kept on the shelf as a separately scoped fix (see [Open questions](#open-questions-and-risks)), deliberately decoupled from this decision. |
| **"Embedded flowd" (module + optional in-process supervisor relocating `worker.rs`'s loop)** | The resolution logic is what this proposal keeps; the optional supervisor wasn't justified by either named gap and is exactly the kind of feature that drifts toward daemon shape over time. Its explicit written non-goal — never let the optional supervisor grow a status socket "just for observability" — is adopted here as a standing guard regardless. |
| **Journal / `JournalingRunner` (decorator over `AttemptStepRuntime`, `ExecutionRecord`/replay)** | Solves execution-outcome durability, a different problem (that's `workctl-resumable-workers`' problem, not this one). If a journaling capability is ever built, it should coordinate with that specced feature up front rather than land independently — noted, not built here. |
| **Reuse forgectl's env-var capability gate for secret/capability grants** | Already rejected for capabilities, for a reason that applies identically to secrets: that gate reads the *current process's own* environment, reachable by a step running inside the very container it's meant to bound. Never reconsidered. |

## Open questions and risks

Carried forward honestly rather than papered over — some are mitigated
above, none are fully closed as of this proposal's original writing.

**`flowd-adoption` audit, 2026-09-08.** Each bullet below carries a
`**2026-09-08:**` annotation checking it against the code actually shipped
by the seven merged features, not against what a feature's name suggests it
might have done. One (the tmpfs mount review) is resolved with a cited
fix; one (the proxy's own access log) is resolved for the now-default
self-provisioned code path and still open for an explicit bring-your-own
override; the remaining eight are genuinely still open — no shipped feature
closes them, and this audit does not pretend otherwise. `daemon.md` §13 carries its
own, overlapping "Open questions" list (written after the daemon design
settled) — where the two disagree or one names something the other doesn't,
that is noted inline.

- **No forward-compat story for new committed-YAML fields.** `secrets:`
  (and, in principle, any future field on `FlowStep`/`CiStep`) breaks
  parsing outright on a node running an older binary, because `parse.rs`
  uses `deny_unknown_fields` and there is no format-version field on a flow
  or `CiStep` today. This proposal mitigates it with an operational runbook
  step (upgrade the whole fleet before adopting `secrets:`) and requires
  `worker.rs`'s candidate fold to skip a bad record rather than abort the
  whole fold, but does not add a real schema-version mechanism. That
  mechanism, if built, is fleet-wide infrastructure (closer to
  `forge-protocol-version`) and belongs in its own proposal, not bolted
  onto this one as a side effect of adding one field.
  **2026-09-08: still open.** `daemon.md` §11 lists this explicitly as out of
  scope ("A schema/format-version mechanism for `secrets:` on committed
  YAML... the rollout rule stands"); no shipped feature adds one. The
  runbook-only mitigation did ship (`daemon.md` §5.1's "Upgrade note —
  every node must upgrade past `flowd-secrets`..."), and `worker.rs`'s fold
  does skip a bad record rather than abort (`crates/core/src/ci_queue.rs`
  `candidates_with_diagnostics`, `crates/ci/src/worker.rs` `run_once`) — but
  that is the mitigation this bullet already named, not a resolution of it.
- **No fleet-wide grant visibility or revoke-everywhere.** Grants are
  correctly node-local (never synced), but that means "does anyone on the
  fleet grant capability/secret X" has no answer today short of SSHing into
  every node and reading its config by hand — and the stakes for a leaked
  credential are categorically higher than for a leaked `network` grant. A
  local-only `forgectl node show --grants` is a cheap first step; a
  fan-out version is blocked on peer roster/discovery (multimaster §7,
  not implemented). Revocation has the same gap in the other direction: an
  operator responding to a compromised secret has to know and hand-edit
  every node that might hold the grant.
  **2026-09-08: still open.** `daemon.md` §11 lists "Any cross-node
  behaviour: grant registry, remote grant query, revoke-everywhere, peer
  discovery" as explicitly out of scope; none of the seven shipped features
  touch it. `forgectl node show --grants` (the "cheap first step" this
  bullet names) was not built either.
- **tmpfs mount review is not exhaustive.** The design moves secret values
  out of `docker inspect`'s `Config.Env`, but the `Mounts` entry itself
  (destination path, tmpfs type) is still visible to `docker inspect`;
  nothing in the mount's *path* should ever encode the secret's value, only
  its name, but this proposal has not had an independent security pass
  confirming that end-to-end, and one is required before this ships, not
  assumed from the design description.
  **2026-09-08: resolved.** `flowd-secrets` made the independent security
  pass a merge gate (its own acceptance criterion 9, "not a note to carry")
  and recorded its findings in the feature's checklist evidence
  (`forgectl show-feature flowd-secrets`). It confirmed the mount *path*
  never encodes a value — `crates/flowd/src/secrets.rs::write_secret_dir`
  names each file only `dir.join(&secret.name)` — and it found and fixed two
  real gaps before merge: the per-run directory was `0700`-flowd-owned,
  which would make a granted secret unreadable by the confined container in
  a genuine separate-uid install (fixed to `0711` while mounted, each file
  staying `0400` chowned to the caller only — `crates/flowd/src/server.rs`
  around the `write_secret_dir` call); and `write_secret_dir`'s chown needs
  `CAP_CHOWN`, which `flowd.service` did not grant (fixed:
  `AmbientCapabilities=CAP_CHOWN`/`CapabilityBoundingSet=CAP_CHOWN` added,
  documented in `daemon.md` §5.1's "Operator note"). One narrower finding
  from that same review was documented, not code-fixed, and stays open: the
  confined container's `--user` is derived from the worktree's owner
  (`forge_sandbox::docker_argv`'s `owner_of(workdir)`), not directly from the
  `SO_PEERCRED` uid `write_secret_dir` chowns to — nothing asserts the two
  agree, so a caller whose worktree isn't self-owned would silently get a
  container that cannot read its own granted secret (fail-closed, not a
  leak, but unverified by any test). `daemon.md` §13 also separately still
  lists "The independent security pass on §6.4" as required "before
  `flowd-secrets` ships" — read that as the day-one gate that was met, not a
  sign the gap remains.
- **`worker.rs`'s slot-peek race stays open.** A local capacity peek before
  `ci_exec`'s own real acquire leaves a window where a slot fills between
  the two; the shelved docker-label/`docker ps` reconciliation idea (from
  the daemon alternative) is the likely fix, deliberately not part of this
  proposal.
  **2026-09-08: still open.** No shipped feature touches `worker.rs`'s
  capacity peek. flowd's own startup reconciliation
  (`crates/flowd/src/reconcile.rs`, `docker ps --filter label=flowd.run`)
  is a real, shipped instance of the same *kind* of mechanism this bullet
  names as "the likely fix" — but it runs once, at flowd startup, to clean
  up after a crash, not on every claim to close this race. Not the same
  fix; noted so a future reader doesn't mistake one for the other.
- **Post-claim refusal has no terminal, operator-visible state.** This
  proposal's claim-outcome contract (release, don't record, log locally)
  avoids stranding a claim, but a step nobody's fleet grants anything for
  will thrash silently around every node forever with nothing surfacing
  that fact to an operator short of reading logs on every node.
  **2026-09-08: still open.** flowd's run ledger (`daemon.md` §7.3,
  `~/.local/state/flowd/log/runs.jsonl`) records completed runs for `merge-feature`'s
  own gate check, and the gate audit log records gate requests — neither is
  a record of a *claimed-then-refused-for-lack-of-grant* run step, which is
  what this bullet is about. `worker.rs`'s claim-outcome contract (release,
  don't record, log locally) is unchanged.
- **Orphaned containers on a mid-step crash.** If `ci_exec` crashes after
  the tmpfs mount is populated and the container started, but before
  teardown, the mount lives as long as the container does — bounded by the
  container's own lifecycle, not by `forgectl`'s, and cleaned up the same
  best-effort way the worktree/slot cleanup already is. Accepted as
  consistent with existing behavior elsewhere in `ci_exec`, not newly
  introduced by this proposal, but worth naming.
  **2026-09-08: narrowed, not closed.** The daemon shape moved "which
  process can crash mid-run" from `ci_exec` to flowd itself, and flowd does
  have a real, tested fix for *that* crash: `crates/flowd/src/reconcile.rs`,
  called from `main.rs` before the socket ever accepts a connection, removes
  every `flowd.run`-labeled container and empties `run_root` on the next
  start (`daemon.md` §8). The residual window this bullet named — between
  the crash and the next start — still exists exactly as described, now
  scoped to flowd's own crash rather than `ci_exec`'s. A different, newly
  named gap surfaced by `flowd-secrets`'s own security review (see the
  independent-security-pass bullet above) is *not* covered by this
  mechanism at all: a **client** disconnecting mid-run, with flowd itself
  staying up, does not kill the container or write an `aborted: true`
  ledger line — nothing in `crates/flowd/src/server.rs` reacts to that case
  today, despite `daemon.md` §8 naming the behavior. Carried forward as its
  own open item, not merged into this one.
- **`ci.workflow`'s sequential-single-slot restriction is explicitly
  interim.** Whether it's acceptable as a long-term shape or needs
  scheduled (`needs:`) mode before real adoption is an open call, deferred
  to phase 3 landing.
  **2026-09-08: still open, and shipped exactly as interim.**
  `flowd-ci-workflow-executor` built `crates/ci/src/workflow.rs` to walk
  `ci.workflow` sequentially inside one slot, by design — its own module doc
  comment states the restriction is deliberate, not an oversight, "pending
  scheduled (`needs:`) mode... which is not built." Phase 3 of
  `statemachine-dsl-unification.md` has not landed, so this call is exactly
  as open as it was at proposal stage.
- **Granting `network` and a secret to the same step still has no added
  friction, though the egress work above narrows the blast radius.**
  `resolve_bound`'s combined-set check is per single request; nothing here
  flags or reviews the specific combination of a step that requests both.
  Before [Network egress](#network-egress-from-all-or-nothing-to-destination-scoped),
  that combination was a direct exfiltration path to anywhere on the
  internet; after it, exfiltration is bounded to whatever destinations the
  matching `NetworkGrant` allows — typically operator-trusted package
  registries, not an attacker-controlled endpoint, which meaningfully
  shrinks but does not close the risk (a secret value can still ride along
  in a request to an *allowed* destination — a query string or header sent
  to `github.com`, say — and reach whatever is watching that side of a
  legitimate service). Left as an accepted, reduced risk at proposal stage —
  revisit if it's ever exploited or an operator asks for the friction.
  **2026-09-08: still open.** `crates/flowd/src/server.rs`'s
  `resolve_run_step` runs capability, secret and network resolution as one
  combined set (per `flowd-secrets`'s own criterion 3), but nothing flags,
  logs, or adds friction to the specific combination of a granted secret
  plus a granted `network` on the same step. No shipped feature adds this.
- **The proxy's own access log is a new place a secret can leak, and this
  proposal does not scrub it.** The output-scrubbing step in
  [Secrets](#secrets-not-the-same-shape-as-capabilities) only reaches
  captured stdout/stderr; a proxy access log is a third sink, outside
  `Bound`'s output and outside this repo's own logging, that nothing here
  touches. SNI-based relaying bounds this for HTTPS (the proxy only ever
  sees a hostname), but a plain-HTTP request — or an operator who chooses
  to run the proxy with TLS termination instead of SNI-peeking, which this
  design does not require but also cannot prevent — that embeds a secret in
  a URL's query string lands that value, verbatim, in the proxy's own log
  with nothing redacting it. Genuinely unresolved; the mitigation this
  document can honestly offer is operational (recommend query-string-free
  auth for anything a granted step talks to, keep the proxy on SNI-peek
  rather than termination), not a code fix.
  **2026-09-08: resolved for the shipped default path; still open for an
  explicit bring-your-own proxy.** `flowd-network-egress-self-provisioned`
  made flowd's own proxy the default (`network_grants[].proxy` now optional;
  omitted means flowd's own proxy). That proxy's logging is genuinely
  scoped by construction, not by discipline at each call site:
  `crates/flowd/src/proxy.rs`'s `log_decision` is documented as "the *only*
  place in this module that writes a log line," and it is called with
  nothing but a bare hostname and an allow/deny verdict — never a path or
  query string, for either the HTTPS (SNI-peek) or plain-HTTP path, since
  the function signature itself has no parameter to carry one. For an
  operator's own explicit `network_grants[].proxy` override, this proposal's
  original finding stands unchanged: that proxy's access log is entirely the
  operator's own infrastructure, outside anything flowd controls or scrubs.
  `daemon.md` §13 draws the same split.
- **True per-step destination scoping, not just per-step network *access*,
  needs container-identity plumbing this proposal does not build.** A
  `NetworkGrant`'s `allow` list is enforced by whichever `proxy` address it
  names, and that proxy's ACL is static, keyed to the address, not to which
  container is asking. Two steps granted different `NetworkGrant`s that
  happen to share a `proxy` value get the same enforced allowlist regardless
  of what each grant's `allow` field claims — differentiated enforcement
  requires either separate proxy listeners per distinct policy (the
  operating model this proposal assumes, and the reason `NetworkGrant`
  carries a `proxy` field rather than assuming one shared front door) or
  per-container ACL keyed to a container's address, allocated and written
  before that container's first connection — a real mechanism, not sketched
  here, and not required for the common case (an operator running one
  policy per distinct set of trusted destinations, on its own proxy
  listener) but worth naming as the wall this design hits if an operator
  wants many fine-grained, dynamically-different per-step policies sharing
  one proxy process.
  **2026-09-08: still open — restated, not solved, by the shipped
  self-provisioned proxy.** flowd's own proxy (`flowd-network-egress-self-provisioned`)
  is one proxy process per node, not one per `NetworkGrant` policy; `daemon.md`
  §13 says so explicitly ("Still true for flowd's own self-provisioned
  proxy: it is one proxy per node, not one per step, unless a future
  revision gives each distinct `NetworkGrant` policy its own proxy
  instance"). No container-identity plumbing was built.

## Non-goals

- ~~No new process, listener, socket~~ — **superseded 2026-09-03**, see
  [Revision: flowd is a daemon](#revision-2026-09-03-flowd-is-a-daemon).
  What survives of this bullet: no status/observability API, now and not
  later; flowd's socket takes `RunStep` and `Gate` requests and nothing
  else. If a future revision adds a status endpoint, that is the signal
  something has drifted.
- No prompt-step secrets in this proposal (see the resolved contradiction in
  [Secrets](#secrets-not-the-same-shape-as-capabilities) above, cut in
  phased migration step 6, "Not in this proposal"); no workctl-direct
  dependency on `bound.rs`.
- No fleet-wide grant registry, remote grant query, or revoke-everywhere
  mechanism — flagged under Open questions, not built here.
- No schema/format-version mechanism for committed YAML — the `secrets:`
  rollout is handled by an operational runbook step in this proposal, not
  a new versioning primitive.
- ~~No change to the capability variable or workctl's `merge-feature` self-grant~~ —
  **superseded 2026-09-03**: the `gate` family moves behind flowd
  (`flowd-gate-authority`); `spec`/`plan`/`replan` stayed on the variable
  until they were removed on 4 November 2026.
- No fix for `worker.rs`'s slot-peek race — tracked as a separate, shelved
  idea, not this proposal's problem.
- No GitHub Actions secrets-store integration, `uses:`-shim secret
  handling, or cross-node secret/cache sync — consistent with the
  repo-wide "Actions-shaped, not Actions-compatible" restraint.
- No proxy implementation shipped by this proposal — an operator runs their
  own (Squid, nginx, Envoy, or a small purpose-built SNI-peek proxy); this
  proposal specifies the contract (`HTTP_PROXY`/`HTTPS_PROXY` env, the
  egress-only docker network, what a `NetworkGrant` names), not a binary.
- No content inspection or DLP through the proxy — SNI-based allowlisting
  only, deliberately not full TLS interception; see
  [Network egress](#network-egress-from-all-or-nothing-to-destination-scoped).
- No per-connection or per-container dynamic destination allowlisting — a
  `NetworkGrant`'s `allow` list is documentary, enforced once, statically,
  in the proxy's own config for the `proxy` address it names, not pushed or
  reconciled by `resolve_bound` at run time; see Open questions.

## Revision: 2026-09-24 — v2 platform qualification and deployment boundaries

Following the `flowd-v2-platform-qualification` milestone, flowd formalizes cross-platform
client qualification and defines an honest deployment support matrix:

1. **Client Portability vs Authority Qualification**:
   Native `forgectl` and `workctl` client binaries build and run natively on Linux, macOS,
   and Windows, connecting to a Linux execution authority over server-authenticated TLS/TCP.
   Qualifying client binaries does not imply or claim native macOS or Windows daemon/authority support.
2. **macOS Docker Desktop Ownership Boundary**:
   Under Docker Desktop on macOS, the Docker daemon runs inside a VM owned and administered by
   the desktop user. Because any desktop user process can inspect containers, execute commands,
   or read bind-mounted secrets, local macOS daemon execution is bounded to Developer mode;
   claims of an Isolated Local Authority on macOS remain unsupported.
3. **Windows Local Authority Requirements**:
   Native Windows flowd service management, Job Object process group tracking, and isolated
   Windows container runtimes require independent OS adapters and evidence, remaining unsupported today.
   WSL2 guest environments are classified strictly under Linux platform qualification, not native Windows.
4. **Deliberate Loopback and Container Network Isolation**:
   Loopback bindings enforce explicit IPv4 (`127.0.0.1`) and IPv6 (`::1`) handling and forbid wildcard
   (`0.0.0.0`, `::`) bindings. Containerized steps receive explicitly reachable bridge endpoints and scoped
   child credentials; controller credentials are never forwarded wholesale, and administrative enrollment
   routes are absent from worker-facing surfaces.
5. **Service Management vs Lazy-Start**:
   Developer lazy-start is restricted to local loopback developer workflows. An isolated service starts
   strictly through trusted service management (`systemd`) from installed immutable executables.
   External authorities and caller-selected writable binaries from repository checkouts are never auto-spawned.
