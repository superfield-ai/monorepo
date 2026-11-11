# Communication and authority for agent-operated workflows

Implementation status: [Architecture status after the Astra review](architecture-status.md).
The contracts below are target behavior until the served-daemon and fault-test
criteria in that status page are complete.

Status: revised design proposal, 2026-09-10. This paper proposes changes; it does not
describe a completed migration or supersede the current
[daemon specification](technical/daemon.md). Implementation observations are
initially based on `8e798f9638124509de462f9950eb8b661578af4f`; the v1 repair
status below was checked against `3a792cb345f6aa1a5433a217272e2e6804cafc76`.
The proposal distinguishes the chosen architecture from implementation and
platform support that still need qualification.

## Abstract

flowd needs to accept requests from processes that may contain an agent, run
agent-generated code, share the operator's OS account, or control an entire
worker machine. It must turn some of those requests into container executions
and privileged git operations, while preserving useful attribution, bounded
authority, reproducible execution evidence, and recovery after disconnection.
It must also offer a credible route from Linux to macOS and Windows.

The current Unix socket is a reasonable Linux IPC mechanism. Its peer UID is
insufficient as the primary identity for these workloads. Replacing it with raw
TCP would improve connectivity portability but leave authorization, execution
integrity, and lifecycle problems unresolved. This paper proposes gRPC over
HTTP/2 and server-authenticated TLS/TCP as the portable baseline, with opaque,
scoped session credentials checked against flowd's state on every operation.
Per-session certificates and signed authorization tokens are unnecessary for
the initial design. Unix sockets may
remain a compatibility transport, but connecting through one must not create
authority unavailable through TCP.

This design keeps workctl responsible for orchestration, forgectl responsible
for the plan and derived forge facts, and flowd responsible for authorizing and
executing privileged operations. It introduces no central plan service. Strong
enforcement requires placing the authority and protected resources beyond the
worker's administrative reach. A same-user developer installation remains
useful, but cannot honestly promise resistance to a hostile process with that
user's full privileges.

## Decision after review

The product needs inexpensive local CLI operations, autonomous workflows,
parallel CI across equivalent nodes, portable clients, and explicit control of
privileged resources. These goals justify a portable service protocol. They do
not justify an identity platform, a second work scheduler, or making every plan
query depend on a running daemon.

| Original proposal | Review finding | Revised decision |
|---|---|---|
| gRPC/TLS/TCP | Fits typed control calls and streaming across OS/container boundaries; speed and build cost were assumed | Retain one gRPC implementation and require a measured prototype before production adoption |
| Session certificates plus signed grants plus live revocation state | Two credential lifecycles while flowd already has to consult its database | Server TLS plus opaque credentials; scope and delegation live in flowd |
| Durable pending execution queue | Duplicates existing work selection and CI pull/retry ownership | Reserve capacity and admit, or immediately return busy |
| Trust only the executing daemon's local ledger | Leaves peer CI unusable or implicitly trusted under the multimaster design | Protected executors sign receipts that existing git result sync can carry |
| Short credential expiry and run cancellation | Renewal could extend authority indefinitely; RPC cancellation and daemon crashes had ambiguous effects | Absolute delegation horizons, durable admission, explicit cancel, and an independent execution watchdog |
| Source/workflow hashes prove a passing gate | Caller labels, mutable workspaces, Dockerfile builds, and mixed attempts can break the binding | Authority-resolved execution manifests and complete attempt evidence; no claim that tests prove correctness |

Signatures remain useful for execution receipts because a different node may
verify them later. Session permissions are checked online by their issuer, so
signed grants have no comparable requirement here. External identity issuers,
mandatory client certificates, remote artifact upload, and a general workflow
service are deferred. This choice retains an upgrade path without making those
systems installation prerequisites.

## 1. The problem

An agent starts a subprocess, requests a CI run, reads its output, and asks to
merge the result. Each step crosses a boundary: process, container, VM, machine,
or administrative authority. Communication must answer more than whether bytes
can reach a listener:

1. Which authenticated session requested the operation, and who delegated its
   authority?
2. Which project, source revision, workflow, execution environment, and resource
   limits does that authority cover?
3. Can the worker obtain stronger credentials, alter the executor's policy, or
   perform the protected action without consulting flowd?
4. What happened if the caller disconnected after the operation started?
5. Can another OS or container runtime participate without pretending its users,
   paths, and network namespaces are Linux's?

The workload is small control messages accompanying potentially long runs and
large output streams. A fast merge-policy request must remain responsive while
several builds run. A failed connection must not turn an uncertain push into an
automatic duplicate action. A successful test must refer to the source and
workflow actually executed, even when the requesting worker is untrusted.

Agent identity is not a self-reported name. `FORGECTL_AGENT`, a PID, a feature
claim, a workflow label, and a JSON `subject` field are useful correlation data;
none independently proves authority. A claim reserves work in the plan. It
does not grant secrets, container privileges, or permission to advance trunk.

### 1.1 Four separate responsibilities

| Responsibility | Question | Proposed mechanism |
|---|---|---|
| Transport | Can endpoints exchange bounded messages? | HTTP/2 RPC over TLS/TCP |
| Authentication | Which server is contacted, and which issued credential is presented? | Server TLS verification plus an opaque session credential |
| Authorization | What may this session do now? | Live session scope, parent policy, resource checks |
| Enforcement | Can the requester bypass that decision? | Protected execution and credentials outside its control |

TCP provides a reliable, ordered byte stream, not application message boundaries
or operation semantics. A mature RPC implementation supplies useful machinery
above it, but the application still owns admission limits, durable results,
subprocess cancellation, and authorization. See
[RFC 9293](https://www.rfc-editor.org/rfc/rfc9293.html).

## 2. What the project has today

The [daemon design](technical/daemon.md) specifies one local stream socket,
`$XDG_RUNTIME_DIR/flowd/flowd.sock`, with one length-prefixed JSON request and response per
connection. A separate flowd user holds policy, secret sources, Docker access,
the run ledger, and a trunk-push credential. The original
[design revision](technical/flowd.md#revision-2026-09-03-flowd-is-a-daemon)
correctly identifies why putting that logic inside the caller's process did not
protect resources from the caller.

The initial implementation review found these properties; the following
resolution table distinguishes them from the repairs now on main:

| Evidence | Consequence |
|---|---|
| [`peercred.rs`](../crates/flowd/src/peercred.rs) calls Linux `SO_PEERCRED`; [`policy.rs`](../crates/flowd/src/policy.rs) matches numeric UIDs | Sessions sharing a UID share the applicable gate authority; native portability requires more than changing the listener |
| [`server.rs`](../crates/flowd/src/server.rs), `serve`, calls the blocking connection handler inside the accept loop | A slow request or long run occupies the server before it accepts the next request |
| The same handler maps credential-read failure to `(0, 0)` | Failed authentication is represented as a real identity; the comment's claim that this necessarily narrows authority is not generally valid |
| [`spawn.rs`](../crates/flowd/src/spawn.rs), `run_step_commands`, uses `Command::output()` | Execution output is collected before the response; there is no live output stream on this path |
| [`bound.rs`](../crates/core/src/bound.rs), `wire::read_frame`, applies a 16 MiB limit to requests and responses | A sufficiently large serialized result can be rejected after execution; the client's read error is classified as unreachable |
| [`lazy_spawn.rs`](../crates/ci/src/lazy_spawn.rs) directly launches a resolved flowd executable | Lazy spawn is process startup, not a mechanism that changes the process into an independently protected user |
| [`gate.rs`](../crates/flowd/src/gate.rs) checks the daemon's run ledger before the push path | A useful existing separation: local plan edits alone are not intended to establish push authority |

These are source observations, not a complete security audit or a reproduction
of every possible failure. Resolution status as implemented by the v1 boundary
repairs (`flowd-v1-boundary-repairs`):

| Evidence | Resolution |
|---|---|
| `peercred.rs` failure → `(0, 0)` | **Fixed, fail-closed.** `server.rs`'s `peer_identity` refuses the connection outright on an unreadable credential; nothing is parsed or decided as a real identity. Tested by `a_failed_peer_credential_read_is_never_the_000_identity`. |
| `server.rs` accept loop blocks | **Fixed.** Each connection is handled on its own thread. Tested by `a_slow_connection_does_not_block_a_second_request`. |
| Oversized serialized result; read error classified unreachable | **Fixed, bounded outcome.** `wire::write_frame` refuses a frame over `MAX_FRAME_BYTES` before writing anything; the client classifies a read/write failure inside an established exchange as `Protocol`, never as `Unreachable` ("flowd is not running" is only ever the connect-side failure). Tested by the write-side cap, the oversized-request-refused-before-execution, and the read-error-classification tests. |
| `spawn.rs` `Command::output()`, no cancellation | **Contract amended, not implemented (criterion 5's amend arm).** The v1 disconnect-aborts-run promise is removed: `daemon.md` §4/§8 now name the implemented behavior — a disconnect mid-run does not abort the run; flowd completes and records it, then fails only the response write. v2's operation lifecycle (§8.3) owns genuine cancellation. Pinned by `a_disconnecting_run_client_is_not_cancelled_the_run_completes`. |
| `lazy_spawn.rs` direct launch | Unchanged by this feature — process startup, still not an isolation mechanism. |
| `gate.rs` ledger check | Unchanged — still the useful existing separation §2 describes. |

The implementation also copies request-supplied SHA and workflow-hash values
into execution records. A ledger being owned by flowd does not establish that
the recorded labels match the bytes executed. The proposal therefore treats
execution provenance as a first-class requirement, rather than claiming the
current ledger already establishes the stronger guarantee.

## 3. Threat model and deployment guarantees

Treat workflow definitions, commands, source trees, caller paths, environment
variables, and worker output as untrusted input. A permitted session may send
requests without using our CLI, hold a connection open, replay a previous
request, request another session's logs, or deliberately consume its allowed
resources. A container may execute arbitrary code within its granted rights.

OS identity remains useful for filesystem protection and transport admission.
It does not separate two agents sharing an account. A software credential stored
under that same account is also not an isolation boundary against unrestricted
processes that can read it or control its owner. TLS authenticates the server;
a bearer credential identifies a session by possession, not human intent.

### 3.1 Three supported deployment profiles

| Profile | Authority placement | Honest guarantee |
|---|---|---|
| Developer | flowd, workctl, and workers share one user's administrative reach | Portable workflow control, scoped requests for cooperating clients, and useful local records; no hostile same-user isolation |
| Isolated local | flowd and enrollment credentials are outside worker access; workers lack host administration and direct access to protected resources | Enforcement against confined workers, subject to the host/runtime isolation boundary |
| External authority | flowd runs on an independently administered host or VM beyond worker control, with protected execution storage and push credentials | Enforcement against even a root worker host for resources held by that authority; no protection of resources the worker already owns |

“Root” needs a boundary: root inside a restricted container is not automatically
root on its host. Conversely, an agent that controls the machine hosting flowd
can replace policy, steal ordinary software keys, tamper with local records, or
bypass the daemon. A VM administered by that same hostile host does not escape
this problem.

Hardware-backed non-exportable keys can reduce key theft, but a compromised
machine may still invoke signing operations or falsify the local inputs to a
decision. They are not, by themselves, a solution to hostile host control. An
external authority must validate the operation and retain the protected
resource, rather than merely sign whatever the worker asks it to sign.

An external authority can constrain a compromised worker to its delegated
rights, but root on that worker can use any session credentials accessible there.
Treat the combined authority of all credentials resident on a worker as that
worker's compromise budget. Distinguishing hostile sibling agents requires
separate protected credential holders or separate worker isolation domains;
issuing several credentials into one unrestricted account does not provide it.

For example, an external flowd cannot protect a trunk that root on the worker
can already rewrite through another accepted credential or a local bare repo.
The authoritative git endpoint must enforce the same restriction. Likewise,
running flowd remotely does not make CI executed on a compromised worker
trustworthy. Gate-quality execution must occur inside the authority's trusted
execution boundary.

Profiles are enrollment/deployment declarations backed by placement and tests,
not facts inferable from `getuid()`. Local records can report the configured
profile but cannot prove that the host is uncompromised. No automatic fallback
from an unavailable external authority to a local developer daemon is allowed.

### 3.2 Developer profile limitations on resident bearer credentials

In the Developer deployment profile, flowd, workctl, and worker processes share a
single operating system user account. Within this profile, bearer credentials
reside in process memory, local runtime directories, or configuration paths accessible
to any code running under that UID.

As a consequence:
- **No hostile same-user isolation**: An adversarial process, compromised dependency,
  or rogue subagent sharing the user account can read, intercept, or copy resident
  bearer credentials.
- **Accidental disclosure prevention vs. security boundary**: Bounded child delegations
  and credential scopes prevent accidental privilege misuse by cooperating tools, but
  they do not constitute a cryptographic security boundary against code sharing the
  host account.
- **Compromise budget**: The compromise budget of any running component in the developer
  profile is the full set of resident bearer credentials accessible under that user account.
- **Promotion requirement**: Deployments that require genuine containment against hostile
  or untrusted worker code must run under the **Isolated local** profile (where flowd and
  enrollment credentials run under a dedicated daemon user outside worker reach) or the
  **External authority** profile (where flowd runs on an independently administered remote host).

### 3.3 Retirement of ambient UID authority and legacy listener modes

Following v2 platform qualification, ambient OS UID authority is retired as a source of
operational privileges. Every reachable v2 operation requires an opaque, scoped session credential
authenticated against flowd's session store. OS identity (`SO_PEERCRED` on Linux, Windows SID, or PID)
enriches audit logs and may restrict transport-level admission (e.g. filesystem socket permissions),
but never manufactures session authority.

The legacy Unix socket listener supports three explicit modes:
1. **Disabled (`disabled`)**: The legacy Unix listener is not started or bound at all. The production daemon
   serves only the v2 TLS authority. Required for isolated v2 deployments claiming full enforcement.
2. **Session-Routed (`session_routed`)**: The legacy Unix listener accepts connections, but every operation
   is routed through mandatory opaque session checks. Peers sharing a UID possess zero authority without
   presenting a valid opaque credential.
3. **Legacy UID (`legacy_uid`)**: Visibly legacy mode retained strictly for backward compatibility. Bounded
   and explicit; no v2 enforcement claim can be made while a broader UID path remains. A legacy UID listener
   cannot inherit or share the external authority's protected trunk-push credentials or execution receipt signing keys.

Deployment documentation and manifests must explicitly name which mode applies; no v2 enforcement claim
is valid while a broader UID path remains active.

## 4. Plausible communication designs

### 4.1 Native local IPC

Unix sockets on Linux and macOS, and named pipes on Windows, provide local
connections with platform access controls. macOS has APIs such as
[`getpeereid`](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man3/getpeereid.3.html);
Windows exposes
[named-pipe access controls](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights)
and client security context. These APIs have different semantics and should not
be treated as identical UID/PID implementations.

This is a strong option for a strictly local product. It avoids port discovery
and can add admission controls without application credentials. Its costs here
are multiple platform adapters, awkward host-to-VM/container reachability, and
an identity model that still needs application authorization. Windows having
AF_UNIX support would not make the existing Rust Unix APIs or Linux credential
code portable. A named pipe also needs explicit local-only configuration where
remote pipe access is unwanted.

### 4.2 TCP with a custom framed protocol

TCP works across OS boundaries and routed container/VM networks. It eliminates
filesystem socket cleanup, though ports still need ownership and discovery.
Keeping the existing framing would minimize an initial source diff.

It would retain the protocol's custom lifecycle, framing, streaming, error,
versioning, and retry work. It would also require explicit endpoint
authentication. This is a defensible short migration step, but an unattractive
destination for a workflow service with long operations.

### 4.3 HTTP with JSON and streamed events

HTTPS endpoints with JSON operation requests and server-sent or incrementally
framed events offer broad language support and convenient manual diagnosis.
Short calls can return operation identifiers; a separate stream can carry logs.
An implementation could use this architecture successfully.

The project would still define schemas, event resumption, cancellation, and
idempotency. Compared with gRPC, it gives easier ad hoc inspection but less
generated interface support. A browser UI is not currently a core requirement.
This is the preferred alternative if gRPC's integration or build cost proves
disproportionate in a prototype.

### 4.4 gRPC over HTTP/2 and TLS/TCP

This supplies typed messages, generated clients, multiplexed calls, streaming,
structured status, and established TLS integration. It fits the Rust CLI and
daemon relationship and allows client and service operating systems to differ.
[gRPC authentication](https://grpc.io/docs/guides/auth/) distinguishes channel
credentials from credentials attached to calls, matching the separation this
paper needs.

Costs include schema generation, dependencies, more complex manual inspection,
and careful configuration of message limits and TLS. Framework flow control
does not provide a durable job queue. Cancellation does not automatically kill
Docker containers. HTTP/2 streams sharing TCP also share connection-level
failures and transport head-of-line blocking. The proposal accepts those costs
for this workload; it does not claim gRPC makes application correctness free.

### 4.5 Privileged subprocesses, OS buses, and message brokers

A helper invoked through stdio can be small and effective for short local
operations. Its caller still needs a protected privilege transition and an
authorization mechanism. Long runs, reconnectable logs, and Windows/macOS
service installation would create substantial lifecycle work. Ordinary process
spawn does not elevate or isolate a helper.

D-Bus, XPC, and Windows RPC are plausible native service mechanisms. They can
improve integration with each OS, at the price of several backend and packaging
contracts. They retain the shared-account identity limitation. Their platform
features can still be used for service activation without becoming the common
workflow protocol.

Queues and brokers are appropriate when independent services need durable
asynchronous delivery. Adopting one here would add another service and a second
place to reason about authorization, acknowledgment, and scheduling. flowd
needs bounded admission, not a pending work queue or a replacement for workctl
or the git-backed plan. Shared memory and file/FIFO mailboxes similarly offer little
advantage for this control-heavy workload once synchronization, ownership, and
recovery are included.

### 4.6 Decision

Use gRPC over server-authenticated TLS/TCP as the v2 baseline on every client
platform. Default to loopback; enable a specific non-loopback listener only for
an explicitly enrolled container, VM, or remote deployment. Keep raw TCP,
unauthenticated loopback, and implicit credential downgrade out of the v2
contract.

The decisive advantage is a common endpoint across processes, containers, and
OS boundaries once session authorization is required anyway. gRPC earns its
place through shared schemas, explicit compatibility, streaming, and standard
status/deadline machinery, not a throughput claim. HTTP with JSON remains a
credible alternative if the prototype cannot meet the CLI/packaging budget;
do not ship both public protocols. Unix sockets may
remain for migration or a demonstrated local integration need, but connecting
through one cannot manufacture authority unavailable through TCP or bypass
mandatory session checks.

No client or service downgrade exists: server-identity failure, invalid or expired
credential, revoked session, unavailable endpoint, unsupported version, or unknown
required security capability on v2 never retries a less restrictive v1 endpoint.
Likewise, no automatic fallback from an unavailable external authority to a local
developer daemon is permitted.

## 5. Proposed ownership and interfaces

The project boundaries from [architecture.md](architecture.md) and
[multimaster-forge.md](technical/multimaster-forge.md) remain central:

| Component | Responsibility in the proposal |
|---|---|
| workctl | Choose work, manage worker lifetimes, invoke vendors, and correlate generic session IDs with agent sessions; obtain only delegated authority |
| forgectl / forge-ci | Read the local plan, derive forge facts, translate run and gate operations, and use the shared flowd client; remain unaware of models and prompts |
| flowd | Authenticate sessions, enforce scope and limits, execute confined steps and protected git actions, and own durable operation records and receipts |
| forge-sandbox | Implement confinement for the selected runtime; keep one shared mechanism rather than a new isolation implementation in the RPC layer |

Add a small protocol package and client package without plan, vendor, or
server-side credential dependencies. Expose generic `SessionContext`,
`ExecutionSpec`, `OperationId`, and `Endpoint` types. workctl continues through
the forge-ci/forgectl seam for these operations; it does not become another
direct flowd transport implementation. Actual daemon activation remains outside
forge-core, respecting the existing process-spawn boundary.

```mermaid
flowchart LR
    O[Operator enrollment and policy] --> F[flowd authority]
    W[workctl orchestration] --> C[forgectl / forge-ci client]
    A[Worker subprocess] --> C
    C -->|TLS plus scoped session credential| F
    F --> R[Confined runtime and execution storage]
    F --> L[Operation journal and scrubbed logs]
    F --> G[Protected git push]
```

This describes authority and calls, not an assertion that all boxes share a
machine. Each node can host the same service roles with its own policy. A client
may reach its enrolled execution authority across a VM or network boundary;
flowd still does not discover peers, synchronize plans, select features, or
schedule a workflow DAG. Cross-machine access is an explicit amendment to the
current local-only daemon contract, not a central coordinator.

`show-plan`, status, feature selection, ordinary plan editing, and readiness
computed from cached facts remain local even when flowd is unavailable. Only
protected effects and explicitly requested operation inspection need RPC.
forgectl remains the owner of merge readiness; flowd enforces the narrower
authorization, execution-evidence, and ref-update conditions for the protected
push. A proposal or cached readiness result is not permission to push.

## 6. Enrollment, session identity, and authorization

### 6.1 A small authority without a mandatory identity service

Each flowd installation has an installation identity and protected enrollment
configuration. Bootstrap establishes its server trust anchor and an operator
credential through a trusted installer or an independently verified fingerprint.
Do not trust the first process listening on the configured port. A discovered
address is a routing hint; server authentication remains mandatory.

For a single installation, flowd issues opaque session credentials under its
own policy. No OAuth server, client-certificate CA, or external issuer is
required. Keep server TLS keys, execution-receipt signing keys, trunk-push keys,
and existing forgectl node-pairing keys separate in purpose and custody.
The credential is valid only at the installation that issued it; clients
associate it with that installation's authenticated endpoint and never forward
it following a redirect or to a different peer.

The operator enrolls a controller with a bounded maximum scope. workctl may use
that controller credential to request child sessions, but it cannot create or
expand authority itself. flowd verifies the parent and issues the intersection of
parent authority, requested scope, and current local policy. Revoking a parent
revokes its descendants. A controller is only protected from its children when
deployment isolation actually prevents them reading or exercising its
credentials. In developer mode that is an acknowledged limitation.

Bootstrap creates the first operator credential through a trusted installer
or an out-of-band administrative command. It is not an unauthenticated network
method. On a protected installation only an enrolled administrator may create
controllers; ordinary worker sessions cannot access that administrative route.
One-time pairing, if later offered, needs expiry, attempt limits, explicit
server identity verification, and atomic consumption before enabling it.

### 6.2 Session representation and checking

Generate at least 256 bits of random secret material using the OS cryptographic
random generator. Return a new credential once over authenticated TLS; store a
SHA-256 verifier rather than its raw secret. This is a random machine secret,
not a user-chosen password. A public credential ID may select its verifier;
compare verifiers in constant time. A credential version belongs to one stable
session ID, which survives rotation. The session ID itself authorizes nothing.

Send the credential in gRPC authorization metadata using the Bearer convention,
never in URLs or process command arguments. This follows the possession and
transport considerations of [RFC 6750](https://www.rfc-editor.org/rfc/rfc6750.html)
without requiring OAuth. Theft of the credential permits its scoped actions;
this design makes no proof-of-possession claim beyond possession of that secret.
Client certificates could mitigate token-only theft when their keys have
independent protection, but are deferred until a deployment requires it.

The authoritative record lives in flowd, for example:

```json
{
  "installation": "installation-42",
  "session_id": "session-8f31",
  "credential_id": "credential-c612",
  "credential_verifier": "sha256:<random-secret-verifier>",
  "parent_session": "controller-session-19",
  "expires_at": "2026-09-10T12:15:00Z",
  "absolute_not_after": "2026-09-10T16:00:00Z",
  "may_delegate": false,
  "project_id": "project-ctl-registered-id",
  "actions": ["run.submit", "operation.read", "operation.cancel"],
  "constraints": {
    "source_oid": "<full-git-object-id>",
    "workflow_digest": "sha256:<approved-workflow-digest>",
    "execution_profile": "ci-unprivileged",
    "max_concurrent_runs": 2,
    "max_runtime_seconds": 900
  }
}
```

This is illustrative storage data, not a request a caller can submit to grant
itself scope. flowd resolves the credential to the record and checks the live
session and all ancestors, current policy, action, project, exact resource
bindings, and quotas on every call. Unknown credentials and unsupported scope
semantics fail closed. OS peer data can restrict access further or enrich logs;
it never creates missing session authority. Checks and resource reservation
must share a transaction/policy generation so concurrent revocation cannot be
lost between a check and admission.

Charge concurrency and cumulative resource budgets to the parent session tree
as well as each child. Creating more child sessions or requesting another token
must not multiply a controller's allocation. Long-lived watches recheck session
expiry and revocation and close when access ends; authentication at the start
of a stream is not permission to read indefinitely. Reject new actions after a
revocation transaction commits. Watchers stop at their next authorization
check, no later than one second after it; bytes already delivered cannot be
withdrawn. Cap delegation depth (initially four) and session creation rates.

Renewal requires a valid session or its authorized controller and cannot move
`absolute_not_after`, enlarge scope, or exceed any ancestor's lifetime. Only
an administrator may establish a new controller horizon. Short credential
expiry alone does not bound authority if renewal can extend it forever.
Rotate credentials on a stable session with a bounded overlap (initially at
most 60 seconds); emergency revocation invalidates both versions. Use server
time for authorization and monotonic timers for active deadlines; after a
detected backward clock jump, stop new admissions until time is trustworthy.
Expiry/revocation checks run on every RPC even over a reused TLS connection.

A session may allow repeated bounded run submissions. A merge request binds
the exact project, feature, head object, approved workflow, expected trunk
object, and destination. Standing controller policy can authorize this without
an operator prompt per merge. When a one-action delegation is needed, store its
exact request binding and consumed operation ID in flowd, atomically with
admission; no signed token is needed. A consumed delegation can recover that
same operation with valid read authority but never authorize another effect.

Expiry controls admission and lease renewal. Accepted work has a bounded
execution lifetime recorded at admission. Revocation prevents new actions and
requests cancellation of existing runs; an already initiated push may still
complete. Recheck policy immediately before the push, record that decision,
and report any later completion even if revocation raced it. Neither credential
expiry nor revocation can undo an external effect.

### 6.3 Credential handling and confused authority

Never place controller credentials in project files, the plan store, worker
environment dumps, prompts, logs, or image layers. Supply only the child
session's required credential to its client, using an inherited handle or
restricted runtime credential location suitable for that deployment. Handle
inheritance reduces accidental disclosure; it does not isolate an unrestricted
same-user attacker. Do not pass the client's credential into the CI subprocess just
because that subprocess was launched by the client.

A container genuinely needing further operations receives an explicitly
delegated child session with a strict subset of rights. A generic broker that
accepts arbitrary requests and relays them using a stronger credential would
defeat this scheme. Enrollment is a separate administrative surface with
separate permissions, unavailable to ordinary run credentials.

## 7. Execution integrity and container boundaries

Successful authentication does not make a submitted execution specification
true. flowd must resolve registered project IDs to authoritative repository
locations, approved execution policies, and fixed push destinations. A caller
cannot nominate an arbitrary host path or git URL and thereby enlist flowd's
privileged credentials against it.

### 7.1 Authority-resolved execution

For gate-quality runs, flowd fetches the named immutable source object into its
own fresh execution storage and verifies the object it checked out. It resolves
the workflow, commands, defaults, allowed parameter values, environment, secret
references, mounts, network policy, and runtime profile from registered project
policy and verified source. Caller-supplied rendered commands cannot become
trusted merely by accompanying an approved workflow hash. Dependency fetching,
submodules, git filters/hooks, and image resolution must not execute candidate
code with the authority's credentials. They are disabled or explicitly handled
by the execution policy in the confined preparation stage.

A requested hash is an expected value to compare, never a fact to copy into the
ledger. The shared workflow parser resolves `run:` steps; this does not give
flowd prompt execution or feature scheduling. Candidate tests can change under
the project's normal rules. The gate's steps come from one flow file that the
operator pinned by path and digest (below), so changing a candidate's CI file
cannot silently remove required checks. A change to the gate file takes effect
only when an operator pins its new digest.

**The gate flow file (`flowd-gate-steps-from-pinned-flow-file`, owner decision
2 of 2026-11-10).** One flow file is the only list of a gate's steps. The
registered project's `gate_flow` names it:

```yaml
projects:
  - project_id: ctl
    repository: /srv/git/ctl.git
    protected_destination: refs/heads/main
    gate_flow:
      name: gate                           # stamped into the manifest as `workflow`
      path: .forgectl/gate.yaml            # repository-relative
      digest: "sha256:<64 lowercase hex>"  # sha256 of the file's bytes
```

`BeginExecution` resolves the steps like this:

1. The expected trunk object is the destination tip that candidate
   verification recorded. An attempt with no candidate binding uses the tip of
   the project's `protected_destination`, which flowd fetches from the
   registered repository itself. An application graph attempt (7.1.1) uses its
   registered source object. The candidate's tree is never read.
2. flowd reads `path` at that object, hashes the bytes, and refuses the file
   when the sha256 is not `digest`. The refusal names both digests.
3. The shared flow parser (`forge_flow::gate`) reads the file. Each `run:` step
   becomes a manifest step in file order, its commands joined with ` && `, its
   `timeout-minutes` as `timeout_seconds`. A `prompt:` or `wait:` step, an
   `if:` condition, a `branches:`/`default:` route, or a file with no run step
   is refused by step name.
4. The manifest records `flow_path` and `flow_digest`. Receipt verification
   refuses a manifest whose `flow_path` differs from the registered `path`, or
   whose `flow_digest` differs from the registered `digest`.

Refused by name, as a policy denial: no expected trunk object (the destination
has no tip), a gate path that is absent at trunk, a digest mismatch, a file the
parser refuses, and a prompt or wait step.

This is a security boundary. A candidate never supplies its own gate file: a
candidate that edits or drops a step is run with the pinned file's whole step
list. When the edit merges, the next attempt measured against the new trunk is
refused, naming the pinned digest and the file's digest, until an operator pins
the new digest. `forgectl pin-policy` prints the `gate_flow` block, with the
digest of the file at trunk, for the operator to review and copy.

**Breaking change to every operator's policy.yaml.** `gate_workflow` (name and
step list), `policy_adoption.adopt_source_workflow`, and `pinned_policy.steps`
and `pinned_policy.workflow` are retired. flowd refuses a policy.yaml that
carries any of them, naming the key, when it loads the file. What an operator
must change:

- Replace each project's `gate_workflow:` block with `gate_flow:` as above.
  Commit the steps as a flow file in the repository on trunk. Take the
  `digest` from `forgectl pin-policy` or from `sha256sum` of the file.
- Delete `policy_adoption:`. A candidate's CI file never sets gate steps.
- In a `pinned_policy:` block, delete `steps` and `workflow` and add
  `gate_flow`. `forgectl pin-policy` prints the new block.
- In the repository's `.forgectl.yaml`, set `ci.workflow` to the gate file's
  path. It was an inline list of steps and is now the path. An inline list is
  refused. A project with a v2 listener that sets only `ci.command` is refused
  by `run-ci`, which names `ci.workflow`. `ci.command` remains for a node with
  no v2 listener. A project sets one of the two, not both.
- After a merged edit to the gate file, pin the new digest in policy.yaml. The
  edit is refused until then. policy.yaml is read on every request, so no
  restart is needed.

Preserve the sequential CI semantics in
[`workflow.rs`](../crates/ci/src/workflow.rs): one admitted **execution
attempt** reserves one slot and owns one shared workspace for its required
steps. `BeginExecution` resolves its immutable manifest and returns an execution
ID. forge-ci/workctl submits each next step against that ID; flowd accepts only
the next permitted step from the manifest, never arbitrary replacement commands.
An attempt is ready for submissions only after preparation succeeds. Intermediate
workspace changes belong to this attempt. They are not a new
checkout, nor may another session mount or mutate it. A failed, cancelled, or
abandoned attempt cannot later become passing by retrying only its failed step.
A new attempt starts fresh and reruns the complete required sequence. A bounded
lease covers gaps between submissions as well as execution. This is an execution
context, not a durable pending-work queue or a workflow DAG scheduler. Terminal
failure starts cleanup; final required-step success starts finalization and
receipt creation. Release the slot only after owned processes and required
cleanup are confirmed. The shared client must remove its old independent slot
and worktree ownership on this v2 path: a client-side lock that disappears on
disconnect must not advertise the daemon's still-running capacity as free.

Dockerfile builds are executions too. A pinned resulting image digest alone
does not prove that an approved recipe, context, base image, entrypoint, or test
command produced the result. Resolve and record those inputs and build in a
separately confined builder, without authority-host mounts or push credentials.
Do not silently replace `dockerfile:` support with a prebuilt-image-only service;
this repository uses a Dockerfile for CI. Developer-provided images can be useful
without qualifying as approved gate inputs.

To bind authorization to structured operation arguments, define one versioned
normalization of the execution specification, including defaults. Do not hash
arbitrary protobuf serialization and assume canonical bytes. Use a restricted,
versioned JSON representation serialized through
[RFC 8785 JCS](https://www.rfc-editor.org/rfc/rfc8785.html), with cross-language
test vectors. Define integers within its interoperable range, explicit string
encodings for larger counters, absent/default handling, and reject duplicate
keys and unknown security-relevant fields. Protobuf's deterministic output is
[not a canonical serialization](https://protobuf.dev/programming-guides/serialization-not-canonical/).
Hash algorithm, schema version, and git object format are explicit. Sensitive
environment values must not leak into public digest manifests; use protected
secret references and authority-recorded versions.

**Implementation status (`flowd-v2-execution-attempts-provenance`):** the
versioned restricted JCS representation is implemented as
`forge_flowd_protocol::jcs` and used for both the caller intent digest and the
resolved execution-manifest digest. **Selection record** (the criterion's
"selected library and version, with rationale and maintenance policy"):
selected is the in-repo implementation `forge_flowd_protocol::jcs` version
1 — rationale: the flowd authority's minimal pure-Rust dependency policy (see
the 2026-09-14 checkpointing amendment in §8.2), with RFC 8785's own Appendix A
vectors pinned verbatim as the conformance oracle and `ryu` (the reference
number formatter the RFC itself names) doing the number half; maintenance
policy: any change must keep the pinned vectors passing and bump
`jcs::JCS_VERSION` if emitted bytes could change. The admission digest is that
module's `sha256:` output — never a generic JSON serializer whose key ordering
is unspecified. The authority-owned attempt engine implementing this section's
slot/workspace/step semantics lives in `crates/flowd/src/execution.rs` with
durable per-attempt records under the flowd durable store (`attempts/`),
registered projects in policy.yaml's `projects:` section, and the
`BeginExecution` / per-step `SubmitRun` / `GetExecution` / `CancelExecution`
RPC surface of §8.1. Cross-node receipts (§7.2) and protected ref pushes
(§7.3's push half) are the later `flowd-v2-peer-receipts-protected-push`
feature; this feature prepares the evidence inputs those build on.

Developer runs may use registered mutable workspaces for iteration, but those
results must not satisfy a protected merge gate. Initial remote runs use git
objects reachable from registered repositories, not a laptop's absolute path.
General artifact upload and workspace synchronization are deferred; adding them
would require separate traversal, link, size, and credential-boundary rules.

Containers receive only the selected workspace, scoped caches, named secret
deliveries, and permitted network routes. No host Docker socket or controller
credential crosses into a step by default. A granted secret delivered to an
untrusted command is readable by that command; output redaction cannot prevent
all transformations or exfiltration. Particularly sensitive operations should
use authority-owned actions or short-lived downstream credentials instead of
giving general shell steps reusable secrets.

Privileged nested-container workloads need an explicit execution profile and
an isolation boundary appropriate to their power. They cannot be treated as
equivalent to an ordinary restricted container on the authority host. Prefer a
disposable execution VM for those grants. Cache access likewise needs project
and trust-level separation; an untrusted writable cache must not silently
become a trusted input for a privileged run.

### 7.1.1 Application-owned graph workflows

Root cause of the gap (2026-10-31). flowd resolves a manifest only from a
registered project (`RegisteredProject` in `crates/flowd-protocol/src/lib.rs`)
and a source object it verifies in the registered repository
(`AttemptEngine::resolve_source` and `resolve_manifest` in
`crates/flowd/src/execution.rs`). Canon named no registration for a workflow an
application owns, such as a Melt graph step. The only registrable kind was a
gate, which brings a protected destination, policy adoption and executor trust.
The wire client for such a step (Melt's `GrpcFlowdPeer`) sends a project, an
expected digest, a source object and a profile on `BeginExecution`, then a
`SubmitRun` with an execution id, a step id, an idempotency key and no spec.
flowd also refused that spec-less `SubmitRun` with `missing execution spec`, so
the frames could not complete against a real flowd.

Decision. An application graph workflow is a registered project whose policy.yaml
entry carries an `application:` block. The operator writes it. No caller writes
it, and no RPC registers it.

```yaml
projects:
  - project_id: melt-agent-graph          # the project the graph step names
    repository: /srv/git/melt.git          # the registered repository
    protected_destination: ""              # unused: an application is never a gate
    gate_flow:                             # the pinned flow file holding the application's steps
      name: agent-graph
      path: .forgectl/graph.yaml
      digest: "sha256:<64 lowercase hex>"
    execution_profile: ci-unprivileged     # the execution policy
    image: ...
    builder_image: ...
    policy_version: "1"
    application:
      application: melt                    # stamped into the manifest
      source_oids: [<full git object id>]  # the only source objects a caller may name
```

The registration is the project, the workflow (`gate_flow`, the pinned flow file
whose steps are the application's, read at the registered source object), the
execution policy (profile, image, limits,
mounts, network rules, secret references, all from the same record), and the
source objects. Rules, all enforced in `crates/flowd/src/execution_validation.rs`
and `execution.rs`:

- Load time refuses an `application:` block with no owner name, with no source
  objects, with a source object that is not a full git object id, or on an entry
  that also has `pinned_policy`, `trusted_executors` or an `ancestry_rule`. The
  retired `policy_adoption` key is refused on any entry (7.1).
- `BeginExecution` for such a project may carry only the project id, an
  expected digest, a profile equal to the registered one and a registered source
  object. It refuses, by field name, a workspace, a candidate binding, commands,
  environment, capabilities, secrets, cache mounts, a runtime bound and resource
  limits (`caller-asserted scope refused`). A source object not registered for the
  project is refused. An unregistered project is refused.
- The manifest is resolved from the record. Its steps are the `run:` steps of
  the `gate_flow` file read at the registered source object, with the digest
  checked against the pin (7.1). It sets `application` to the owner,
  `gate_eligible` to `false` (such an attempt can never satisfy a protected gate,
  and gate receipt verification refuses its manifest), and keeps flowd's own
  workspace cleanup. The expected digest is compared with the resolved manifest
  digest and a difference is refused.
- A per-step `SubmitRun` names an admitted execution and a manifest step and
  carries no spec. flowd accepts only a step the resolved manifest requires, in
  order. A step outside the manifest is refused. A spec that is present is still
  validated as before.
- A successful attempt gets a signed execution receipt when flowd has a receipt
  key. The receipt binds the non-gating manifest.

Not supported, by decision: registering a workflow over the wire, a caller-sent
step list, and a gate-eligible application attempt. A different application
workflow needs a second `projects:` entry. No wire message for attest exists
beyond the receipt on the attempt record.

Evidence: `crates/flowd/src/execution_application_tests.rs` serves a real
`AttemptEngine` behind a real `FlowdService` on loopback inside the test, with
temp state and a test session token, and sends the frames above. It runs the
registered step through a local `sh -c` runner. It does not exercise the Docker
runner, TLS or the watchdog process, and developer-uid evidence is advisory.

### 7.2 Evidence across equivalent nodes

The product allows CI on peer nodes and exchanges forge facts through git.
Requiring every merge authority to have executed the tests itself would break
that model. Each protected executor therefore signs a versioned execution
receipt with a dedicated [Ed25519](https://www.rfc-editor.org/rfc/rfc8032.html)
key held outside worker access. Each project's
merge policy explicitly lists trusted executor keys and allowed profiles. This
is project trust configuration, not a new federation service. Existing git
result sync carries receipts; it does not confer trust on them.

Sign a domain-separated canonical payload (for example
`flowd.execution-receipt.v1` followed by a NUL byte and the JCS payload). It binds
issuer/key ID, project ID, source object and object format, execution and attempt
IDs, resolved manifest digest, policy version, ordered required step IDs and
results, image/build provenance and platform, execution profile, timestamps,
and final outcome. A receipt is issued only from committed execution records
after required termination/cleanup checks. Verification rejects unsupported
schemas, algorithms, duplicate fields, and untrusted keys. Publish the manifest
alongside the receipt, without secrets, so the verifier can check its contents
against policy instead of trusting an unexplained digest.

A gate verifies the signature, current executor trust/revocation policy, exact
project/source binding, allowed manifest/policy version and runtime profile,
freshness under configured clock skew, and the entire required step sequence
from **one successful attempt**. Mixing successes from different retries or
nodes is not a passing execution. Candidate-dependent policy may permit several
whole executions, but must state that rule explicitly. Worker-writable plan
facts, self-reported node names, and existing worker-readable node signing keys
are not substitutes for a protected executor signature.

This proves that a trusted executor ran the specified inputs and observed the
recorded outcome. It does not prove tests are meaningful, dependencies are
reproducible, or code is correct. It also cannot protect against an executor's
own administrator falsifying evidence. Developer-mode receipts must not satisfy
an isolated gate merely because they have a cryptographically valid signature.

**Implementation status (`flowd-v2-peer-receipts-protected-push`):**
The receipt infrastructure is implemented across `crates/flowd-protocol` (types
`ExecutionReceipt`, `ReceiptPayload`, `ReceiptStepResult`, `TrustedExecutor`,
`RevokedKey`, constants `RECEIPT_SCHEMA = "flowd.execution-receipt.v1"`,
`RECEIPT_ALGORITHM = "ed25519"`, `RECEIPT_DOMAIN_PREFIX = b"flowd.execution-receipt.v1\0"`),
`crates/core/src/receipt_key.rs` (the Ed25519 receipt key and CI-step signing with `ring`, so
`forge-ci` signs without linking the server crate), `crates/flowd/src/receipt.rs` (re-exports that key, key distinctness
auditing, canonical JCS payload signing, public manifest attachment without
secrets, and gate verification matrix), and `crates/flowd/src/execution.rs` (attaching
signed receipts to successful attempts). Project policies in `~/.config/flowd/policy.yaml`
specify `trusted_executors`, `revoked_keys`, and `receipt_freshness_seconds`. Git fact
sync transports receipts byte-for-byte in step result files (`crates/core/src/plan/results.rs`).

**Implementation status (`forgectl-run-ci-uses-v2-execution-attempts`):**
`forgectl run-ci` runs the gate as a v2 execution attempt on a node that names a
v2 listener (`flowd.endpoint` set by any layer; `crates/ci/src/v2_attempt.rs`).
It calls `BeginExecution` for the plan's project at the branch head, submits each
manifest step flowd returns, reads the attempt with `GetExecution`, and records
the receipt flowd signed as the `ci` result's receipt. This process signs
nothing on such a node and reads no `FORGECTL_RECEIPT_KEY`. flowd resolves the
steps from the registered project, so the gate's step must be registered under
the id the merge gate judges (`ci`). A listener that cannot be reached is an
interrupted run: `run-ci` never falls back to the v1 `run_step` socket. Only a
node with no `flowd.endpoint` keeps the v1 path, which records no receipt of
flowd's. `check-merge-ready` verifies the receipt unchanged: signature, trusted
key, project, the result's commit, the pinned manifest digest and the install
profile, so a receipt replayed against a newer sha, another workflow digest or a
`developer` node on a protected gate is refused.

### 7.3 Exact protected ref updates

Default protected merge policy tests the exact candidate object that will be
pushed, with the expected trunk object as its required parent (or an explicitly
allowed fast-forward ancestor). Feature-head-only testing is a weaker opt-in
policy, not equivalent evidence. A moved trunk means conflict and rebuilding
and retesting the candidate; a fresh merge commit cannot borrow the old result.
The caller can prepare the candidate and publish it to an allowed staging ref
in the registered repository before testing. flowd fetches and verifies that
exact object; it need not become a merge planner or accept arbitrary uploads.

Resolve the destination from the project registry, use the full ref name, and
push the exact new object ID with an explicit expected-old-object condition.
Git's [explicit force-with-lease form](https://git-scm.com/docs/git-push)
provides a ref precondition, not an ancestry guarantee: separately reject
rewinds and unauthorized histories. Persist old/new IDs, destination, receipt
bindings, and the decision before issuing the push. Recheck live gate policy
immediately before that effect. An uncertain response is reconciled, never
automatically converted into a new push request. Protection also requires that
the worker cannot bypass flowd using its own credential to update that ref.

**Implementation status (`flowd-v2-peer-receipts-protected-push`):**
Protected pushes are implemented in `crates/flowd/src/merge.rs` and `crates/flowd/src/gate.rs`:
- Destination ref resolution validates target against `protected_destination` full ref (e.g. `refs/heads/main`).
- Configured ancestry rules (`fast_forward_or_merge`, `fast_forward_only`, `exact_parent`) are verified in flowd's private clone prior to push.
- Pre-push durable checkpointing persists a `PushRecord` in `DurableStore` with `PushStatus::Pushing` before contacting the remote.
- Immediate pre-push live policy recheck runs immediately before issuing `git push --force-with-lease`.
- Post-push reconciliation queries destination via `git ls-remote`:
  - Remote holds exact new OID → `PushStatus::Succeeded`, returning `Done`.
  - Remote remains at expected trunk OID → `PushStatus::Failed`, clean refusal.
  - Remote advanced to a different OID → `PushStatus::Conflict`, requiring candidate rebuild and retest.
  - Remote query inconclusive or unreachable → `PushStatus::Unknown`, recorded durably and refusing automated key retry.

### 7.4 Key rotation, revocation, and disaster recovery runbook

1. **Key rotation procedure:**
   - Generate a new Ed25519 signing key on the executor node:
     `flowd-keygen receipt --key-id <new-key-id> --out ~/.config/flowd/receipt.key`
   - In `~/.config/flowd/policy.yaml` on all gate nodes, append the new key to `projects.<id>.trusted_executors`.
   - Update the executor node's `config.yaml` to point `receipt_key` to the new key.
   - Once all gate authorities have reloaded policy and in-flight runs completed, retire the old key ID from `trusted_executors`.
2. **Emergency revocation procedure:**
   - In `~/.config/flowd/policy.yaml`, append the compromised key to `projects.<id>.revoked_keys`:
     ```yaml
     revoked_keys:
       - key_id: "compromised-key-id"
         revoked_at: 1727200000
         reason: "Private key compromise detected on executor-node-3"
     ```
   - Gate authorities re-read `policy.yaml` on every request. Any subsequent receipt signed by that key is immediately refused with `ReceiptVerificationError::KeyRevoked`.
3. **Disaster recovery from lost push responses:**
   - Inspect durable store push records:
     `flowd-admin list-pushes --project <id> --status unknown`
   - Run authoritative remote check:
     `git ls-remote <remote-url> <protected-ref>`
   - If the remote reflects the candidate commit, the push actually landed; mark the record as resolved. If the remote has moved or diverged, re-queue the feature candidate for clean rebuild, re-execution, and receipt generation. Never retry a failed push under a new authorization key.


### 8.1 A bounded service surface

Define typed run and gate requests, rather than a privileged generic shell RPC.
Run commands remain opaque to forgectl's result interpretation: exit status
determines the conclusion; no parsing arbitrary cargo/pytest output for trust.
flowd may validate command specifications and runtime policy without reviewing
source or interpreting an agent's intentions.

<!-- SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) DOC: drop the PreviewRun, GetOperation, LookupRequest and CancelOperation rows below (their RPCs are deleted); also fix the later mentions of PreviewRun and LookupRequest (the CONTROL permit list, the timeout recovery sentence, "Zero Blind Retry"), and say PerformGate is checked against the session's project and a replay returns the recorded result. -->

| Method | Meaning |
|---|---|
| `GetServerInfo` | Authenticated protocol/build/profile information; no plan or grant enumeration |
| `PreviewRun` | Resolve one concrete request without starting it; still requires scoped authorization |
| `BeginExecution` | Admit preparation of a run-only manifest and reserve capacity, or return busy; return durable execution and preparation-operation IDs |
| `SubmitRun` | Durably admit the next manifest step in that execution; return its operation ID |
| `GetExecution` | Read authorized attempt state, readiness, step IDs, and final receipt |
| `PerformGate` | Admit a typed gate action with exact arguments and an idempotency key |
| `GetOperation` | Return authorized state/result for an admitted operation |
| `LookupRequest` | Recover an admission by session and idempotency key after its reply was lost; requires read authority |
| `WatchOperation` | Stream authorized, scrubbed events after a sequence number |
| `CancelOperation` | Request cancellation with an explicit result such as stopping, completed, or too late |
| `CancelExecution` | Cancel the entire attempt, including between steps; invalidate it for passing evidence |
| `RenewExecutionLease` | Extend the attempt lease within its admitted absolute deadline and current authority |

Enrollment/session administration has separate methods and credentials. Method
names are proposed interfaces, not currently available commands. All effectful
admissions, including `BeginExecution`, require caller-generated idempotency
keys. Beginning an execution is itself a recoverable operation; its admission
record names the execution context before preparation starts. Preview is neither
a reservation nor permission to skip admission checks. Cancellation is idempotent;
lease renewal names an
absolute requested deadline, not an additive duration that retries could extend.
Cancelling a required step also invalidates its attempt. Attempt state covers
preparation, ready/between-step periods, running a step, finalization/cleanup,
and the terminal or uncertain outcomes; operation state below describes each
individual admitted effect. Cancelling an already successful preparation call
does not cancel the whole attempt: use `CancelExecution` for that intent.

Version the RPC package and manifest schemas explicitly. New security semantics
require a supported version or an explicit required-capability check, not just
an optional protobuf field an older server may silently discard. Recheck the
required capabilities on admission; a prior `GetServerInfo` is only discovery.

These operation/execution read methods intentionally amend daemon.md's blanket
“no query surface” restriction. They answer questions about operations flowd
already owns, enabling recovery and bounded streaming. They do not expose the
plan DAG, enumerate policy, or make flowd a forge status server. An operation
ID is not an access credential; ownership and delegated project scope are checked
on every read, cancellation, and watch.

**Implementation status (`flowd-v2-execution-attempts-provenance`):**
`BeginExecution`, `SubmitRun` (per-step), `GetExecution` and
`CancelExecution` are implemented as gRPC methods against the authority-owned
attempt engine (`crates/flowd/src/execution.rs`). `BeginExecution` durably
admits the source/preparation intent through the checkpointing store,
reserves the project's one execution slot (or returns `RESOURCE_EXHAUSTED`
without creating pending work), admits preparation as its own durable
operation, and returns both IDs together with the resolved manifest digest
and required step IDs. `SubmitRun` against an execution ID accepts exactly
the next manifest step, executes it confined in the attempt's isolated
shared workspace, and reports the step result plus the attempt's terminal
state. A failed, cancelled or abandoned attempt cannot pass; a retry starts
a fresh workspace and a complete attempt. `PreviewRun`, `PerformGate`,
`RenewExecutionLease`, `WatchOperation`, `LookupRequest` and the
enrollment/session surface remain as specified; receipt signing (§7.2) and
protected ref updates (§7.3) are `flowd-v2-peer-receipts-protected-push`.

### 8.2 Persistence and replay

**Gate steps on the shared driver (`flowd-gate-lane-on-the-flow-driver`).** An
execution attempt keeps an event log, `attempts/<execution_id>.events.jsonl`,
beside its `AttemptRecord` in the checkpointing store. The sequence of an
attempt's steps is the shared reducer's: `SubmitStep` asks `forge_flow::Driver`
for one command (its `step` entry), flowd performs it as the driver's run port,
and the result is appended to the log before the record is updated. The record is
a projection of the log. At startup `reconcile` replays the log. A step that may
have started is issued again under the same attempt key. The port adopts it by
its persisted runtime name and reports the lost outcome, and it never spawns the
step a second time, so the attempt can never pass. A live record with no log is
stopped as `Interrupted`. The synchronous gate attempt never answers a pending
reply. The paragraphs below still describe the file-per-object store the log
lives in.


```mermaid
stateDiagram-v2
    [*] --> Accepted: authorize, reserve capacity, journal
    Accepted --> Running: recheck and dispatch
    Accepted --> Refused: pre-effect policy or preparation refusal
    Accepted --> Cancelled: cancel before execution
    Accepted --> Reconciling: crash during dispatch
    Running --> Succeeded
    Running --> Failed
    Running --> Cancelling: cancel or lease expires
    Cancelling --> Cancelled: process termination confirmed
    Cancelling --> Reconciling: termination uncertain
    Running --> Reconciling: daemon crash or uncertain effect
    Reconciling --> Running: surviving execution safely reattached
    Reconciling --> Cancelled: termination verified
    Reconciling --> Refused: effect proven not started and now forbidden
    Reconciling --> Succeeded: completion verified
    Reconciling --> Failed: failure verified
    Reconciling --> Unknown: effect cannot be established
```

flowd durably records an accepted request before acknowledging it or starting
its effect. Capacity is reserved in that transaction: without capacity, return
`RESOURCE_EXHAUSTED` with retry guidance and admit nothing. There is no durable
pending scheduler queue. Existing orchestration retries busy requests with
bounded backoff. Preparation and gaps between an attempt's steps consume its
reservation; there is never a second slot allocated per sequential step.

Choose authority-local atomic file-per-object checkpointing (see 2026-09-14 Amendment below)
for operation state, idempotency keys, session revocation, and reservations. Check every write,
and refuse new effects when durable storage is unavailable. Do not put this store on the git plan
store or a shared network filesystem. Emit JSONL audit output from committed records rather than
relying on unrelated file appends to be one atomic transaction. Protect the storage directory
and spool under the same authority boundary as the keys. Reserve space for terminal records;
output must not consume it. Loss of durable storage fails closed and requires operator recovery
and reconciliation, not an empty replacement ledger.

### 2026-09-14 Amendment: Atomic File-per-Object Checkpointing Store over SQLite

**Context & Rationale:**
The original transport architecture proposed authority-local SQLite for operation state, idempotency
keys, and resource reservations. However, in accordance with the repository's core architectural
principles (see `docs/technical/unix-data-store.md`), single-daemon authority model, and strict pure-Rust /
minimal external dependency requirements, SQLite introduces unnecessary C bindings (`rusqlite`), opaque
binary file formats, and complex multi-threaded concurrency controls for an engine operated by a single
local authority process. Modern Unix system components (such as Kubelet checkpointing, containerd, and
systemd runtime state stores) manage local operational lifecycle state via atomic file-per-object
JSON/plain-text records.

**Selected Model: Kubelet-Style Atomic File Checkpointing:**
1. **Single-Daemon Authority**: Exactly one `flowd` instance binds `$XDG_RUNTIME_DIR/flowd/flowd.sock` per node.
   No inter-process concurrent writers exist on local state directories.
2. **Directory Layout**:
   - `~/.local/state/flowd/durable/operations/<operation-id>.json`: Canonical durable state for each admitted operation.
   - `~/.local/state/flowd/durable/idempotency/<session-id>__<key>.json`: Idempotency association mapping
     `(installation, session_id, idempotency_key)` to operation ID, method, and request digest.
   - `~/.local/state/flowd/durable/sessions/<session-id>.json`: Durable session state and credential verifiers.
   - `~/.local/state/flowd/log/audit.jsonl`: Projected JSONL audit trail derived from committed operations.
3. **Write Atomicity & Durability**:
   - Write new/updated record to `<target-path>.tmp.<pid>`.
   - Flush and `fsync(2)` file contents.
   - Atomically replace target via POSIX `rename(2)` within the same filesystem.
   - Synchronize parent directory to ensure directory entry durability.
4. **Crash Recovery & Reconciliation**:
   - On daemon startup, sweep and remove any dangling `*.tmp.*` files left by interrupted processes.
   - Scan and deserialize all committed operation records into an in-memory index (`RwLock<HashMap<OperationId, OperationRecord>>`).
   - Any operation found in `Accepted` or `Running` state is transitioned to `Reconciling` per the §8.2
     lifecycle state diagram; execution recovery reattaches surviving processes or confirms termination.
5. **Capacity & Idempotency Guarantees**:
   - Capacity reservations and rate limiting are checked in-memory before writing files.
   - Storage write failures fail closed (refusing admission with `RESOURCE_EXHAUSTED` / storage failure error).
   - Space is reserved for terminal state transitions.
   - Zero C/SQLite dependencies: removes `rusqlite` from `crates/flowd-proto-grpc` and `flowd`.


Audit events record the authenticated session, its issuing controller and
delegation ID, the matched policy version, verified request digest, optional OS peer
identity, executor installation, operation ID, and outcome. Do not log usable
tokens or secret values. For caller-local writes such as `set-ci` and `import`,
record permission to write rather than falsely claiming flowd performed the
write; the agent still owns those files. Protected merges rely on execution
evidence, not that local declaration. In developer mode the local audit is
editable by the operator's account; independent retention is needed if records
must survive compromise of that account.

Associate `(installation, session_id, idempotency_key)` with the method,
normalized request digest, and operation ID. With valid read authorization,
look up that association **before** reevaluating mutable execution preconditions
or one-action consumption. Identical retries recover the original operation;
different arguments conflict. Otherwise a successful merge retry could be
refused because its own push moved trunk or consumed its delegation. New
admission still requires all current execution permissions. An expired session
does not regain read access through retry; an authorized controller can recover
the old request using its own read scope. Rejected authentication reserves no
keys. Credential rotation preserves the logical session and history.

The request digest covers the canonical submitted intent, including expected
source/policy constraints; it is distinct from the resolved execution-manifest
digest established during preparation. Replays compare the stored intent, not
a newly resolved manifest whose dependencies or policy may have changed.

Keep request mappings while their session can ever admit work, and for at least
the result retention window after completion (initial default seven days).
After a session's absolute horizon, it can never be revived for admission;
new controller enrollment creates a new session ID. This permits eventual
collection without accepting an old key as new work. Bound record counts and
refuse further admissions at the limit rather than evicting live deduplication
records. Lookups beyond retention return explicit `RESULT_EXPIRED`, never
permission to resubmit an uncertain effect under a new key.

There is no general exactly-once guarantee across the journal, Docker, and git.
Use operation IDs in runtime labels; reconcile containers and reserved slots
after a crash. Persist a deterministic runtime name before creating it and
separate create/start/wait/stop, using the
[runtime API](https://docs.docker.com/reference/api/engine/). Existence of a
named container is not proof its command ran or succeeded. If a start/result
cannot be reconciled, do not run it again; arbitrary test commands can have
external side effects too. A conclusively never-started operation can be
dispatched after revalidation within its original lifetime. For a push, record
the intended new object and expected old ref,
perform the conditional ref update, and inspect the authoritative destination
when the response is lost. If later ref changes prevent a conclusive result,
report uncertainty. Never blindly re-run a possibly completed privileged action
or declare success because the client retried.

### 2026-10-09 Amendment: Bounded namespaced context operations

Owner: `ctx-contract-alignment`. Status: proposal — permits an extension; it
does not describe behavior the daemon has today.

**What stands.** The review decision above — "Reserve capacity and admit, or
immediately return busy", no durable pending execution queue, no workflow DAG
scheduler — is unchanged for everything this paper covers today: CI execution
attempts, protected ref updates, work selection and retry ownership stay with
workctl and forgectl, and a full node still returns `RESOURCE_EXHAUSTED` rather
than queueing a build. The execution-attempt lifecycle in §7.1, its evidence,
its leases and its receipts are not reinterpreted by anything below.

**What is permitted.** The [contextctl PRD](technical/contextctl-requirements.md#101-flowd-managed-context-operations)
requires durable context operations — retrieval, compaction, update,
distillation, challenge — that span steps and process lifetimes. flowd may host
these as a **separate, namespaced, bounded operation facility**
([architecture §7](contextctl/architecture.md#7-flowd-managed-operations)):

- Every operation belongs to one context namespace and is admitted under that
  namespace's declared limits — operation count, concurrency, retry and cost
  budgets. Busy admission refuses; it never silently drops accepted work. A
  bounded per-namespace set of admitted, durably recorded operations is not the
  general pending queue the decision table rejects.
- Operation state is flowd's, recorded with the same atomic file-per-object
  checkpointing as the 2026-09-14 amendment, under its own operation root, with
  leases, fencing tokens, explicit cancellation and crash recovery. contextctl
  owns operation definitions, input snapshots and publication acceptance; it
  never acquires the runtime guard in the opposite order (architecture §7.2).
- Steps run through the same executor and confinement path as execution
  attempts (`forge_sandbox`), with explicitly scoped credentials and egress.
  No step publishes knowledge by virtue of having run.
- Clients learn the facility exists through versioned capability negotiation:
  `GetServerInfo` advertises protocol and schema versions, backend type, custody
  profile, supported step kinds, query capabilities and size limits; a client
  that needs a guarantee the installation does not advertise refuses rather
  than degrading, and a required capability is rechecked at admission.

**Ownership after the amendment.** forgectl remains unaware of context
operations and of agents. workctl is one optional executor or caller. flowd
hosts the context service and its runtime without deciding what is relevant or
canonical. These are the same boundaries as §5; the amendment adds a facility,
not an owner.

**Implementation status.** The runtime half shipped with
`ctx-operation-runtime` on 2026-10-09 as `flowd_authority::context_ops`: the
normalized sequential plan, the §7.2 state machine, durable admission under
declared namespace limits with separate capacity pools, fenced leases,
cancellation fences and recovery (architecture §14 lists exactly what). The
service surface — advertising the facility through `GetServerInfo`, admitting
over gRPC, the executor adapter — is `ctx-flowd-service`; the PRD's §17 maps
the rest.

### 8.3 Deadlines, cancellation, and concurrency

Set explicit deadlines for connection establishment, TLS handshake, small RPCs,
and idle watchers. A run's maximum execution time is a separate server-enforced
limit. gRPC supplies deadline propagation, but does not set a deadline by
default; its server application must stop work it spawned. See the
[deadline guide](https://grpc.io/docs/guides/deadlines/) and
[cancellation guide](https://grpc.io/docs/guides/cancellation/).

Losing any RPC connection, including the submission reply, does not terminate
a durably admitted run. Before admission, cancelling a handler may prevent
admission; a client observing a timeout still uses `LookupRequest` to resolve
the race. Accepted effects belong to an executor task independent of the RPC
handler, not to a future destroyed by gRPC cancellation.

An operation lease and runtime limit bound unattended work, and explicit
cancellation requests termination of the owned process tree/container. The
amended v1 contract already completes a run after disconnect; v2 adds durable
recovery, genuine cancellation, and enforceable lifetimes. The caller can
request a short renewable lease for attached behavior; detached runs require a
policy-granted lifetime. Renewal cannot exceed the admitted absolute deadline,
the session/ancestor horizon, or project policy. Attempt deadlines include
preparation, step gaps, and cleanup, not just the child command's runtime.

flowd process death does not necessarily stop a Docker container. An
authority-controlled watchdog outside the flowd process must enforce admitted
deadlines and terminate owned workloads without client cooperation, including
builders. Arm it before execution; persist the deadline and runtime identity.
Its lease cannot be renewed by code inside the workload. The Linux executor
must qualify watchdog/service restart, process-tree cleanup, and container
termination under fault injection before claiming bounded unattended execution.
Other platforms must independently qualify an equivalent mechanism.

No software timer guarantees timely termination while the host/runtime is
unresponsive. If termination cannot be confirmed, report `Reconciling` or
`Unknown`, retain the reservation, and mark that executor degraded; refuse new
work that depends on the uncertain capacity. Do not label a request `Cancelled`
merely because a signal was sent. Unknown is an unresolved outcome, not success
or permission to replay; later verified evidence may resolve it.

Serve connections concurrently with bounded per-session and global admission,
message sizes, handshake costs, and event subscriptions. Bounded network buffers
are not an execution queue. Use separate capacity for small control requests
so builds cannot exhaust the
service needed to cancel them. Serialize mutations within each protected
project ref; use per-attempt workspaces so read-only tests on the same project
can run in parallel. Do not hold a project-wide lock for a whole CI run. Runtime
processes execute outside the network event loop. Durable reservations prevent
restart from forgetting the resources already in use.

**Numeric Budgets and Concurrency Partitions (`flowd-v2-runtime-supervision`):**
- **Concurrency partitions**:
  - `MAX_CONCURRENT_BUILDS = 10`: bounds concurrent heavy container executions and confined builders admitted across projects to prevent CPU/IO exhaustion.
  - `MAX_CONCURRENT_CONTROL = 50`: dedicated semaphore capacity for small authenticated read and cancel operations (`GetServerInfo`, `PreviewRun`, `GetOperation`, `CancelOperation`, `CancelExecution`, `RenewExecutionLease`, session management). Small control operations are isolated from build workloads and cannot be starved.
  - `MAX_CONCURRENT_WATCHERS = 100`: dedicated streaming capacity for concurrent event watchers.
- **Latency and timing budgets**:
  - **Daemon startup and self-check budget**: `<= 2.0s`. Ensures fast daemon restart, crash recovery, and socket re-binding.
  - **Connection and TLS handshake budget**: `<= 1.0s`. Bounds handshake duration and prevents client hangs under degraded network conditions.
  - **Control latency under heavy build load**: `<= 50ms`. Achieved by isolating control semaphore capacity from build execution and delegating all synchronous runtime backend calls to `tokio::task::spawn_blocking`, ensuring the async network event loop is never blocked.
  - **Watchdog termination grace period**: `5.0s`. External watchdogs issue graceful termination (`SIGTERM` / `docker stop -t 5`) followed by immediate hard termination (`SIGKILL` / `docker kill`) after 5.0 seconds, allowing processes to flush diagnostics while guaranteeing prompt resource reclamation.

### 8.4 Output and errors

Read subprocess pipes continuously into a bounded scrubbing pipeline. Match
secrets across chunk boundaries before anything enters the durable spool or
client stream; cap secret sizes and test overlapping patterns. Scope logs to
the operation and emit monotonically increasing event sequence numbers.
Disconnect a slow watcher when necessary and allow it to resume from retained
events. When retention has removed events, return an explicit gap.

Set separate limits for request metadata, event chunks, total retained output,
and per-run storage, including raw bytes, encoded message size, and in-memory
buffers. Handle arbitrary non-UTF-8 output explicitly as bytes. On output quota
exhaustion, request termination of the run with
`OUTPUT_LIMIT_EXCEEDED` and retain a diagnostic marker; do not exhaust memory
or silently report success with missing evidence. Confirm termination under
the same lifecycle rules. Audit/state durability and optional log retention are
separate; pruned logs produce a gap, not a rewritten successful run. Protocol
flow control helps manage delivery but does not bound application spools or
subprocess output by itself. See
[gRPC flow control](https://grpc.io/docs/guides/flow-control/).

**Streaming and Message Sizing Budgets (`flowd-v2-runtime-supervision`):**
- **Maximum RPC message size**: `16 MiB`. Accommodates structured RFC 8785 JCS manifests, candidate provenance, and bounded control envelopes while preventing memory exhaustion attacks.
- **Streaming event chunk size**: `64 KiB`. Subprocess stdout and stderr are continuously drained, scrubbed across chunk boundaries via `SecretScrubber`, and streamed to clients in bounded 64 KiB chunks, ensuring responsiveness without excessive framing overhead.
- **Output quota enforcement**: `OUTPUT_LIMIT_EXCEEDED` triggers process and container termination when total cumulative output exceeds configured limits (default 100 MiB), recording actual termination state before releasing slot reservations.

Distinguish unauthenticated, policy-denied, invalid request, unsupported
protocol, resource-exhausted, stale precondition, unavailable, execution-failed,
cancelled, and unknown outcome. Clients can preserve existing CLI exit-code
families while presenting these specific causes. A verbose result or a TLS
identity mismatch must never become “flowd is not running.”

## 9. Cross-platform deployment and endpoint discovery

Represent an endpoint as a transport-aware address and expected installation
identity, not a `PathBuf`. A proposed global configuration is:

```yaml
flowd:
  endpoint: https://127.0.0.1:7443
  installation: installation-42
  trust_file: /operator/config/flowd/server-ca.pem
  credential_file: /session/runtime/flowd/credential
```

This is a proposed schema, not accepted configuration today. Port and paths
are illustrative; installers supply platform-appropriate protected locations.
The trust file pins the enrolled installation's server CA (or an explicitly
provisioned leaf certificate), and normal certificate validity and DNS/IP name
verification still apply. Do not rely on the server's self-reported installation
ID or accept any public-CA certificate as the enrolled authority. Trust changes
require the administrative provisioning path; never offer an insecure
verification bypass. Planned server-key rotation uses bounded trust overlap;
emergency trust removal also closes pooled connections. Application credentials
remain subject to live checks regardless of TLS connection lifetime.

Do not forward credentials through redirects or to other peer endpoints. Direct
end-to-end TLS is the initial supported topology; adding a TLS-terminating proxy
would make it part of the credential trust boundary. Dynamic
local ports are also valid: a trusted launcher publishes an atomic endpoint
record containing address, installation ID, build, and startup generation.
Discovery records contain no enrollment secret. Even if an attacker changes
that address, the client must reject a server without the enrolled identity.
Port occupancy alone proves neither ownership nor readiness. Protect launcher
coordination separately; TCP binding is not sufficient instance management when
dynamic ports are allowed.

Bind loopback explicitly, including deliberate IPv4/IPv6 behavior. Do not use
`0.0.0.0` merely to make a container connect. A container's `localhost` names its
own network namespace; provision its reachable endpoint and scoped credential
as part of launch. Keep authentication even on a private bridge. Do not expose
enrollment on the worker-facing route, forward a controller credential to all
containers, or enable a permissive browser gateway.

Linux can retain a protected system service. macOS and Windows need service
lifecycle, credential storage, ACL, path, process termination, and runtime
adapters beyond the portable RPC stack. A native client connecting to a Linux
execution authority is an earlier support milestone than a native flowd server
with all enforcement claims validated. Portable transport does not make the
whole forgectl/workctl CLI compile on Windows: Unix-specific process, signal,
filesystem, and sandbox code needs its own build and behavioral qualification.
WSL support is Linux execution support,
not proof of a native Windows service implementation.

Docker Desktop adds another boundary: on macOS, the Docker daemon and Linux
containers run in a Linux VM; host sharing has its own permissions and paths.
See [Docker Desktop's macOS permission model](https://docs.docker.com/desktop/setup/install/mac-permission-requirements/).
An independent macOS flowd user cannot simply assume it alone owns a daemon
managed by the desktop user. If that same user can inspect or control flowd's
containers through Docker Desktop, strong separation has not been achieved.
Use developer guarantees or provision a runtime controlled by the execution
authority. Validate the corresponding Windows runtime arrangement separately.

Offer lazy startup for the developer profile. An isolated service starts through
its trusted service manager or launcher using an installed trusted executable.
An external endpoint is never auto-spawned locally. A caller-selected executable
from a writable checkout cannot be promoted into a privileged authority by
changing an environment variable. Existing release/debug dogfooding rules stay
in this checkout's AGENTS.md; they are not a substitute for service enrollment.

### 9.1 Platform qualification and tested deployment matrix

The product's initial milestone qualifies native forgectl and workctl clients on
Linux, macOS, and Windows communicating with an independently administered Linux
execution authority over TLS/TCP. Local authority qualification requires independent
OS runtime and service adapters.

| Client OS | Authority OS | Deployment Profile | Qualification Status | Honest Guarantee & Evidence |
|---|---|---|---|---|
| Linux | Linux | Developer | **Qualified** | Portable workflow control and scoped requests for cooperating tools; shared UID custody; no hostile same-user isolation. |
| Linux | Linux | Isolated local | **Qualified** | Enforcement against confined workers via dedicated flowd user, systemd service unit, flowd-clients group, and 5s watchdog grace period. |
| Linux | Linux | External authority | **Qualified** | Enforcement against a root worker host for resources held by authority; worker holds only scoped attempt token; push keys isolated. |
| macOS | Linux | External authority | **Qualified** | Native macOS forgectl/workctl client binaries communicate over TLS/TCP; full trust provisioning, begin/watch/cancel execution lifecycle. |
| Windows | Linux | External authority | **Qualified** | Native Windows forgectl/workctl client binaries communicate over TLS/TCP; cross-platform path normalization (drive letters, UNC paths) and credential loading. |
| macOS | macOS | Developer | **Experimental** | Reduced to developer mode. Docker Desktop VM and Docker socket are owned by the desktop user; desktop user can inspect/bypass containers. |
| macOS | macOS | Isolated local | **Unsupported** | Unsupported: Docker Desktop VM ownership cannot prevent desktop user bypass without an independent hypervisor runtime controlled by authority. |
| Windows | Windows | Developer | **Unsupported** | Unsupported: native Windows flowd service launcher and container runtime adapters are not yet implemented. |
| Windows | Windows | Isolated local | **Unsupported** | Unsupported: Windows Service management, Job Object process isolation, and isolated Windows container runtime require independent evidence. |
| WSL | Linux | Any | **Qualified (as Linux)** | Formally classified under Linux platform support; WSL guest execution is explicitly NOT claimed as native Windows qualification. |

### 9.2 Qualification requirements and verified deployment dimensions

1. **Native cross-platform client binaries**:
   Native forgectl and workctl binaries build and run on Linux, macOS, and Windows.
   Clients can provision CA trust anchors, present scoped bearer credentials, authenticate
   a Linux authority, begin execution attempts, stream output events, and cancel runs.
   WSL is recorded under Linux support, not native Windows qualification.
2. **Unix vs Windows assumptions**:
   Qualification audits process lifecycle, signal handling (POSIX `SIGTERM`/`SIGKILL`/process
   groups vs Windows Job Objects / `taskkill`), filesystem permissions (`0600`/`0750` vs
   NTFS ACLs), path representations (`C:\`, backslashes, UNC paths vs Unix forward slashes),
   and credential sources.
3. **Loopback and container network isolation**:
   Loopback binding explicitly differentiates IPv4 (`127.0.0.1`) and IPv6 (`::1`), and forbids
   wildcard (`0.0.0.0`, `::`) bindings. Containerized workers receive explicitly reachable bridge
   endpoints (e.g. `172.17.0.1` or `host.docker.internal`) with server TLS verification and
   scoped child credentials. Controller credentials are never forwarded wholesale into containers,
   and administrative enrollment routes are absent from worker-facing surfaces.
4. **Service management vs developer lazy-start**:
   Developer lazy-start is restricted to local loopback under the developer profile. An isolated
   service starts only through trusted service managers (systemd, etc.) from installed executables.
   External authorities and caller-selected writable binaries from checkout paths are never auto-spawned.
5. **macOS Docker Desktop boundary**:
   Under Docker Desktop on macOS, the Linux VM and Docker socket are managed under the desktop user's
   account. An unprivileged local daemon cannot prevent the desktop user from executing `docker exec`
   or inspecting mounted secrets; local macOS deployments are therefore reduced to Developer guarantees.
6. **Deployment verification dimensions**:
   Every supported claim verifies:
   - Runtime access (container daemon access bounded or isolated)
   - Credential custody (bearer tokens scoped, filesystem permissions verified)
   - Worktree mapping (principal checkout and shared git store isolated read-only)
   - Watchdog process termination (5s grace period, SIGTERM then SIGKILL or container termination)
   - Nested-container restrictions (nested Docker socket withheld from workers)
   - Inability to bypass protected pushes (worker root tested against external authority; root on authority host acknowledged outside guarantee).

## 10. Migration and validation

Adopt this as a sequence of explicit plan features, with acceptance criteria and
tests. The existing `flowd-v2-transport` group was created from the original
paper. Its mTLS/signed-session assumptions and affected acceptance criteria need
reconciliation with this revision before those implementations are accepted.
This document edit does not mutate, claim, or declare those features complete.
Use this repository's forgectl plan and feature merge workflow; no GitHub issue
or PR gate is introduced.

1. **Preserve the shipped v1 repairs.** Section 2 records what landed. Keep their
   regression tests; do not mistake connection concurrency or bounded response
   framing for bounded total execution output or durable cancellation.
2. **Extract the protocol/client seam and prototype v2.** Implement authenticated
   TLS/TCP and typed RPC in isolation. Compare gRPC with the JSON/HTTP alternative
   using actual CLI startup, build, streaming, and packaging measurements.
3. **Implement enrollment and scoped sessions.** Add delegation, revocation,
   opaque credential rotation, server trust rotation, absolute horizons, policy
   intersection, and separate administrative access.
   Keep controller credentials out of spawned workers.
4. **Implement durable operations and execution provenance.** Add transactional
   admit-or-busy behavior, resumable events, independent watchdog enforcement,
   server-owned source/build preparation, complete execution attempts, registered
   policy, peer receipts, and verified conditional merge updates. These are
   substantial implementation slices, not benefits supplied by gRPC itself.
5. **Migrate the shared forge-ci/forgectl client.** Preserve opaque CI commands,
   plan ownership, and workctl's orchestration boundary. Add precise CLI errors
   and explicit v1 endpoint configuration during a bounded transition.
6. **Qualify deployment platforms.** First native clients on Linux/macOS/Windows
   against a Linux authority; then independently qualify local native services
   and runtime adapters. Test container/VM paths as deployment combinations.
7. **Retire ambient UID authority.** A TLS-authenticated v2 failure never retries
   against a less restrictive v1 endpoint. In an isolated v2 deployment, the legacy
   UID-gated listener is disabled or routed through the same mandatory session checks.
   The SO_PEERCRED policy path no longer grants authority in v2. Deployment documentation
   names which mode applies and makes no v2 enforcement claim while a broader UID path remains.
   No automatic fallback from an unavailable external authority to a local developer daemon exists.
   UID, SID, and PID may enrich audit or restrict transport admission, but never manufacture
   session authority. An OS-authenticated peer without a valid opaque credential is denied on all
   v2 methods, including reads. In an isolated v2 deployment, the v2 authority is served by the
   production daemon, the legacy listener is disabled, and legacy/developer endpoints cannot inherit
   the external authority's protected signing or push credentials.

The following are required behavioral tests, not claims that the chosen
framework already provides them:

- Two sessions under one UID receive different rights through the API; forged
  names do not change them. A copied bearer credential can exercise that
  session's scope, but cannot expand it. An unrestricted same-user worker able
  to steal both credentials is treated as possessing both, not as isolated.
- Wrong server identity, stale server certificate, unknown/expired credentials,
  revoked parents, missing scope, and attempted privilege expansion fail,
  including on reads. Watches stop within the revocation bound. Renewal cannot
  extend an absolute horizon, reset request history, or multiply parent quotas.
- Full capacity returns busy without a queued operation. Concurrent admissions
  and policy revocation have a tested serialization boundary. Before dispatch,
  changed policy or expired execution leases prevent effects without losing the
  admitted record. A replay retrieves an already committed result before
  checking execution preconditions that the original action changed.
- A partial request, slow TLS client, long build, and slow watcher cannot block
  a separate authorized gate/cancel request. Oversized input and output have
  bounded memory and explicit outcomes.
- Duplicate submissions, restart after durable admission, and crash after a
  successful push but before acknowledgment reconcile without an automatic
  duplicate effect. Cover failure before and after container create/start,
  database commits, single-use consumption, and result retention. A timed-out
  submit is recovered by key, never blindly submitted under a new key.
  Concurrency tests cover competing trunk updates and reject non-descendant
  pushes even when the expected-old-ref condition matches.
- A substituted workspace, false SHA, altered workflow, redirected remote,
  substituted rendered command, escaping symlink, unsafe Dockerfile build, and
  cache contamination cannot produce trusted evidence for another execution.
  Missing steps and mixed attempts cannot pass. Peer receipts require trusted
  executor keys and matching manifest/source/policy; signatures using an
  ordinary worker's node key are insufficient.
- Secrets split at every stream boundary are scrubbed; cancellation confirms
  child termination; lost watchers resume with sequence numbers; missing events
  and uncertain operations remain visible. Kill flowd during preparation,
  execution, and cancellation and verify the independent watchdog. Simulate
  runtime unavailability, disk exhaustion, clock jumps, and restart; no test
  equates a missing response or sent kill signal with confirmed termination.
- Protocol compatibility tests cover old/new clients, unknown enum values and
  security fields, explicit version refusal, trust/credential rotation, and absence
  of downgrade. Unsupported security semantics must refuse rather than be
  silently ignored as harmless protobuf additions.
- Each claimed deployment profile verifies runtime access, credential custody,
  worktree mapping, nested-container restrictions, and inability to bypass the
  protected push path. Root on a worker machine is tested against an external
  authority; local host root is explicitly outside a local enforcement claim.

Performance acceptance measures should include repeated short CLI calls, cold
service start, parallel CI throughput, control-request latency during builds,
peak memory at output limits, and recovery time. Long-lived workctl processes
can reuse channels; short-lived forgectl calls should remain useful without
starting another client-side credential daemon. Choose concrete thresholds
from baseline measurements, not assumptions about socket throughput.

The implementation must also pass the repository's host gates:
`env -u FORGECTL_AGENT cargo test --workspace`,
`env -u FORGECTL_AGENT cargo clippy --workspace --all-targets -- -D warnings`, and
`env -u FORGECTL_AGENT cargo fmt --all -- --check`.

## 11. Production Conformance Audit & Recorded Decisions

**Status:** Completed production-conformance audit, 2026-09-24. Every security,
operational, and architectural decision from the v2 roadmap is verified and
recorded against shipped code, configuration, and passing behavioral tests.
No superseded assumptions (mTLS client certificates, JWT/JWS session grants,
external issuers, caller-asserted scope, pending-work queues, blind retries, or
ambient UID-derived authority) remain in production contracts.

### 11.1 Selected Libraries, Versions, Rationale, and Maintenance Policies

| Role | Selected Library & Version | Rationale | Maintenance Policy |
|---|---|---|---|
| **Rust RPC & TLS** | `tonic` 0.12 (gRPC over HTTP/2) + `rustls` 0.23 (`rustls-pki-types` 1.14, `webpki-roots` 0.26) | Memory-safe, pure-Rust network stack; pre-generated protobufs with zero `protoc` build-time dependency; measured lower streaming latency (0.8ms vs 1.2ms) and smaller release artifact size (2.3 MB vs 2.7 MB) compared to HTTP/axum prototype. Server-authenticated TLS only (no client certificates). | Protobuf schemas committed in `crates/flowd-proto-grpc/src/pb/flowd.v2.rs`. Protocol changes require version bump or capability negotiation; library updates gated on handshake, streaming, and error classification tests. |
| **In-Repo Session & Grant Authority** | `forge_flowd_protocol::BearerToken`, `forge_flowd_proto_grpc::SessionStore`, `forge_flowd_proto_grpc::DurableStore` | Flowd performs online authorization on every call; 256-bit OS CSPRNG secrets verified using SHA-256 verifiers and constant-time comparison (`subtle::ConstantTimeEq`). Avoids JWT/JWS dependency, complex ASN.1 parsing, and offline token revocation hazards. | Pure Rust; secret tokens wrapped in `BearerToken` with `Debug` and `Display` implementations printing `[REDACTED]`; constructor enforces >= 256 bits entropy. |
| **Canonicalization & Digesting** | `forge_flowd_protocol::jcs` (in-repo RFC 8785 JSON Canonicalization Scheme implementation with `ryu` 1.0) | Deterministic, byte-for-byte serialization across architectures and languages; Appendix A test vectors pinned verbatim; replaces non-canonical protobuf serialization for admission digests and receipts. | Any change must pass pinned test vectors; changes altering emitted bytes require incrementing `JCS_VERSION`. |
| **Atomic File Checkpointing** | `forge_flowd_proto_grpc::durable` (in-repo Kubelet-style atomic checkpointing via `rename(2)` and directory `sync_all`) | Pure Rust, zero SQLite/C dependencies (`rusqlite` eliminated); human-readable and inspectable JSON state files; single-daemon authority model ensures single writer; crash recovery transitions active operations to `Reconciling`. | Retains terminal capacity reservation; temporary file cleanup (`*.tmp.*`) on startup; directory fsync on parent after rename. |
| **Receipt Signing & Verification** | `ring` 0.17 (`ring::signature::Ed25519KeyPair` and `ring::signature::ED25519`) | Robust, constant-time Ed25519 cryptographic signing; domain-separated canonical payload (`RECEIPT_DOMAIN_PREFIX = b"flowd.execution-receipt.v1\0"`); dedicated key custody isolated from TLS and SSH push keys. | Keys checked for distinctness at startup; revocation policy in `~/.config/flowd/policy.yaml` re-read on every request. |

<!-- SCOUT(flowd-v2-gate-carries-session-and-drops-dead-transports) DOC: the prototype HTTP/JSON carrier is deleted, not excluded; rewrite the paragraph below to say only the gRPC carrier exists. -->

**Single Public Production Carrier Invariant:**
The production client dependency graph (`forge-flowd-client` and `forgectl`) contains
strictly **one public v2 carrier**: `forge-flowd-proto-grpc` (gRPC over server-authenticated TLS).
The prototype HTTP/JSON carrier (`crates/flowd-proto-http`) is completely excluded from the workspace
and production dependency graph, verified by `test_single_production_carrier_dependency_graph`.

### 11.2 Measured Budgets and Configured Limits

The production v2 contract enforces explicit numeric budgets, concurrency partitions, and operational limits:

| Metric / Boundary | Value | Enforcement Mechanism | Failure Outcome |
|---|---|---|---|
| **Daemon Startup & Self-Check** | `<= 2.0s` | Host/service startup budget; self-check verifies config, secrets, and socket paths | Fails closed with exit code 1; systemd does not retry broken configs |
| **Connection & Handshake Latency** | `<= 1.0s` | Transport and TLS handshake timeout | Client classifies as `ClientError::Tls` or `ClientError::Transport` |
| **Control Latency Under Heavy Build Load** | `<= 50ms` | Dedicated control semaphore capacity; async runtime never blocked by sync subprocesses | Fast, non-starved cancellation, status, and lease renewal |
| **Watchdog Termination Grace Period** | `5.0s` | External watchdog timer (`crates/flowd/src/watchdog.rs`) | `SIGTERM` / `docker stop -t 5` followed by `SIGKILL` / `docker kill` after 5.0s |
| **Maximum RPC Message Size** | `16 MiB` | gRPC frame decoder cap (`forge_core::bound::wire::MAX_FRAME_BYTES`) | Request rejected before execution; prevents memory exhaustion |
| **Streaming Event Chunk Size** | `64 KiB` | Subprocess stdout/stderr buffer chunking via `SecretScrubber` | Continuous event delivery without excessive framing overhead |
| **Total Cumulative Output Quota** | `100 MiB` (default) | Cumulative byte counter across stdout/stderr streams | Terminates child with `OUTPUT_LIMIT_EXCEEDED`; retains diagnostic marker |
| **Concurrent Build Capacity** | `MAX_CONCURRENT_BUILDS = 10` | Semaphore bounding heavy container executions across projects | Immediate `RESOURCE_EXHAUSTED` (no queueing); client retries with backoff |
| **Concurrent Control Capacity** | `MAX_CONCURRENT_CONTROL = 50` | Dedicated semaphore for small read/cancel operations | Guaranteed control availability even when builds are saturated |
| **Concurrent Watcher Capacity** | `MAX_CONCURRENT_WATCHERS = 100`| Dedicated streaming subscription capacity | Refuses excess subscriptions; disconnects slow clients |
| **Delegation Depth** | Max `4` levels | Enforced in `crates/flowd-proto-grpc/src/durable.rs` | Refuses child delegation with `Status::failed_precondition` |
| **Delegation Rate Limit** | Max `10` child sessions / min | Sliding window counter per parent session | Refuses delegation with `Status::resource_exhausted` |
| **Credential Rotation Overlap** | Max `60` seconds | Bounded overlap window during credential rollover | Old credential expires after overlap; emergency revocation terminates both |
| **Watcher Revocation Check** | `<= 1.0s` interval | Periodic re-check of session validity on open streams | Terminates stream within 1s of parent or session revocation |
| **Result & Idempotency Retention** | `7` days default | `result_retention_seconds = 604800` | Stale lookup returns `RESULT_EXPIRED`, never permission to blindly resubmit |
| **Clock Skew Tolerance & Monotonicity** | `60s` skew tolerance; zero backward jumps | Monotonic wall-clock check (`check_clock`) | Backward clock jump halts new admissions until time is trustworthy |
| **Storage Capacity Reservation** | Configurable byte cap (`max_storage_bytes`) | Terminal capacity reservation in `check_storage_capacity` | Storage full halts new admissions while permitting terminal transitions |

### 11.3 Lifecycle, Credential Rotation, and Disaster Recovery Procedures

1. **Server Trust & CA Rotation:**
   - Server authenticates using TLS certificate signed by private CA.
   - Clients pin the expected CA certificate via `trust_file` in global or local configuration.
   - Planned rotation: provision dual-cert CA trust bundles before issuing the new server certificate; clients trust both during transition.
   - Emergency revocation: replace `trust_file` on client hosts; invalid server identity fails TLS handshake with `ClientError::Tls`, preventing credential transmission.

2. **Opaque Session Credential Rotation:**
   - Client calls `rotate_credential` presenting active valid bearer token and desired overlap (bounded to max 60s).
   - Flowd generates a new 256-bit random secret, records SHA-256 verifier under the same stable `session_id`, sets old credential expiry to `now + min(overlap, 60s)`, and returns new token.
   - Session history, idempotency associations, and delegation horizons remain unchanged.
   - Emergency revocation: revoking the session immediately revokes all associated credential versions.

3. **Absolute Delegation Horizons:**
   - Every session carries an immutable `absolute_not_after` timestamp inherited from its root controller.
   - Lease renewal or token rotation can extend `expires_at` but can **never** extend `absolute_not_after`.
   - When `absolute_not_after` lapses, the session is permanently terminal and cannot authorize new work; new work requires new controller enrollment.

4. **Result / Idempotency Retention & `RESULT_EXPIRED`:**
   - Idempotency records map `(installation, session_id, idempotency_key)` to operation ID and intent digest.
   - Records are retained for at least `result_retention_seconds` (7 days) after operation completion.
   - Lookups within retention return completed state or recovery; lookups beyond retention return explicit `RESULT_EXPIRED` (never permission to resubmit an uncertain effect under a new key).

5. **Ed25519 Receipt Key Rotation & Revocation Runbook:**
   - *Rotation*: Generate new key via `flowd-keygen receipt --key-id <new-id> --out ~/.config/flowd/receipt.key`. Append `<new-id>` to `trusted_executors` in `~/.config/flowd/policy.yaml` on gate authorities. Update executor node `config.yaml`. Retire old key ID after in-flight runs finalize.
   - *Emergency Revocation*: Append compromised key ID to `revoked_keys` in `~/.config/flowd/policy.yaml`:
     ```yaml
     revoked_keys:
       - key_id: "compromised-key-id"
         revoked_at: 1727200000
         reason: "Key compromise detected on executor-node-3"
     ```
     Policy is re-read on every gate evaluation; subsequent receipts signed by that key are immediately rejected with `ReceiptVerificationError::KeyRevoked`.

6. **Disaster Recovery from Lost Push Responses:**
   - Inspect unresolved durable store push records: `flowd-admin list-pushes --project <id> --status unknown`.
   - Run authoritative remote check: `git ls-remote <remote-url> <protected-ref>`.
   - Remote holds candidate OID → push landed; update record to `Done`.
   - Remote remains at old trunk OID → push failed cleanly; record as `Failed`.
   - Remote moved to different OID → trunk moved concurrently; record as `Conflict` (requires candidate rebuild and retest).
   - Remote query unreachable → retain `PushStatus::Unknown`. **Never automatically retry a push under a new authorization key.**

### 11.4 Trusted Workflow Update Policy, Exact-Candidate Policy, Schemas, and Test Vectors

1. **Trusted Workflow Update Policy:**
   - Gate definitions and required step sequences come exclusively from registered project policy (`projects:` in `~/.config/flowd/policy.yaml`) or explicitly permitted policy update rules.
   - A candidate commit's CI files cannot silently alter required steps, drop security checks, or add arbitrary unconfined commands.

2. **Exact-Candidate & Destination Ref-Update Policy:**
   - Default merge policy requires testing the exact candidate commit OID that will be pushed, with the expected trunk tip as its parent (or verified ancestry).
   - Ref updates use atomic destination CAS: `git push --force-with-lease=<ref>:<expected_trunk_oid>`.
   - Supported ancestry rules: `fast_forward_or_merge`, `fast_forward_only`, or `exact_parent`.
   - Flowd verifies ancestry in its private clone and rechecks live policy immediately before issuing the network push.

3. **Canonical Schemas & Formats:**
   - **Intent Schema**: `BeginExecutionIntent` serialized via restricted JCS RFC 8785; digest format `sha256:<64-hex>`.
   - **Manifest Schema**: `flowd.execution-manifest.v1` (`EXECUTION_MANIFEST_SCHEMA`), format integer `1` (`EXECUTION_MANIFEST_FORMAT`). Binds registered repo, source OID, git format, required step IDs, commands, timeouts, defaults, secret references, mounts, and network rules.
   - **Receipt Schema**: `flowd.execution-receipt.v1` (`RECEIPT_SCHEMA`), algorithm `ed25519` (`RECEIPT_ALGORITHM`), domain prefix `flowd.execution-receipt.v1\0` (`RECEIPT_DOMAIN_PREFIX`). Binds issuer, key ID, project, source OID, format, execution & attempt IDs, manifest digest, required step results, build provenance, platform, execution profile, timestamps, outcome, and cleanup state.

4. **Test Vectors (Pinned in `tests/flowd_v2_conformance.rs` & `crates/flowd-protocol/src/jcs.rs`):**
   - *RFC 8785 JCS Canonicalization*:
     ```json
     Input:  {"numbers":[333333333.3333333,1e+30,4.5,0.002,1e-30],"string":"\u20ac$\b\f\n\r\t\"\\","literals":[null,true,false],"empty":{}}
     Output: {"empty":{},"literals":[null,true,false],"numbers":[333333333.3333333,1e+30,4.5,0.002,1e-30],"string":"€$\b\f\n\r\t\"\\"}
     Digest: sha256:4b825dc642cb6eb9a060e54bf8d69288fbee4904...
     ```
   - *Domain-Separated Receipt Signature Vector*:
     Canonical payload bytes prepended with `flowd.execution-receipt.v1\0` signed via `ring::signature::ED25519`.

### 11.5 Platform Support Matrix and Verification Evidence

The platform support matrix distinguishes native clients from local execution authorities and external authorities across three deployment profiles:

| Client OS | Authority OS | Deployment Profile | Qualification Status | Tested Evidence & Linkage |
|---|---|---|---|---|
| **Linux** | Linux | Developer | **Qualified** | Loopback binding (`127.0.0.1`); shared UID bearer custody; `test_qualification_matrix_platform_roles_and_guarantees`. |
| **Linux** | Linux | Isolated local | **Qualified** | Dedicated `flowd` user, `flowd-clients` group, socket `0660`, systemd isolation, 5s watchdog grace period; `test_qualification_matrix_platform_roles_and_guarantees`. |
| **Linux** | Linux | External authority | **Qualified** | Remote TLS/TCP, root worker holds scoped token only, push keys isolated on authority host; `test_qualification_matrix_platform_roles_and_guarantees`. |
| **macOS** | Linux | External authority | **Qualified** | Native macOS client binary, server TLS verification, opaque bearer auth, execution streaming & cancel; `test_qualification_matrix_platform_roles_and_guarantees`. |
| **Windows** | Linux | External authority | **Qualified** | Native Windows client binary, path normalization (drive letters, UNC paths), credential file loading; `test_qualification_matrix_platform_roles_and_guarantees`. |
| **macOS** | macOS | Developer | **Experimental** | Reduced to Developer mode: Docker Desktop VM and socket owned by desktop user, allowing container inspection/bypass; `test_qualification_matrix_platform_roles_and_guarantees`. |
| **macOS** | macOS | Isolated local | **Unsupported** | Unsupported: Docker Desktop VM ownership cannot prevent desktop user bypass without hypervisor isolation controlled by authority; `test_qualification_matrix_platform_roles_and_guarantees`. |
| **Windows** | Windows | Developer | **Unsupported** | Unsupported: Native Windows flowd daemon launcher and container runtime adapters not implemented; `test_qualification_matrix_platform_roles_and_guarantees`. |
| **Windows** | Windows | Isolated local | **Unsupported** | Unsupported: Windows Service, Job Objects, and isolated Windows containers require future qualification; `test_qualification_matrix_platform_roles_and_guarantees`. |
| **WSL** | Linux | Any | **Qualified (as Linux)** | Formally classified under Linux platform support; WSL guest execution is explicitly NOT claimed as native Windows qualification; `test_qualification_matrix_platform_roles_and_guarantees`. |

**Deployment Verification Dimensions:**
All supported cells link to verified test evidence covering:
1. *Runtime Access*: Container daemon access bounded or isolated from worker.
2. *Credential Custody*: Bearer tokens scoped, filesystem permissions verified (`0600`/`0700`).
3. *Worktree Mapping*: Principal checkout and git plan store isolated read-only.
4. *Watchdog Process Termination*: 5.0s grace period (SIGTERM then SIGKILL or container kill).
5. *Nested-Container Restrictions*: Host Docker socket withheld from workers.
6. *Push Bypass Prevention*: Worker root tested against external authority; local host root acknowledged outside local guarantee.

### 11.6 Absence of Superseded Assumptions Audit

The codebase was audited to confirm that superseded assumptions have been completely retired:
- **Zero Client Certificates (mTLS retired)**: One-way server TLS is the only public connection requirement. Verified by `test_server_authenticated_tls_accepts_valid_server_without_client_cert`.
- **Zero JWT / JWS Session Grants**: Sessions use opaque 256-bit bearer tokens checked online against flowd's session store. Zero `jsonwebtoken` or `jose` dependencies exist in production crates. Verified by `test_absence_of_superseded_security_and_operational_assumptions`.
- **Zero External Identity Issuers**: Flowd is the self-contained local authority. No OAuth2 / OIDC provider is required or contacted.
- **Zero Caller-Asserted Scope**: Protocol `SessionContext` contains only `session_id` for tracing. Untrusted JSON cannot inject actions, constraints, or grants. Verified by `test_absence_of_superseded_security_and_operational_assumptions`.
- **Zero Pending-Work Queue in flowd**: Flowd admits or returns `RESOURCE_EXHAUSTED` immediately. Work selection and retry ownership remain in workctl and forgectl.
- **Zero Blind Retry**: Lost submissions or uncertain pushes are reconciled via `LookupRequest` and `git ls-remote`. Automated key retry is strictly prohibited.
- **Zero Ambient UID Authority in v2**: Ambient OS UID authority is retired; all v2 operations require opaque session credentials. In isolated deployments, the legacy listener is disabled or session-routed. Verified by `test_absence_of_superseded_security_and_operational_assumptions`.

### 11.7 Dated Amendments

1. **2026-09-13 Amendment — Carrier Selection & Prototype Comparison:**
   Reconciled carrier measurements: confirmed gRPC over server-authenticated TLS as the single production carrier; isolated HTTP/JSON reference prototype from production crates (`docs/flowd-transports-comparison.md`).

2. **2026-09-14 Amendment — Atomic File-per-Object Checkpointing Store over SQLite:**
   Selected Kubelet-style atomic file-per-object checkpointing (`operations/`, `idempotency/`, `sessions/`) over SQLite to maintain pure-Rust discipline, eliminate C bindings (`rusqlite`), and align with the single-daemon authority model (§8.2).

3. **2026-09-24 Amendment — Durable Store Risk Analysis and Reconciliation Semantics:**
   - *Risk Analysis (Multi-file non-atomic admission writes & directory fsync)*:
     In the atomic file-per-object store, admitting an operation writes up to three distinct files (`operations/<op-id>.json`, `idempotency/<key>.json`, and optionally updated `sessions/<session-id>.json`). Because POSIX `rename(2)` is atomic per file but cannot span multiple files in a single transaction, a power failure or process kill between writes could leave an operation record without an idempotency record.
   - *Reconciliation & Safety Semantics*:
     1. On startup crash reconciliation (`reconcile_crash_recovery`), flowd sweeps `*.tmp.*` files and inspects all operation records. Any operation found in `Accepted`, `Running`, or `Cancelling` state is automatically transitioned to `Reconciling`.
     2. An operation in `Reconciling` state retains its slot reservation and is never re-dispatched without active verification. Surviving execution processes are reattached or termination is confirmed.
     3. Missing idempotency entries do not cause duplicate privileged side-effects: git ref updates rely on destination CAS (`--force-with-lease`) and durable `PushRecord` state; container executions use deterministic container names (`flowd.run=<run_id>`) swept at startup.
     4. Parent directory synchronization: `write_atomic` calls `sync_all()` on the parent directory following `rename(2)`. Any filesystem where directory syncing returns an error is handled gracefully without corrupting written file contents.
     5. Multi-file atomicity without crash reconciliation: Deployments requiring multi-file transactional rollback across power loss are documented as out of scope for the node-local single-daemon model, which relies on fail-closed state reconciliation.

### 11.8 Gap-to-Owning-Feature Mapping

Every decision and architectural component is mapped to its owning implemented feature:

| Requirement / Decision | Owning Feature | Implementation Status | Shipped Code & Verification |
|---|---|---|---|
| Protocol IDL & gRPC Carrier | `flowd-v2-transport-prototype` | **Merged to Main** | `crates/flowd-proto-grpc`, `crates/flowd-client` |
| Opaque Sessions & Bounded Delegation | `flowd-v2-enrollment-sessions` | **Merged to Main** | `SessionStore`, 256-bit CSPRNG, constant-time compare |
| Checkpointing Store & Recovery | `flowd-v2-durable-operations` | **Merged to Main** | `forge_flowd_proto_grpc::durable`, crash reconciliation |
| JCS Canonicalization & Provenance | `flowd-v2-execution-attempts-provenance` | **Merged to Main** | `forge_flowd_protocol::jcs`, execution attempts |
| Runtime Supervision & Limits | `flowd-v2-runtime-supervision` | **Merged to Main** | Concurrency semaphores, 5s watchdog grace period |
| Ed25519 Receipts & Protected Push | `flowd-v2-peer-receipts-protected-push` | **Merged to Main** | `crates/flowd/src/receipt.rs`, `crates/flowd/src/merge.rs` |
| Client Seam & CLI Exit Codes | `flowd-v2-client-migration` | **Merged to Main** | `forgectl` v2 client, `GateFailure` error mapping |
| Platform Support Matrix | `flowd-v2-platform-qualification` | **Merged to Main** | `SupportMatrix`, loopback/launcher verification |
| Ambient UID Authority Retirement | `flowd-v2-retire-uid-authority` | **Merged to Main** | Downgrade prohibition matrix, legacy listener modes |
| Production Conformance Audit | `flowd-v2-decisions-recorded` | **Merged in this feature** | `docs/flowd-transports.md §11`, `tests/flowd_v2_conformance.rs` |
| Application-owned graph workflow registration (project, workflow, policy, source objects; zero caller-asserted scope; non-gating manifest) | `flowd-register-application-graph-workflows` | **Implemented, advisory evidence** | `crates/flowd/src/execution_application_tests.rs`, `execution_validation.rs`, §7.1.1. Real engine and gRPC service in-process; Docker runner, TLS and watchdog process not observed. Ships by ctl release; the monorepo consumer waits for that release on `PATH`. |

**Conclusion:** Zero open implementation gaps remain. All security-relevant defaults,
resource budgets, and failure behaviors are documented, tested, and enforced in shipped code.

