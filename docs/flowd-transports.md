# Communication and authority for agent-operated workflows

Status: design proposal, 2026-09-09. This paper proposes changes; it does not
describe a completed migration or supersede the current
[daemon specification](technical/daemon.md). Implementation observations are
based on source at `8e798f9638124509de462f9950eb8b661578af4f`. The transport,
authorization, execution lifecycle, and portability decisions below should be
adopted together rather than inferred from changing a socket type.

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
HTTP/2 and mutually authenticated TLS/TCP as the portable baseline, with scoped
session authorization checked by flowd on every operation. Unix sockets may
remain a compatibility transport, but connecting through one must not create
authority unavailable through TCP.

This design keeps workctl responsible for orchestration, forgectl responsible
for the plan and derived forge facts, and flowd responsible for authorizing and
executing privileged operations. It introduces no central plan service. Strong
enforcement requires placing the authority and protected resources beyond the
worker's administrative reach. A same-user developer installation remains
useful, but cannot honestly promise resistance to a hostile process with that
user's full privileges.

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
| Authentication | Which enrolled key controls this connection? | Mutual TLS with session identities |
| Authorization | What may this session do now? | Scoped grants, live policy, resource checks |
| Enforcement | Can the requester bypass that decision? | Protected execution and credentials outside its control |

TCP provides a reliable, ordered byte stream, not application message boundaries
or operation semantics. A mature RPC implementation supplies useful machinery
above it, but the application still owns admission limits, durable results,
subprocess cancellation, and authorization. See
[RFC 9293](https://www.rfc-editor.org/rfc/rfc9293.html).

## 2. What the project has today

The [daemon design](technical/daemon.md) specifies one local stream socket,
`/run/flowd/flowd.sock`, with one length-prefixed JSON request and response per
connection. A separate flowd user holds policy, secret sources, Docker access,
the run ledger, and a trunk-push credential. The original
[design revision](technical/flowd.md#revision-2026-09-03-flowd-is-a-daemon)
correctly identifies why putting that logic inside the caller's process did not
protect resources from the caller.

The current implementation has several properties relevant to this proposal:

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
processes that can read it or control its owner. TLS authenticates possession
of a key, not human intent.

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
rights, but root on that worker can use any session keys accessible there.
Treat the combined authority of all credentials resident on a worker as that
worker's compromise budget. Distinguishing hostile sibling agents requires
separate protected credential holders or separate worker isolation domains;
issuing several certificates into one unrestricted account does not provide it.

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
needs a bounded execution admission queue, not a replacement for workctl or the
git-backed plan. Shared memory and file/FIFO mailboxes similarly offer little
advantage for this control-heavy workload once synchronization, ownership, and
recovery are included.

### 4.6 Decision

Use gRPC over mutually authenticated TLS/TCP as the v2 baseline on every client
platform. Default to loopback; enable a specific non-loopback listener only for
an explicitly enrolled container, VM, or remote deployment. Keep raw TCP,
unauthenticated loopback, and implicit credential downgrade out of the v2
contract.

The decisive advantage is a common endpoint across processes, containers, and
OS boundaries once session authorization is required anyway. Unix sockets may
remain for migration or a demonstrated local integration need. Do not require
three native IPC implementations before shipping the portable client.

## 5. Proposed ownership and interfaces

The project boundaries from [architecture.md](architecture.md) and
[multimaster-forge.md](technical/multimaster-forge.md) remain central:

| Component | Responsibility in the proposal |
|---|---|
| workctl | Choose work, manage worker lifetimes, invoke vendors, and correlate generic session IDs with agent sessions; obtain only delegated authority |
| forgectl / forge-ci | Read the local plan, derive forge facts, translate run and gate operations, and use the shared flowd client; remain unaware of models and prompts |
| flowd | Authenticate sessions, enforce grants and limits, execute confined steps and protected git actions, and own durable operation records |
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
    C -->|mTLS plus scoped session grant| F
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

## 6. Enrollment, session identity, and authorization

### 6.1 A small authority without a mandatory identity service

Each flowd installation has an installation identity and protected enrollment
configuration. Bootstrap establishes its server trust anchor and an operator
credential through a trusted installer or an independently verified fingerprint.
Do not trust the first process listening on the configured port. A discovered
address is a routing hint; server authentication remains mandatory.

For a single installation, flowd can issue short-lived session certificates and
authorization grants under operator-configured policy. No OAuth server or
organization-wide CA is required. Organizations can configure a trusted
external issuer later, but accepting that issuer must not bypass flowd's own
policy. Keep TLS CA keys, grant-signing keys, trunk-push keys, and existing
forgectl node-pairing keys separate in purpose and custody.

The operator enrolls a controller with a bounded maximum scope. workctl may use
that controller credential to request child sessions, but it cannot sign or
expand grants itself. flowd verifies the parent and issues the intersection of
parent authority, requested scope, and current local policy. Revoking a parent
revokes its descendants. A controller is only protected from its children when
deployment isolation actually prevents them reading or exercising its
credentials. In developer mode that is an acknowledged limitation.

Certificates authenticate sessions. Authorization additionally names permitted
operations, resource bindings, expiration, and limits. A human-readable agent
name is metadata associated with an issued session, not the authentication
mechanism. A shell user may enroll through the same generic mechanism without
flowd needing to know an LLM exists.

The enrolling client generates its session key and proves possession during
enrollment; flowd need not distribute private keys. Renewal requires a still
authorized session or controller, preserves or narrows scope, and issues a new
certificate-bound grant when the certificate changes. Keep overlapping server
trust anchors for deliberate rotation, with a bounded transition period.
Failure to renew never re-enrolls the client automatically as an operator.

### 6.2 Grant representation and checking

There are several plausible authorization representations. Static roles on
client certificates are simple but too coarse for exact revisions and live
delegation. An opaque grant ID bound to the authenticated session, with all
scope held in flowd's database, is a strong and simpler alternative for a
single authority. Signed grants make the delegated scope an independently
verifiable artifact and support an external issuer later, but introduce signing
key rotation and parser requirements. They do not remove the live state needed
for revocation, quotas, or single-action admission. This proposal prefers
signed grants for explicit delegation; the prototype should compare their
operational cost against opaque grants before fixing the wire representation.

Use a narrowly specified signed grant format implemented with maintained
cryptographic libraries. A JWT/JWS profile is a plausible concrete choice:
pin allowed algorithms and issuer keys, require issuer/audience/type/time
validation, and reject unsupported critical semantics. These requirements
follow [JWT best practices, RFC 8725](https://www.rfc-editor.org/rfc/rfc8725.html);
they are not fulfilled by merely decoding JSON.

Bind a grant to the session's client certificate so copying the grant alone
does not permit use on a different authenticated connection. The certificate
thumbprint mechanism in
[RFC 8705](https://www.rfc-editor.org/info/rfc8705/) provides a standard pattern.
Adopting that binding does not require implementing the entire OAuth protocol
or claim OAuth interoperability for this project-specific grant. A stolen
grant and its associated usable private key still carry the delegated rights.

An illustrative grant payload, before signing, is:

```json
{
  "iss": "flowd:installation-42",
  "aud": "flowd:installation-42",
  "sub": "session-8f31",
  "jti": "grant-c612",
  "parent": "controller-session-19",
  "nbf": 1788955200,
  "exp": 1788955500,
  "cnf": { "x5t#S256": "<session-certificate-thumbprint>" },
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

flowd checks signature, audience, certificate binding, session/parent status,
expiry, action, project, resource scope, and the current policy before admitting
an operation. Recheck relevant policy and grant validity before a queued
operation starts. Authority is always the intersection, never a union that lets
one permissive layer override another. UID, SID, and PID can enrich records or
restrict admission further; they cannot manufacture missing session authority.

Charge concurrency and cumulative resource budgets to the parent session tree
as well as each child. Creating more child sessions or requesting another token
must not multiply a controller's allocation. Long-lived watches recheck session
expiry and revocation and close when access ends; authentication at the start
of a stream is not permission to read indefinitely.

Short expiry bounds use when disconnected, but is not immediate revocation.
Keep active sessions, parent relationships, and revocations in flowd's durable
local authority state. Initially use installation-local issuance so every
request sees local revocation state. An external issuer integration must define
its revocation freshness and fail-closed behavior before being enabled.

A grant may allow repeated bounded run submissions. A merge authorization
should instead bind the exact project, feature, head object, approved workflow,
expected trunk object, and destination. Restricting that operation does not
require human approval for every merge: an enrolled controller can request it
under standing policy, subject to flowd's own execution evidence and checks.
Expiry controls admission; accepted runs have separately enforced runtime and
lease limits. Emergency revocation prevents new work and requests cancellation
of running work where cancellation is safe. A push already in progress may
complete; its result must still be reconciled and recorded.

### 6.3 Credential handling and confused authority

Never place controller credentials in project files, the plan store, worker
environment dumps, prompts, logs, or image layers. Supply only the child
session's required credential to its client, using an inherited handle or
restricted runtime credential location suitable for that deployment. Handle
inheritance reduces accidental disclosure; it does not isolate an unrestricted
same-user attacker. Do not pass the client's grant into the CI subprocess just
because that subprocess was launched by the client.

A container genuinely needing further operations receives an explicitly
delegated child session with a strict subset of rights. A generic broker that
accepts arbitrary requests and signs them with a stronger credential would
defeat this scheme. Enrollment is a separate administrative surface with
separate permissions, unavailable to ordinary run credentials.

## 7. Execution integrity and container boundaries

Successful authentication does not make a submitted execution specification
true. flowd must resolve registered project IDs to authoritative repository
locations, approved execution policies, and fixed push destinations. A caller
cannot nominate an arbitrary host path or git URL and thereby enlist flowd's
privileged credentials against it.

For gate-quality runs, flowd fetches the named immutable source object into its
own execution storage and verifies the object it checked out. It validates the
workflow against the project's approved policy and computes the executed
workflow digest itself. A requested hash is an expected value to compare,
never a fact to copy into the ledger. The workflow parser can be shared without
teaching flowd about feature scheduling or prompt execution.

Execution evidence binds at least project ID, source object and object format,
workflow digest, resolved image digest and target platform, execution profile,
operation ID, and outcome. Policy defines whether CI must cover a feature head
or the exact merge candidate. If the latter, materialize and test that candidate
before pushing it; a passing feature head does not automatically prove a new
merge commit. flowd verifies the actual pushed object against the accepted
evidence and expected trunk ref.

For a workflow with several required steps, a single successful step is not a
passing workflow. Bind each step result to the same verified execution manifest
and require the entire policy-designated set before allowing a merge. workctl
or forge-ci still orders those submissions; flowd validates completeness for a
gate without selecting work from the plan. Trusted workflow changes require an
operator-approved policy update, or a pre-authorized rule for adopting them;
editing the candidate branch's CI file cannot silently redefine a passing gate.

To bind authorization to structured operation arguments, define one versioned
normalization of the execution specification, including defaults. Do not hash
arbitrary protobuf serialization and assume canonical bytes. One workable
option is a restricted JSON representation serialized through
[RFC 8785 JCS](https://www.rfc-editor.org/rfc/rfc8785.html), with cross-language
test vectors. Hash algorithm, schema version, and git object format are
explicit. Sensitive environment values must not leak into public digest
manifests; use protected secret references and authority-recorded versions.

Developer runs may use registered mutable workspaces for iteration, but those
results must not satisfy a protected merge gate. Remote runs accept source
objects or explicitly bounded artifact uploads, not a laptop's absolute path.
Workspace edits and results return as authorized artifacts or git objects. Any
archive importer rejects traversal, escaping links, and excessive expansion.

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

## 8. RPC and operation lifecycle

### 8.1 A bounded service surface

Define typed run and gate requests, rather than a privileged generic shell RPC.
Run commands remain opaque to forgectl's result interpretation: exit status
determines the conclusion; no parsing arbitrary cargo/pytest output for trust.
flowd may validate command specifications and runtime policy without reviewing
source or interpreting an agent's intentions.

| Method | Meaning |
|---|---|
| `GetServerInfo` | Authenticated protocol/build/profile information; no plan or grant enumeration |
| `PreviewRun` | Resolve one concrete request without starting it; still requires scoped authorization |
| `SubmitRun` | Validate and durably admit a bounded execution; return its operation ID |
| `PerformGate` | Admit a typed gate action with exact arguments and an idempotency key |
| `GetOperation` | Return authorized state/result for an admitted operation |
| `WatchOperation` | Stream authorized, scrubbed events after a sequence number |
| `CancelOperation` | Request cancellation with an explicit result such as stopping, completed, or too late |
| `RenewOperationLease` | Extend a renewable run lease within policy; never expand authorization |

Enrollment/session administration has separate methods and credentials. Method
names are proposed interfaces, not currently available commands.

`GetOperation` and `WatchOperation` intentionally amend daemon.md's blanket
“no query surface” restriction. They answer questions about operations flowd
already owns, enabling recovery and bounded streaming. They do not expose the
plan DAG, enumerate policy, or make flowd a forge status server. An operation ID
is not an access credential; ownership and delegated project scope are checked
on every read, cancellation, and watch.

### 8.2 Persistence and replay

```mermaid
stateDiagram-v2
    [*] --> Accepted: authorize and journal
    Accepted --> Running: recheck and allocate
    Accepted --> Refused: expired or policy changed
    Accepted --> Cancelled: cancel before execution
    Running --> Succeeded
    Running --> Failed
    Running --> Cancelling: cancel or lease expires
    Cancelling --> Cancelled: process termination confirmed
    Running --> Reconciling: daemon crash or uncertain effect
    Reconciling --> Succeeded: completion verified
    Reconciling --> Failed: failure verified
    Reconciling --> Unknown: effect cannot be established
```

flowd durably records an accepted request before acknowledging it or starting
its effect. Use transactional local storage for operation state, idempotency
keys, session revocation, and resource reservations; an embedded journal/store
such as SQLite is sufficient and does not replace the git-backed plan. Emit
JSONL audit output from committed records rather than relying on unrelated
file appends to be one atomic transaction. Protect the database and spool under
the same authority boundary as the keys.

Audit events record the authenticated session, its issuing controller and grant
ID, the matched policy version, verified request digest, optional OS peer
identity, executor installation, operation ID, and outcome. Do not log usable
tokens or secret values. For caller-local writes such as `set-ci` and `import`,
record permission to write rather than falsely claiming flowd performed the
write; the agent still owns those files. Protected merges rely on execution
evidence, not that local declaration. In developer mode the local audit is
editable by the operator's account; independent retention is needed if records
must survive compromise of that account.

Associate `(issuer, subject, idempotency_key)` with a normalized request digest
and operation ID. An identical authorized retry returns the existing operation;
the same key with different arguments is a conflict. Persist that association
across restart. A single-action grant is consumed atomically by admission and
bound to that operation, so retrying it does not create another action. Rejected
authentication must not reserve a valid caller's keys. Limit retained keys and
operations through policy; after documented retention expiry return an explicit
expired/unknown result rather than promise deduplication forever.

Include an authority-issued admission epoch in idempotency keys and reject new
admissions from retired epochs. Keep records for the entire accepted retry
window before retiring that epoch. This makes a retry after garbage collection
recognizably stale instead of indistinguishable from a new request. Certificate
renewal preserves the logical session ID; it does not reset that retry history.

There is no general exactly-once guarantee across the journal, Docker, and git.
Use operation IDs in runtime labels; reconcile containers and reserved slots
after a crash. For a push, record the intended new object and expected old ref,
perform the conditional ref update, and inspect the authoritative destination
when the response is lost. If later ref changes prevent a conclusive result,
report uncertainty. Never blindly re-run a possibly completed privileged action
or declare success because the client retried.

### 8.3 Deadlines, cancellation, and concurrency

Set explicit deadlines for connection establishment, TLS handshake, small RPCs,
and idle watchers. A run's maximum execution time is a separate server-enforced
limit. gRPC supplies deadline propagation, but does not set a deadline by
default; its server application must stop work it spawned. See the
[deadline guide](https://grpc.io/docs/guides/deadlines/) and
[cancellation guide](https://grpc.io/docs/guides/cancellation/).

In v2, losing a watch connection does not terminate a durably admitted run.
An operation lease and runtime limit bound unattended work, and explicit
cancellation terminates the owned process tree/container. This deliberately
changes v1's disconnect-aborts-run contract to support short-lived CLI callers
and reconnection. The caller can request a short renewable lease for attached
behavior; detached runs require a policy-granted lifetime. The daemon must keep
working until termination is confirmed, rather than equating cancelled RPC
delivery with a cancelled container.

Serve connections concurrently with bounded per-session and global admission,
message sizes, handshake costs, queue lengths, and event subscriptions. Use
separate capacity for small control requests so builds cannot exhaust the
service needed to cancel them. Serialize mutations within each protected
project clone; unrelated projects may proceed concurrently. Runtime processes
execute outside the network event loop. Durable reservations prevent restart
from forgetting the resources already in use.

### 8.4 Output and errors

Read subprocess pipes continuously into a bounded scrubbing pipeline. Match
secrets across chunk boundaries before anything enters the durable spool or
client stream; cap secret sizes and test overlapping patterns. Scope logs to
the operation and emit monotonically increasing event sequence numbers.
Disconnect a slow watcher when necessary and allow it to resume from retained
events. When retention has removed events, return an explicit gap.

Set separate limits for request metadata, event chunks, total retained output,
and per-run storage. On output quota exhaustion, terminate the run with
`OUTPUT_LIMIT_EXCEEDED` and retain a diagnostic marker; do not exhaust memory
or silently report success with missing evidence. Protocol flow control helps
manage delivery but does not bound application spools or subprocess output by
itself. See [gRPC flow control](https://grpc.io/docs/guides/flow-control/).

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
  trust: platform-config://flowd/installation-42/trust
  session: runtime-credential://flowd/current-session
```

The port and credential URI schemes are illustrative design values. Dynamic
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
enrollment on the worker-facing route, forward a host client certificate to all
containers, or enable a permissive browser gateway.

Linux can retain a protected system service. macOS and Windows need service
lifecycle, credential storage, ACL, path, process termination, and runtime
adapters beyond the portable RPC stack. A native client connecting to a Linux
execution authority is an earlier support milestone than a native flowd server
with all enforcement claims validated. WSL support is Linux execution support,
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

## 10. Migration and validation

Adopt this as a sequence of explicit plan features, with acceptance criteria and
tests. Authoring this proposal does not itself create or claim those features.
Use this repository's forgectl plan and feature merge workflow; no GitHub issue
or PR gate is introduced.

1. **Define guarantees and repair v1 boundaries.** Document the three profiles;
   fail closed on credential lookup errors; address blocking connections,
   bounded output, and cancellation discrepancies with behavioral tests.
2. **Extract the protocol/client seam and prototype v2.** Implement authenticated
   TLS/TCP and typed RPC in isolation. Compare gRPC with the JSON/HTTP alternative
   using actual CLI startup, build, streaming, and packaging measurements.
3. **Implement enrollment and scoped sessions.** Add delegation, revocation,
   certificate rotation, policy intersection, and separate administrative access.
   Keep controller credentials out of spawned workers.
4. **Implement durable operations and execution provenance.** Add transactional
   admission, resumable events, cancellation/leases, server-owned source
   materialization, registered project policy, and verified merge evidence.
5. **Migrate the shared forge-ci/forgectl client.** Preserve opaque CI commands,
   plan ownership, and workctl's orchestration boundary. Add precise CLI errors
   and explicit v1 endpoint configuration during a bounded transition.
6. **Qualify deployment platforms.** First native clients on Linux/macOS/Windows
   against a Linux authority; then independently qualify local native services
   and runtime adapters. Test container/VM paths as deployment combinations.
7. **Retire ambient UID authority.** A TLS-authenticated v2 failure never retries
   against a less restrictive v1 endpoint. An isolated v2 deployment cannot keep
   a legacy listener that grants broader rights by UID; disable it or route it
   through the same mandatory session checks before claiming v2 enforcement.

The following are required behavioral tests, not claims that the chosen
framework already provides them:

- Two sessions under one UID receive different rights; forged names do not
  change them. A copied grant without its bound key fails. A stolen key is
  tested as exercising, but not expanding, that session's rights.
- Wrong issuer/audience, stale certificate, expired grants, revoked parents,
  missing scope, and attempted privilege expansion fail on every RPC, including
  operation reads. Queue admission is revalidated at execution time.
- A partial request, slow TLS client, long build, and slow watcher cannot block
  a separate authorized gate/cancel request. Oversized input and output have
  bounded memory and explicit outcomes.
- Duplicate submissions, restart after durable admission, and crash after a
  successful push but before acknowledgment reconcile without an automatic
  duplicate effect. Concurrency tests cover competing trunk updates.
- A substituted workspace, false SHA, altered workflow, redirected remote,
  malicious archive, escaping symlink, and cache contamination cannot produce
  trusted evidence for another execution.
- Secrets split at every stream boundary are scrubbed; cancellation confirms
  child termination; lost watchers resume with sequence numbers; missing events
  and uncertain operations remain visible.
- Protocol compatibility tests cover old/new clients, unknown enum values and
  security fields, explicit version refusal, certificate rotation, and absence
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

## 11. Design commitments and remaining decisions

This proposal selects portable authenticated RPC, session-scoped delegation,
explicit deployment guarantees, durable operations, and authority-owned
execution evidence. It keeps the plan distributed through git and preserves
the division between orchestration, forge facts, and privileged execution.
Credentials identify and constrain a session; only deployment isolation makes
those constraints resistant to bypass.

Before implementation is considered production-ready, record the selected Rust
RPC/TLS and grant libraries, certificate lifetimes and renewal behavior,
resource limits, trusted workflow update policy, operation retention, and each
platform's runtime support matrix. The prototype may justify JSON/HTTP instead
of gRPC without changing the authorization or enforcement design. No transport
choice can justify treating a worker-controlled host as a trusted authority.
