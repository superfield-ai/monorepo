# contextctl architecture

**Status:** proposal, 2026-10-07; amended 2026-10-09 (`ctx-contract-alignment`:
§13 scope, §14 owners, §15 module boundaries). This document owns the target
architecture for the [contextctl PRD](../technical/contextctl-requirements.md). It resolves design choices for implementation; it
does not describe capabilities already shipped. The repository's
[system architecture](../architecture.md) and
[implementation evidence](../architecture-status.md) retain their existing scope.

The design addresses the [continuity and authority review](../code-reviews/20261006-contextctl-prd-adversarial-review.md)
and the [outcome review](../code-reviews/20261007-contextctl-outcomes-adversarial-review.md).
Where it strengthens an underspecified PRD requirement, the decision and its
effect are recorded below. Flowd extensions require corresponding amendments to
the flowd contract before implementation; this proposal does not implicitly change
the behavior of existing flowd execution attempts.

## 1. Architectural decisions and guardrails

Contextctl is a domain service and CLI for durable information. Flowd hosts its
protected service, storage custody and durable context-operation runtime. Workctl
is a peer client and optional executor. A consumer needs neither a workctl flow
nor a forgectl feature to use a context channel.

The architecture makes these choices:

| Concern | Decision | Reason |
|---|---|---|
| Runtime | Rust domain modules, using the workspace's serialization and digest conventions | Reuse existing assembly and flowd infrastructure; keep validators inspectable and deterministic |
| Authoritative storage | Versioned JSONL objects in semantic directories, committed by one ordered journal per namespace | Unix inspection and portable data without making filesystem layout an implicit transaction protocol |
| Publication authority | One flowd-owned writer per namespace; concurrent clients use expected revisions | Atomic source, head, event and work-intent publication; no automatic multi-writer semantic merging |
| Workflow management | Extend flowd with a durable operation runtime; contextctl defines operation plans and acceptance | Required by the PRD for retrieval, compaction, update, distillation and challenge |
| Transport | Extend the established flowd gRPC carrier over server-authenticated TLS; CLI renders JSON/JSONL | One authenticated transport for local and remote service calls; reuse [the carrier decision](../flowd-transports-comparison.md) |
| Retrieval baseline | Exact identifiers, explicit relationships, metadata predicates and text search | Complete local implementation without a model or external database for ordinary reads |
| Graph/vector | Optional derived providers, with source mapping and coverage; no selected mandatory vendor | Rankings can change independently of the authority and publication contract |
| Synthesis | External, bounded executors return candidates and typed patches | Models cannot directly mutate authoritative knowledge or fixed template sections |
| Information hierarchy | User-defined authority classes and transition policies, separate from source/projection kind | A generated canonical record retains synthetic provenance; domain structure does not grant permissions |
| Improvement | Optional outcome-feedback profiles with explicit interventions and independent evaluation | Maintenance activity alone cannot establish improved knowledge or agent performance |

The following invariants apply to every backend and adapter claiming the relevant
capability. References are to PRD sections and review finding IDs.

- An acknowledged mutation has a durable, replayable commit and idempotency result.
  Its heads never reference missing committed payloads. — §7; R1
- Only authorized commits advance heads. Publication rechecks current permissions,
  expected revisions and dependency preconditions. — §6, §10; R4
- A current read linearizes at an authoritative snapshot and validates its dependency
  set, selectors, policies and applicability there. An invalidation worker is not
  required to run first. — §8, §10; R3, O2
- Source bytes, revision identities, capture coverage and delivered artifact identity
  remain separate concepts. — §5, §9, §11; R1, R5, R6
- Every captured event within a continuation boundary is accounted for internally
  as incorporated, tail-delivered or explicitly excluded. Disclosure rules govern
  which accounting details the caller may see. — §11; R1
- A generator edits only granted sections against an expected template and projection
  revision. Untouched sections preserve their stored bytes. — §5.2
- A result inherits its server-assigned disclosure envelope. Omitting citations
  cannot broaden its audience or establish independent evidence. — §12; R4, O5
- Tool results and task completion remain assertions of their owning systems;
  generated narrative cannot promote them to verified operational facts. — §11; R5
- Historical access and pinning do not bypass present revocation or retention. — §12
- Projection refresh never automatically promotes a claim into a higher authority
  class. Promotion is its own guarded transition. — §6, §10
- Flowd owns context-operation execution state; workctl owns its own task workflows.
  The context service owns neither a second scheduler nor a second agent runner. — §10.1
- Graph/vector ranking, model confidence and repeated mentions never determine
  authorization, source freshness or truth. — §7.2, §9; O5

## 2. Components and deployment

```mermaid
flowchart TB
    CLI[contextctl CLI and client libraries]
    AG[Independent agents and support applications]
    WC[workctl]
    subgraph FD[flowd service boundary]
        AUTH[Authenticated context API]
        CTX[contextctl domain service]
        RT[Durable operation runtime]
        STORE[Namespace commit and object store]
        AUTH --> CTX
        CTX --> STORE
        CTX --> RT
        RT --> STORE
    end
    CLI --> AUTH
    AG --> AUTH
    WC --> AUTH
    RT --> EX[Confined command or model executors]
    EX -->|Candidates and evidence| AUTH
    CTX --> IDX[Optional retrieval providers]
    SRC[Source and session adapters] --> AUTH
```

The context service is a trusted module hosted by flowd, not an independently
privileged daemon. Its engine owns schema validation, selectors, authority rules,
dependency validation, projection assembly and publication acceptance. Flowd
authenticates principals, limits execution, holds credentials and files, and runs
the generic durable state machine. It supplies resolved authority to the context
engine; callers cannot assert their own role or human identity.

The module dependency direction is:

```text
context schemas / pure policy and assembly
             ↑                   ↑
     context service       context client + CLI
             ↑                   |
        flowd host ← authenticated RPC
             |
     generic durable operation runtime → executor interface
```

Schema and engine modules have no dependency on workctl, forgectl, a vendor SDK,
or the flowd executable. The hosted service composes those modules with a store
interface and flowd capabilities. Existing deterministic assembly remains callable
as a library and CLI operation; its caller-supplied trust labels are not converted
into authenticated publication rights.

Protected deployment uses a dedicated service identity and denies agents direct
write access to the authoritative store. In a same-account development deployment,
the filesystem owner can bypass service checks; the deployment advertises
cooperative authority only. An offline exported bundle supports inspection and
replay of retained bytes, never a fresh service read or a protected mutation.

The durable capability handshake exposes protocol/schema versions, backend type,
custody profile, supported workflow steps, query capabilities and size limits.
A client refuses a requested guarantee that the installation cannot provide.
This follows the [flowd authority contract](../flowd-transports.md), including
server-authenticated TLS and server-resolved bearer capabilities. Context content
is not an authentication source. Human-controlled operations require separately
issued authority tied to the exact proposal and policy revisions being approved.

## 3. Information model

The namespace is the unit of publication order, service custody, export and
recovery. A domain is a logical scope inside a namespace; records may belong to
several domains without duplicating their content. Cross-namespace references
carry exact revisions and disclosure rules, without implying a global transaction.

| Object | Identity and content | Mutation semantics |
|---|---|---|
| Record | Stable `record_id`, kind, schema, authority class and domain membership | New immutable revisions; guarded head advancement |
| Revision | Opaque `revision_id`, parents, payload digest, principal, commit position | Never overwritten; supersession, retraction and purge are separate transitions |
| Source | Imported bytes or an external reference with availability and observation evidence | Upstream edit creates a new captured revision; source annotation is another record |
| Claim / observation | Assertion, scope, evidence, counterevidence, source ancestry and confidence provenance | Preserved as a claim until its configured acceptance rules establish a different status |
| Relationship | Typed, versioned edge with endpoints and declared semantics | Evidence edges identify revisions; live dependency subscriptions identify heads/selectors |
| Policy | Versioned access/transition/evidence rules and administrator scope | Changes use separately granted administration rights and invalidate relevant decisions |
| Template | Stable section IDs, kinds, editors, selectors, validations and token requirements | Versioned; instance migration is an explicit operation |
| Projection | Lifecycle, template revision, section values, dependency certificate and output digest | Ephemeral, retained pinned revision, or maintained head with immutable published revisions |
| Channel | Stable address, selector/template bindings, required content and delivery policy | Versioned definition and publication references; request variants do not mutate its definition |
| Proposal | Target/base revisions, candidate changes, evidence and required approvals | Pending, accepted, rejected, superseded or withdrawn, each with reason and actor |
| Delivery | Exact rendered bytes/digest, variant parameters, snapshot and authorization scope | Immutable receipt subject to retention and revocation |
| Feedback / intervention | Consumed delivery, external task/action, observed outcome, proposed knowledge change and evaluation | Separate records link use to correction and later evidence of effect |

Identifiers are scoped by namespace. Digests verify exact stored byte sequences;
they are not public names or proof of authorization. Imported records retain their
identities inside a declared namespace mapping. Two equal payloads can belong to
different records with different rights. Cross-namespace physical deduplication
is excluded from the baseline, avoiding shared retention and disclosure coupling.

Every revision envelope includes `schema_version`, `record_id`, `revision_id`,
`parents`, `content_digest`, `authority_class`, `policy_refs`, `applicability`,
`provenance`, and payload or artifact references. Publication position and trusted
principal are assigned by the service. A request cannot choose its own commit
sequence or overwrite an immutable revision with the same identifier.

Three relationship structures serve different purposes:

1. **Evidence DAG:** immutable revision-to-revision derivation. A new revision can
   cite an older revision of the same record; edges cannot reference a future
   revision or create an actual revision cycle.
2. **Live dependency map:** exact head, selector-membership, schema, policy and
   template dependencies used for currentness and invalidation.
3. **Trigger graph:** configured rules that schedule further operations. Cycles
   are permitted here only under causation, depth, work and retry limits.

This permits `canonical C1 → summary S1 → proposal → canonical C2` without losing
finite evidence traversal or confusing a causal history with a refresh loop.

### 3.1 Applicability and information hierarchies

Authority, confidentiality, containment, derivation and applicability are independent
fields. Authority classes specify permitted operations such as edit, curate,
propose, accept, publish and administer. A source record can remain read-only while
its curation record changes; a generated record can become canonical through an
authorized proposal without losing its synthetic origin.

Schemas and policies use versioned JSON data. Policy conditions compile to a
restricted typed predicate representation: equality, set membership, bounded
logical composition, time comparisons and named authoritative attributes. Missing
required attributes yield unknown; unknown cannot satisfy a required allow or
applicability decision. Arbitrary scripts are external transformations and cannot
execute inside the publication validator. Conflicting mandatory decisions require
an explicit resolution rule or produce a conflict.

Publication time is distinct from valid/effective time. Applicability can constrain
repository/commit, dependency version, product/tier, environment and effective-time
interval. Domain profiles define those attributes and their authoritative origin.
A selector evaluates them at the read snapshot and records the result. A globally
newer record cannot override a compatible older release's record merely by age.

## 4. JSONL storage and atomic publication

The baseline is a local filesystem store on a supported single host, with an
exclusive namespace writer and readers served by flowd. It requires filesystem
locking, durable file and directory synchronization, and atomic rename within one
filesystem. Network filesystems and concurrently mounted multi-host writers do not
qualify without a separate backend conformance result. Disk loss is handled by
backup/restore; local acknowledgement does not promise replicated durability.

```text
context/<namespace-id>/
  namespace.jsonl
  domains/<domain-id>/revisions/<revision-id>.jsonl
  sources/<source-id>/revisions/<revision-id>.jsonl
  records/<record-id>/revisions/<revision-id>.jsonl
  relationships/<edge-id>/revisions/<revision-id>.jsonl
  templates/<template-id>/revisions/<revision-id>.jsonl
  projections/<projection-id>/revisions/<revision-id>.jsonl
  channels/<channel-id>/revisions/<revision-id>.jsonl
  policies/<policy-id>/revisions/<revision-id>.jsonl
  captures/<stream-id>/segments/<segment-id>.jsonl
  deliveries/<delivery-id>.jsonl
  events/commits/<segment-id>.jsonl
  snapshots/<snapshot-id>.jsonl
  artifacts/<opaque-artifact-id>
  staging/<transaction-id>/
  derived/heads.jsonl
  derived/dependencies.jsonl
  derived/indexes/<provider-id>/...
```

Structured authoritative content, including textual sources, is versioned JSONL.
Original binary/large artifact bytes are retained separately with size, digest,
media type and authorization metadata in JSONL. Provider-specific derived indexes
may use their native formats; deleting them never removes authoritative state.
Semantic paths use validated encoded identifiers, never user-supplied traversal.

The commit journal is the sole authority for visibility. A complete record contains
`commit_seq`, transaction ID, authenticated principal, scoped idempotency key and
request digest, object references/digests, head transitions, change events,
accepted work intents, purge markers and the stored mutation result. It includes
length/digest validation and a previous-commit digest. It contains no full source
payload; sensitive event details use purgeable authorized objects.

Publication follows this order:

1. Authenticate and authorize admission, validate size/schema and stage bounded
   immutable objects. Staging is private to the service and is not readable as
   accepted knowledge.
2. Acquire the namespace write lock. Reload current heads/policies, validate expected
   revisions and all candidate preconditions, and resolve the idempotency key.
3. Finalize immutable object files and synchronize their bytes and directory entries.
   Concurrent inserts cannot replace an existing object under the same identity.
4. Append one complete bounded commit record and synchronize the journal. This is
   the durable publication point. A single transaction may advance several records
   and a channel together.
5. Install the committed in-memory head view, release the lock, then acknowledge.
   Rebuildable head/dependency files and dispatcher notifications may follow.

Model calls, remote reads and unbounded scans never run while holding the write
lock. A candidate carries a precomputed dependency certificate; the validator
checks its heads and selector-change conditions under the lock. If bounded proof
is unavailable, publication conflicts or requests a refreshed candidate rather
than doing unlimited work in the critical section.

After a crash, flowd validates journal records and committed object references,
reconstructs heads/idempotency results and ignores uncommitted staged objects.
An incomplete trailing record without its terminator is removed under the exclusive
lock. A complete record with an invalid digest, interior corruption, or a missing
committed object yields a
recovery failure; it is not silently treated as an uncommitted tail. A crash after
journal synchronization but before the reply returns the saved result on retry.
Reusing an idempotency key with a different request digest is a conflict.

Journal rotation preserves logical sequence numbers. A compacted snapshot records
the last covered commit, heads, retained objects, idempotency state and pending
outbox entries, and is synchronized before old segments become eligible for removal.
Object and key garbage collection observe in-flight read pins, operation inputs,
receipt retention and purge policy. Expired event cursors require a new snapshot.
Mutation-key retention and replay bounds are advertised. Keys include a service-issued
epoch; retiring its result history retains a compact epoch-retirement marker. Requests
using a retired epoch return an explicit expired-key result, so forgotten keys cannot
silently become permission to repeat a side effect.
Pending operations and outbox intents pin their retry epoch until reconciliation;
rotation cannot retire the very identity needed to finish accepted work.

## 5. Snapshots, dependencies and truthful freshness

A read obtains a pinned authoritative snapshot at namespace commit `R` after
admission. Its response states `current_at=R`, not an unqualified claim about
the external world. A read admitted after commit `S` was acknowledged must choose
`R >= S`. Reads across namespaces return a version vector and per-namespace
freshness; there is no implied global serialization point.

For an asynchronous read, the execution input snapshot is retained separately from
the final delivery snapshot. A request requiring current data resolves a fresh `R`
when its result is delivered and revalidates the candidate there. A candidate that
became obsolete during generation may remain a historical artifact, but satisfies
a current read only after revalidation or regeneration under its deadline/budget.

Each projection section carries a dependency certificate:

```text
exact source and ancestor revision references
live head dependencies
selector revision + scope + exact source-set membership digest
template, schema and policy revisions
applicability inputs and their authoritative references
external observation positions and validity deadlines
capture coverage frontier, where applicable
transformer definition and evidence of permitted inputs
```

A current read validates that certificate against `R`. Exact authoritative state
answers head and membership questions. Graph/vector results cannot prove that no
relevant input changed. The baseline can evaluate bounded selectors directly;
derived dependency indexes accelerate the same decision only when their covered
commit position is known. A cached validity result is reusable at its proven
snapshot, or after every intervening relevant change has been checked. Without
that proof, revalidate or return a labeled stale/unknown/unavailable result.

Source edits, retractions, purges, selector membership, template/schema updates and
policy changes appear in the same authoritative journal as their publication.
Therefore a paused invalidation dispatcher cannot make a superseded projection
appear current. Asynchronous closure traversal identifies work to refresh; read
validity does not depend on that traversal finishing. A descendant's dependency
certificate includes sufficient transitive evidence to detect an invalid ancestor,
including when the ancestor has not yet been regenerated.

Freshness, coverage and operation state are separate values. A checkpoint can be
valid for a frozen captured prefix while newer events remain uncompressed. An
external source whose observation lease expired is unknown even if its last seen
digest is unchanged. A running refresh does not upgrade stale content to current.
Optional stale sections are labeled; a stale required section prevents a current
whole-document result.

Revocation applies at read authorization and bounded stream-chunk admission.
Already delivered bytes cannot be recalled. Historical reads use historical
content with current access/retention checks. A consumer requiring current policy
at a later action must perform the profile's revalidation with the action-owning
service; a previous delivery receipt does not authorize that action.

## 6. Channels, delivery identities and interfaces

A logical channel address resolves through a versioned channel definition to
published projection revisions or an explicit failure. Four identifiers remain
distinct: `channel_id`, `channel_revision`, `projection_revision` and `delivery_id`.
The last identifies the actual authorized rendered output. Different audiences,
budgets or purposes can share a channel head and receive different deliveries.

A delivery variant binds audience scope, purpose, applicability, template/selector
versions, source snapshot, freshness policy, budget/tokenizer and assembler version.
It stores a content digest and manifest of evidence, coverage, omissions and gaps.
Sensitive variant parameters remain private to the service; a public digest is not
an information-discovery API. Replay returns retained bytes after current access
checks. Regeneration creates a new delivery, even from the same recipe.

The logical API below is a design surface, not a list of existing CLI commands:

| Operation | Principal inputs | Result |
|---|---|---|
| `Capture` | Stream/producer identity, event IDs, source sequence, disclosure scope | Durable positions, deduplication result and known capture gaps |
| `PublishSource` / `SubmitProposal` | Payload/artifact references, expected heads, idempotency key | Accepted source/proposal revision or conflict |
| `ReadChannel` | Channel or pinned revision, purpose, applicability, budget and freshness | Delivery or an authorized bounded operation ID |
| `ReadEvidence` | Exact authorized revision/artifact and range | Retained data or explicit unavailable/forbidden result |
| `RequestOperation` | Registered operation definition, inputs, limits and target | Durable operation identity or admission refusal |
| `InspectOperation` / `CancelOperation` | Operation identity | Runtime status, progress, accepted output and cancellation disposition |
| `AcceptProposal` | Proposal, exact approvals, expected heads | Guarded publication or conflict; never an executor's self-approval |
| `WatchChanges` | Authorized scope and opaque cursor | At-least-once changes or cursor-expired/resnapshot |
| `RecordDelivery` / `RecordOutcome` | Delivery identity, external task/action and evidence | Separate delivery, outcome and evaluation records |
| `Export` / `Restore` | Authorized namespace snapshot and retention scope | Manifested portable bundle or validated restored namespace |

The CLI emits structured JSON responses and JSONL streams suitable for Unix pipes.
The authenticated RPC is authoritative; CLI shell access does not bypass it.
Library clients and optional harness/MCP adapters translate the same operations.
An adapter never creates an additional authority store. Pagination and stream
cursors are opaque, principal/scope-bound tokens; redacted events and errors must
not expose restricted record names, counts or raw namespace sequence gaps.

Errors distinguish missing, forbidden, conflict, applicability unresolved, stale,
unknown freshness, unavailable evidence, overflow, overload, unsupported capability
and cursor expiry. A timed-out client queries its operation/idempotency result.
Transport retry is not permission to repeat an external action.

## 7. Flowd-managed operations

### 7.1 Required extension and ownership

The [flowd transport contract](../flowd-transports.md) explicitly excludes a
general pending queue and DAG scheduler. The PRD requires durable context
workflows. This design introduces a namespaced, bounded operation facility as an
explicit flowd extension; it does not reinterpret the existing execution-attempt
API as already providing that facility. The transport paper's
[2026-10-09 amendment](../flowd-transports.md#2026-10-09-amendment-bounded-namespaced-context-operations)
permits exactly this facility while keeping the execution-attempt lifecycle and
every existing owner unchanged.

Contextctl compiles a registered, versioned operation definition into a normalized
plan. Flowd persists that plan and its state in JSONL under its own operation root.
The runtime reuses the transition semantics of the
[shared flow engine](../technical/statemachine-dsl-unification.md); it does not
invent another condition language. A sequential dependency chain is the minimum
supported plan. Explicit fan-out/dependency support is capability-negotiated.
Unsupported constructs are rejected before admission. Persisted operation plans
contain normalized data even if an authoring adapter accepts the existing flow DSL.

Each plan declares step kinds, inputs, outputs, dependency order, executor capability,
wall time, input/output bytes/tokens, model-call count, cost budget, concurrency,
retry policy, deadline and cancellation behavior. Flowd enforces resource boundaries
and executor leases; deterministic context validators enforce knowledge semantics.
Vendor/model execution stays behind executor adapters with explicitly scoped
credentials and egress. Workctl can provide such an adapter but is never required.

An exact local read uses the synchronous bounded operation path and need not enqueue
a durable workflow. A read requiring asynchronous retrieval or synthesis acquires
an operation identity and snapshot pin. It spends no model resources until admission
and budget checks succeed.

### 7.2 Durable transitions and publication

```mermaid
stateDiagram-v2
    [*] --> queued: durable admission
    queued --> running: lease granted
    running --> waiting: retry or external evidence
    waiting --> queued: eligible under limits
    running --> candidate_ready: output retained
    candidate_ready --> validating: contextctl acceptance
    validating --> completed: accepted output or explicit no-op
    validating --> superseded: obsolete preconditions
    validating --> blocked: approval or unresolved conflict
    blocked --> queued: authorized resume
    running --> failed: exhausted or terminal error
    running --> blocked: outcome of an external effect unknown
    blocked --> failed: owning system confirms the effect was applied
    running --> cancel_requested: publication fenced
    waiting --> cancel_requested: publication fenced
    candidate_ready --> cancel_requested: publication fenced
    validating --> cancel_requested: fence wins before commit
    blocked --> cancel_requested: publication fenced
    cancel_requested --> cancelled: cleanup disposition recorded
    cancel_requested --> completed: earlier publication receipt found
    queued --> cancelled: cancellation accepted
```

Every transition is durable before dependent work is dispatched. The record includes
operation/causation ID, plan revision, input snapshot, attempt, lease fencing token,
output artifact digests, resource usage and last error. State names describe context
operations; execution attempts retain their own lifecycle and evidence.

The context commit journal contains an outbox entry whenever publication requires
follow-up work. A dispatcher submits it to flowd using an operation ID derived from
the namespace, triggering commit and rule revision. Submission is idempotent.
Dispatch acknowledgement is recoverable, and replay reconciles missing admissions.
Contextctl stores the request and resulting knowledge references; flowd's log remains
the sole owner of execution progress.

On completion, the executor submits a retained candidate with its operation and
fencing token. Contextctl revalidates authorization, dependencies, section permissions,
expected heads and evaluator evidence under the publication transaction. The accepted
commit records the operation's publication result. If flowd crashes before recording
completion, it looks up that publication receipt and completes idempotently. Thus
two logs do not require an unsafe atomic commit across the runtime and knowledge store.

Retries assume at-least-once execution. A superseded lease cannot publish a new
candidate. Publication acquires a flowd operation/authorization guard before the
namespace write lock and checks the current principal and fencing token while both
are held. Lease replacement, revocation and cancellation serialize through that
guard; a durable cancellation fence therefore precedes any cancellation acknowledgement.
Namespace code never acquires the runtime guard in the opposite order. A crash after
publication is resolved from the knowledge commit receipt before interpreting a later
runtime cancellation as having prevented that publication.

External effects are queried/reconciled with their owning system; unknown
effects block retry until reconciled. Cancellation fences future publication before
acknowledgement but cannot reverse an earlier committed result or unobserved external
effect. The reply states what was already committed and what cleanup remains.

Queue size, per-domain admission, concurrency and retry limits are mandatory.
Busy admission refuses rather than silently dropping accepted work. Coalescing
combines refresh triggers for one target while recording the required input frontier;
rate limiting postpones that frontier, never erases it. Repeated failure parks
visible work with an owner and reason. Source capture, interactive reads and bulk
gardening have separate resource reservations to avoid maintenance starving reads.

**Implementation status (`ctx-bounded-maintenance`).** Shipped in
`contextctl::propagation`: a serializable `Ledger` that admits refresh and
investigation operations from committed changes and rule revisions under an operation
ID derived from namespace, kind, target and cause, so a replayed trigger is a
duplicate. Triggers for one target coalesce into one pending entry carrying the
highest required frontier and the union of inputs. A full queue refuses a new target
as `Busy` and records nothing. Causation depth, calls and cost per causation root, and
retries are mandatory limits; work over one parks with its owner, reason and frontier,
and a trigger for parked work folds into it. `resume` restarts parked work under a new
causation root. Only a changed result admits follow-ups, so a content no-op stops a
cycle. No-ops, failed retrieval, failures and contradictions are recorded events; a
retrieval failure never advances the completed frontier. `gaps` reports every target
behind its required frontier as queued, in flight or parked. `recover` (run by
`from_json`) returns in-flight work to the queue and fences its old tokens. In flowd,
`context_maintenance::Maintenance` admits a refresh for each maintained head whose
selector covers a head a commit moved (every head on a purge commit, or after the
journal expired), and advances its commit cursor only past commits whose triggers were
all admitted. It runs at most `per_tick` operations per `tick`, nothing while paused,
and refreshes a head's registered dependents only when that head advanced. `read`
goes straight to the dispatcher's validated read. `save` and `restore` carry the
ledger and cursor across a restart. Covered by
`crates/contextctl/tests/bounded_maintenance.rs`,
`crates/flowd/tests/context_maintenance.rs` and
`crates/contextctl-governance/tests/bounded_promotion.rs`. Proposed, not yet shipped:
a flowd timer or change-feed that calls `observe` and `tick`, persistence of maintained
heads and the dependency map across a restart (the caller registers them again), and
the host-side bridge that submits proposal requests to `contextctl-governance`.

## 8. Capture, continuation and long sessions

### 8.1 Exact capture coverage

Adapters declare `durable`, `bounded_loss` or `best_effort` capture and their payload,
truncation and backpressure behavior. An event identity includes producer identity,
session incarnation and producer sequence. Each accepted event receives a monotonic
capture position within its stream as well as a namespace commit position. Reusing
an event ID with different bytes is a conflict. Producer sequence is evidence of
source ordering; capture position is evidence of accepted-store ordering.

One stream may aggregate several sessions for a task. Compaction fixes a stream
prefix `P` and exact selector/policy snapshot. Its coverage manifest partitions all
accepted events through `P` into incorporated or explicitly excluded IDs/ranges.
It records source-sequence gaps and unresolved effects. A delayed event receives a
later capture position even if its source timestamp is older, so it cannot disappear
behind the prefix. Unknown uncaptured events are not reported as recovered.

Resume at captured boundary `R` composes an accepted checkpoint through `P`, every
eligible event in `(P, R]`, required applicable policies and artifact prerequisites.
Capture and coverage positions are returned independently. Internal accounting is
exact even when public receipts must redact restricted event details. A required
but unauthorized dependency produces an unavailable continuation profile; it cannot
be silently omitted and called complete.

### 8.2 Bounded compaction algorithm

The baseline semantic compressor is a bounded hierarchical reducer over immutable
input chunks. Deterministic extraction first preserves structured operational IDs,
goals, required constraints, pending effects and source references. Bounded model
steps produce candidate summaries of the remaining chunks. Reduction carries an
exact union of input coverage and unresolved contradictions through each level.
Intermediate summaries retain their underlying evidence anchors and cannot invent
verified operation results.

At each level, maximum fan-in, input/output tokens, calls, elapsed time and cost are
fixed by the operation plan. Unchanged chunk summaries may be reused by content and
transformer version; periodically selected source-based rebuilding checks drift
within a separate budget. If required information exceeds capacity, return overflow
or split into explicitly named linked projections. Never silently truncate a source
window or describe a summary's coverage as semantic losslessness.

A completed valid prefix advances the checkpoint even while later capture continues.
Checkpoint-head compare-and-swap prevents concurrent regressions in coverage. Source
corrections, retractions or changed policy can invalidate a candidate; pure later
appends do not. Finite intake capacity is advertised. Excess backlog causes visible
overload and the configured admission response. A destructive client compaction
must await durable capture and an acceptable checkpoint or preserve its original
input locally.

### 8.3 Recovery profiles and artifacts

| Profile | Required artifact guarantee |
|---|---|
| `context_only` | Narrative/evidence survives; workspace availability is an explicit external prerequisite |
| `workspace_present` | Referenced repository/workspace state is checked against the consumer's existing workspace |
| `portable_artifacts` | Required source, patches/workspace snapshot and result evidence are retained or immutably retrievable before checkpoint acknowledgement |

The runner owns workspace snapshot creation and restoration. Contextctl verifies
required artifact identity and availability for the chosen profile, records missing
prerequisites, and binds observed test/tool results to the corresponding snapshot.
A git commit alone does not preserve uncommitted work. A mutable pathname alone
cannot satisfy portable recovery. Restored pending operations are reconciled with
their owning systems before repeating effects.

## 9. Retrieval, projection templates and refresh

### 9.1 Retrieval contract

Selection runs in this order: authenticate; resolve applicability and source scope;
reserve required material; retrieve optional candidates; fetch exact revisions;
rerank if configured; assemble or request synthesis; validate the delivered result.
The operation records selectors and known omissions. It distinguishes search
coverage from capture coverage and from semantic confidence.

Providers return record/revision IDs, score, retrieval reason, source mapping,
indexed frontier, provider/model version and limitations. The service authorizes
provider input scope and rechecks all candidates before exposure. A provider unable
to enforce an input boundary is not used for that scope. Snippets, citations, scores,
counts and events pass the same disclosure checks as content. An index behind the
read snapshot either combines with an authoritative changed-record scan for its
declared search semantics or reports partial coverage/unavailability. It cannot
claim complete current search merely because individual returned hits are current.

The [algorithm survey](algorithm-prior-art.md) informs interchangeable strategies:
hybrid fact recall, temporal graph retrieval, directory navigation and corpus
summaries. Hindsight, Graphiti, OpenViking, GraphRAG, LightRAG and Nexum are candidates
for provider experiments, not dependencies selected by this architecture. Versioned
traces and workload comparisons are required before adopting a provider.

### 9.2 Template representation

A template is structured data, not an editable Markdown prompt. Each section has
a stable ID, kind (`literal`, `reference`, `curated`, `generated`), requiredness,
editor set, input selector, applicability, validation rules and budget policy.
Markdown is one rendering of these fields. Fixed content and reference slots are
resolved by trusted assembly; a model cannot reinterpret headings as permissions.

An executor returns typed add/replace/remove operations against allowed section
IDs and base revisions. Unknown, unauthorized or conflicting operations reject the
candidate as a whole. Acceptance preserves untouched bytes, validates required
sections and whole-document invariants, and advances the projection atomically.
It does not drop invalid edits and still mark all their inputs incorporated.

Incremental refresh records the old projection, changed input set and cumulative
underlying evidence. It supports added, edited, removed and retracted inputs;
a timestamp-only watermark is insufficient. Query-membership changes refresh the
affected scope even if no previously selected source changed. A no-op can advance
validated coverage only with evidence that the prescribed input window was examined.
Retrieval failure preserves prior content and fails the refresh; it is not an empty
successful input set.

**Implementation status (`ctx-maintained-projections`).** Shipped in
`contextctl::maintained`: the enable gate (`Prerequisites::enable` names each missing
prerequisite and grants an `Enabled` token only when dependency checking, immediate
withdrawal and a real consumer are all present), membership diffing against the head's
cumulative input digests, patch application through `template::apply` with the changed
inputs as `incorporates`, the failed-retrieval, no-op and rejected-patch rules above, and
pinned revisions left unwritten. `harvest` retrieves selector membership from one pinned
store snapshot, reports purged members as retracted, and fails (never returns empty) when a
selector exceeds its bound or a member's revision is not retained. `refresh_at` re-certifies
the head's selector dependencies only after an examined window, and `serve` decides
freshness from the certificate alone, so a head without one is unavailable. In flowd,
`context_maintained::Dispatcher` exists only when `prerequisites` holds (a named consumer
other than workctl), refreshes heads on `tick`, applies curator patches through the same
atomic apply, refreshes nothing while paused, and validates every `read` itself, so an
ancestor invalidated while it is paused reads stale with its content intact. Covered by
`crates/contextctl/tests/maintained_projections.rs` and
`crates/flowd/tests/context_maintained.rs`, which drive capture through the independent
coding adapter. Proposed, not yet shipped: a flowd timer or change-feed trigger that calls
`tick`, persistence of maintained heads across a flowd restart, and a socket surface for
consumers. `template::refresh_maintained` remains a refusal for callers that hold no
`Enabled` token.

Budget enforcement covers rendered text, required metadata, tool wrappers and any
included evidence, using a declared tokenizer. Byte-based estimates remain labeled
estimates. Oversized mandatory content returns overflow. Optional candidates are
skipped with reasons or replaced by named links; they do not silently exceed the
budget because the top result is large.

## 10. Authority, disclosure and propagation

Every admitted transformation has an immutable server-created input envelope:
authorized source scope, actual supplied inputs, maximum output audience, permitted
targets/sections, allowed tools/egress, approval requirements and resource limits.
The result inherits the conservative intersection of input disclosure permissions
unless a separately authorized declassification operation permits release. Citations
are model claims about evidence use and cannot relax that envelope.

A confined executor with enforced inputs can receive a provenance attestation for
those supplied inputs. Arbitrary external agents may have ambient knowledge the
service cannot observe; their submissions are attributed assertions under submitter
policy, not attested closed-input transformations. Such submissions cannot bypass
review or declassification by supplying a short public source list. Known synthetic
ancestry survives re-import; unobservable ancestry remains explicitly unknown.

Top-down propagation commits the authoritative change, makes dependent current reads
fail validation, and dispatches bounded refresh or reconciliation work. Bottom-up
propagation groups observations, investigates supporting and opposing evidence,
and submits a proposal with target/base revisions. Human-controlled foundations
always require the authorized human transition; automatic rules may accept only
the classes and evidence types explicitly delegated to them.

Causation IDs, content no-op detection, depth/call/cost limits and per-target
coalescing constrain feedback loops. They do not establish evidence independence.
An evidence cluster records originating events, known derivative copies, consumed
deliveries and unknown ancestry. Twenty copied reports cannot automatically become
twenty independent confirmations. Claimed facts, accepted conclusions and normative
policy obligations retain different schemas and acceptance rules.

**Implementation status (`ctx-bounded-maintenance`).** Bounded maintenance never
promotes knowledge. An investigation's contradiction becomes a
`propagation::ProposalRequest` whose ID is derived from the record, base revision,
claim and evidence, so repeated investigation adds operations to one request and
records the repeat with `repeated: true`. It adds no weight. The ledger has no path
that writes a record. `crates/contextctl-governance/tests/bounded_promotion.rs` drives
five investigations into one pending proposal, shows an automatic route cannot accept
it, and shows the record moves only on an independent human acceptance.

## 11. Application and outcome-feedback profiles

Profiles are versioned bundles of schemas, applicability fields, templates, rules,
adapter capabilities, evaluation contracts and operational targets. They are
replaceable configuration over the same primitives, so the core applies equally
to a single observation and a company-wide knowledge domain.

### 11.1 Coding profile

The coding adapter resolves repository identity, exact commit/workspace state,
dependency versions, accepted architecture decisions, task constraints and relevant
operational facts. Repository tools supply file/symbol/caller/test/configuration
discovery and follow-up reads at that snapshot. Source maps and index coverage
travel with results; a narrative summary assists navigation without superseding
the actual code. Unknown touchpoints remain a search problem the agent can pursue.

Test/build claims carry command, environment/image, source/workspace digest, result
identity and authoritative producer. The runner performs tests and changes code;
contextctl captures their evidence. A previously failed technique can become valid
after a dependency change, so learned advice has applicability and supersession,
not a permanent global prohibition. Cross-branch reuse requires a compatible scope
or explicit revalidation. Continuation and code-quality gains are evaluated separately.

### 11.2 Company-domain profile

Each domain declares authoritative imports, observation leases, owners, challenge
routing, promotion rules, consumer channels and maintenance budgets. Overlapping
domains use shared record IDs and governed relationships. A broad overview expands
through authorized links to specific evidence; it does not broaden source rights.
Conflicts between domains remain visible until an authorized resolution applies.

Knowledge interventions identify the change hypothesis, affected consumers, baseline
revision, evaluation plan and rollback/withdrawal policy. A failed intervention
creates a new withdrawal or supersession transition and invalidates derived views;
it never restores a revoked policy merely because an older summary performed better.

### 11.3 Customer-support profile

The support application supplies authoritative product/version, entitlement, audience
and effective-time inputs. Required policy clauses, exceptions and precedence are
resolved before generated explanations. Missing applicability or unresolved mandatory
conflict yields the declared handoff or unavailable result. A correct-looking citation
does not certify completeness or authorization of an answer.

Consumer integration declares freshness checks before consequential responses and
actions, including how to handle revocation during a conversation. The support/tool
service owns action authorization and the final check against its action state.
Contextctl supplies policy/evidence versions and can notify consumers; it cannot
revoke already delivered text or certify that a model followed it.

A challenge links originating cases to an evidence cluster, owner, target authority,
deadline, disposition and external case-system reference. Its lifecycle distinguishes
proposal accepted, projection published, consumer delivery recorded and outcome
verified. Flowd persists investigation/refresh steps and escalation timers. The
support system records actual adoption and recurring errors. Continued recurrence
reopens investigation. Cross-customer synthesis requires a disclosure envelope that
permits it, with explicit declassification when necessary.

### 11.4 Common improvement loop

```mermaid
flowchart LR
    K[Published knowledge revision] --> D[Recorded delivery]
    D --> A[External decision or action]
    A --> O[Observed outcome evidence]
    O --> C[Diagnosis and challenge]
    C --> P[Candidate intervention]
    P --> E[Independent evaluation and authority checks]
    E --> K
    E --> W[Reject or withdraw]
```

Feedback records distinguish delivery, declared use, observable action, outcome and
evaluation. They identify confounding changes such as model/tool/source/environment
versions. An outcome can be unknown or weakly attributed. Evaluators are granted
separately from candidate generators; high-authority promotion requires the profile's
specified human or independently checked evidence. Model self-confidence cannot
serve as the sole acceptance signal.

The loop supports improving stored knowledge and its use; it does not train model
weights or guarantee increased organizational wisdom. A profile may claim measured
improvement only against its declared baseline, held-out workload, time horizon and
maintenance cost, counting abstentions, escalations and unresolved cases.

## 12. Backend, retention and operational contracts

### 12.1 Backend/provider separation

An authoritative backend implements atomic expected-head commit, snapshot reads,
idempotency lookup, exact selector/dependency evaluation, ordered change cursors,
retention/purge and export/restore. JSONL is the baseline implementation. The
library names the part of that contract it consumes as the `ContextStore` trait
(`crates/contextctl/src/store/port.rs`): snapshot, head and object reads, and an
atomic expected-head, idempotent object commit. Every read is fallible: `snapshot`,
`head` and `read_object` return a `StoreResult`, so a database-backed store reports
a failed read as an error. A caller propagates it and never treats it as an absent
head or an empty snapshot. `NamespaceStore` implements it,
and `freshness::pin`, `template::retain_pinned` and `template::load_pinned` take
it, so a maintained projection can be pinned, retained and refreshed against any
backend that passes the contract. `maintained::retain_maintained` and
`maintained::load_maintained` take it too: they commit and read a whole
`MaintainedState` (projection, input digests and `covered_through`) at
`projections/<id>` under an expected head, at a revision derived from the
record's bytes, so a restarted worker refreshes against the same evidence. A
record `retain_pinned` wrote there has no input evidence. `load_maintained`
refuses it by name (`LifecycleError::NoInputEvidence`) rather than loading a head
with no inputs, and purge planning reads the certificate of either record. The contract is a library item,
`store::contract::conformance`, compiled only under the `store-contract` cargo
feature, so a product runs it against its own store from a test;
`tests/store_port.rs` runs it against the file and in-memory stores. Withdrawal is
part of the port. `ContextStore::commit_withdrawal` commits a purge barrier's
salted markers with no object, and from that commit `head`, `read_object` and
`snapshot` treat every withdrawn path or digest as absent. A backend records its
markers in a snapshot with `StoreSnapshot::with_purge_markers`, which drops the
withdrawn heads and objects. `purge::plan` and `purge::withdraw` take the port, and
the contract purges a source and checks that the source, a dependent projection
and a projection derived from it are gone at the next read while an unrelated
one stays. Dependency checking already runs on the port (`freshness::pin` and
`freshness::validate`). A store that passes the contract therefore sets
`maintained::Prerequisites::dependency_checking` and `immediate_withdrawal`
truthfully. The change feed is part of the port too. `ContextStore::salted_ref`
hashes a value with the store's secret salt, the salt of its snapshots.
`ContextStore::head_commit_seq` is the position of the last commit; its default
reads a snapshot. `ContextStore::changes_since` lists what each commit after a
position changed, in order, with no gap, or `StoreError::HistoryExpired`.
`changes::snapshot_cursor`, `changes::watch_changes` and
`freshness::historical_read` take the port, so a product follows its knowledge
base from contextctl's feed instead of a private watermark. A cursor stays keyed
by `salted_ref`, so the salt must stay secret and stable, and a cursor the file
store issued before the move still resumes. `salted_ref` and `changes_since`
are required methods. Adding them broke every product store: a store that keeps
no ordered history refuses them with an error, as a store that never purges
refuses a withdrawal. `snapshot_cursor` now returns a `Result`, since reading
the position can fail. The contract checks that the salt is the snapshots' salt
and never empty, that the position is the snapshot's, and that the history lists
every commit with the objects and heads it moved. The cleanup ledger, physical
erasure, retrieval, compaction, continuation and channels still take
`NamespaceStore` until a product needs them ported. `purge::commit_barrier` is `purge::withdraw` with the
ledger around it. Adding the seam adopts no alternative authority. A relational
or graph database can replace it only after passing the same contract; one namespace
has one configured authority at a time. Migration stops source writes, drains or
pins operations, exports a consistent snapshot, validates identities/digests/heads,
then changes the authority endpoint under an explicit cutover generation. Clients
with the old generation must reconnect; dual authoritative writes are excluded.

A retrieval provider implements candidate search, revision mapping, coverage and
bounded deletion/rebuild. Providers may maintain native graph/vector databases as
derived state. A changed embedding model/index version requires rebuilding or an
explicit compatible coverage transition. Backend conformance does not require equal
similarity scores across implementations; it requires the same authority semantics.

Schemas are explicitly versioned. Readers reject unsupported required fields or
semantics before a mutation is accepted; upgrades create new revisions or validated
store snapshots without rewriting the meaning/digest of an old published revision.
Import validates identity mapping, links, digests, schemas, limits and authorization
in staging before a namespace becomes visible. Imported author/approval fields are
historical provenance, never proof of present human identity or publication rights.
Activating imported policy requires the destination's authorized administrator.

### 12.2 Purge and export

Purge first commits a visibility tombstone/revocation barrier, withdrawing affected
current projections and invalidating source-backed operations. It then removes
payloads, deliveries, indexes, caches and staging according to the retention rule.
Physical cleanup progress is observable. A partially completed cleanup cannot make
the source or its dependent output readable again. Payload-bearing metadata is
stored in purgeable objects; retained commit/tombstone metadata is minimized under
policy, and protected digests are not exposed as searchable identifiers.

Backups identify namespace generation, included commit range, policy/schema/template
revisions and every retained artifact digest. Restore verifies integrity and applies
the retained purge/revocation state before serving readers. Restoring an older backup
requires a current purge/revocation overlay or an operator-controlled recovery mode
that serves no normal reads. Revoked credentials are not restored from exported
content. Offline exports already in a consumer's possession cannot be remotely erased;
backup expiry and recipient handling are part of the deployment's retention contract.

### 12.3 Observability and capacity

Metrics distinguish capture acknowledgement, compression frontier, projection
validity, external observation age, index coverage, queue/operation progress,
delivery, consumer adoption and observed outcomes. Latency/cost are recorded by
operation and domain, with redacted labels. Operators can inspect why a result is
stale, omitted, blocked, withdrawn or unavailable without reading another domain's
private data. Bodies, bearer credentials and restricted source names are excluded
from routine logs.

Each deployment declares maximum namespace/record/artifact sizes, admitted event
rate, concurrent operations, selector complexity, retained history, operation budgets
and service targets. Backpressure refuses new work before durable acknowledgement
when capacity is exhausted. Readers can continue using permitted historical/pinned
artifacts under their freshness policy; overload never silently weakens protected
publication or claims a complete current result.

## 13. Delivery order and validation

Implementation is sequenced by capability dependencies, while the forgectl plan
remains the scheduling authority:

1. Define schemas, revision/identity semantics and the namespace JSONL transaction
   protocol; demonstrate durable capture and exact explicit-file delivery.
2. Add authenticated hosted context operations and the flowd sequential durable
   runtime, with bounded admission, outbox reconciliation, leases and cancellation.
3. Add current-read dependency checks, immediate purge/revocation withdrawal,
   projection sections, coverage manifests and portable artifact prerequisites.
   Maintained projections cannot ship before these checks.
4. Deliver one independent coding/session adapter and profile, then workctl and
   support adapters through the same public contract.
5. Add bounded maintenance, outcome-feedback profiles and optional providers against
   demonstrated demand; conforming alternative authority backends follow the same gates.

This tightens the PRD stage matrix: minimal invalidation, purge withdrawal and a
real consumer are prerequisites for maintained projections, not optional later
enhancements. The flowd workflow extension is a prerequisite for durable context
operations, while multi-step workctl participation remains optional. The PRD
records both as binding in its §14 (amendment 2026-10-09).

**Simplified delivery scope (2026-10-09).** The first durable release is JSONL
authority (§4) plus the baseline retrieval contract of §9.1 — exact identifiers,
relationships, metadata predicates and text search. Optional graph/vector
providers and migration to an alternative authoritative backend are deferred
pending measured demand from a running profile; §12.1's conformance
requirements stay normative so adoption later clears the same gates, and this
scope implies no provider or backend adoption. Evaluation belongs to each
profile (§11; `ctx-continuation-qualification` for coding, `ctx-company-profile`,
`ctx-support-profile`). Observability, quotas, status and limits (§12.3) belong
to the capabilities that produce them — `ctx-flowd-service`,
`ctx-operation-runtime`, `ctx-channel-deliveries` — with integration checks in
`ctx-continuation-qualification`. The existing assembler (§14) keeps its scope
and remains callable throughout.

The PRD's phrase "unopinionated about ... workflow engine" is narrowed by its
explicit flowd dependency: operation definitions and executors are configurable;
flowd remains the required durable runtime. The application/feedback profiles in
§11 add the concrete contracts requested by the outcome review. These are proposed
PRD clarifications, not assertions that its current text already contains them.

| Validation family | Required evidence |
|---|---|
| Storage | Crash after every publication boundary; duplicate/reordered retries; corrupt tail/interior handling; concurrent expected-head conflicts; restore and purge checks |
| Continuation | Several producers, late events, continuous appends, repeated compaction, oversized histories and destroyed original workspace; every acknowledged event classified at resume |
| Freshness/applicability | Pause dispatch, change source/membership/policy, delete evidence, expire observation leases, and mix branches/product tiers/effective dates; no false-current delivery |
| Workflow | Kill flowd/executors between steps and after publication; expire leases; race cancellation and acceptance; reconcile external effects; enforce admission and cost limits |
| Authority | Unauthorized writes, fixed-section edits, omitted restricted citations, synthetic re-import and historical reads after revocation; protected deployment tested across real identities |
| Semantics | Negation, contradictions, failed actions, uncertain results, policy exceptions and dependent-source retraction survive or produce explicit uncertainty across multiple reductions |
| Coding value | Same capable harness with native navigation/tools versus that harness plus contextctl; completed-change quality, total effort, repeated errors and cross-package regressions |
| Support value | Policy/case baseline versus integrated channels and challenge loop; correct resolution, escalations, correction latency, adoption and recurrence over every assigned case |
| Company-domain value | Chronological held-out decisions before/after evaluated interventions; unsupported claims, correction quality and total human/model maintenance cost |

Numerical utility margins, sample sizes and workload limits are profile release
configuration, declared before evaluation. A profile has no production-readiness
claim until these fields and results exist. Fair algorithm comparisons pin source
versions and configurations, report model/embedding differences, and separate
retrieval improvements from end-task outcomes and authority guarantees.

## 14. Traceability and existing implementation

| Requirement or review | Architectural resolution | Plan owners (implementation; evaluation) |
|---|---|---|
| PRD §5–7: sources, hierarchies, templates and storage | §§3–4, §9.2, §10, §12: orthogonal metadata, structured sections and one commit authority | `ctx-domain-model`, `ctx-jsonl-transactions`, `ctx-template-patches`, `ctx-retention-export`; `ctx-continuation-qualification` |
| PRD §8–9; R3, R6: channels and freshness | §§5–6: authoritative read snapshot, dependency certificate, variant/delivery identities | `ctx-snapshot-freshness`, `ctx-channel-deliveries`; `ctx-continuation-qualification` |
| PRD §10–11; R2, R7, R8: long operations and maintenance | §§3, 7–9: separate graphs, durable operation/outbox protocol, bounded prefix reduction | `ctx-operation-runtime`, `ctx-flowd-service`, `ctx-operation-publication`, `ctx-executor-budgets`, `ctx-bounded-compaction`, `ctx-maintained-projections`, `ctx-bounded-maintenance`; `ctx-continuation-qualification`, `ctx-company-profile` |
| R1, R5: exact recovery | §8: capture identity/coverage, late-event handling, recovery profiles and retained artifacts | `ctx-capture-streams`, `ctx-continuation`; `ctx-continuation-qualification` |
| R4; O5: disclosure and circular evidence | §10: fixed input envelope, producer trust and explicit ancestry/independence | `ctx-policy-applicability`, `ctx-purge-withdrawal`, `ctx-governed-proposals`; `ctx-support-profile` |
| R9; O1, O7: fidelity and improvement evidence | §11.4 and §13: outcome linkage, independent evaluation, chronological utility gates | `ctx-governed-proposals`; all three profiles |
| R10; O8: viable release/deployment | §2, §13 and §15: capability handshake and ordered prerequisites for reference profiles | `ctx-flowd-service`, `clean-vm-install-test`; `ctx-continuation-qualification` |
| O2, O3, O4, O6: coding/support outcomes | §3.1, §11.1–11.3: applicability, code evidence, policy decisions, challenge/adoption lifecycle | `ctx-independent-coding-adapter`, `ctx-workctl-adapter`, `ctx-support-profile`; `ctx-continuation-qualification`, `ctx-support-profile` |
| O9: research reproducibility | §9.1 and §13: provider experiments require pinned versions and measured contract traces | deferred pending demand; retained as an adoption requirement |

The PRD's [§17](../technical/contextctl-requirements.md#17-requirement-traceability-and-delivery-scope-amendment-2026-10-09)
carries the finding-by-finding version of this table.

Today [the contextctl crate](../../../crates/contextctl/src/lib.rs) provides explicit
file assembly and manifests. Its [CLI](../../../crates/contextctl/src/main.rs) exposes
`assemble`, `cache-key` and `policy-version`. Its source pinning, digests, ordered
assembly and omission reporting are reusable delivery components.

Shipped by `ctx-domain-model` (2026-10-09): the schema layer of §15 as
[`contextctl::schema`](../../../crates/contextctl/src/schema/mod.rs) — the
namespace-scoped identifiers and the record, revision, source, policy, template,
projection, channel, proposal, delivery and outcome envelopes of §3 and §6, the
five independent dimensions of §3.1, the evidence DAG, live dependency map and
trigger graph as three separate structures, canonical JSON with SHA-256 digests,
the shared `NamespaceRef`/`PinnedSnapshot`/`OperationRef` envelopes of §7 with no
execution state, and validation that refuses unsupported required semantics,
conflicting identities, traversal identifiers and revision cycles or forward
references by name. It is data and validation only: no store, no service, no
network, and no dependency on workctl or the flowd executable. Persistent
namespaces, channels, governed publication, semantic compression and the flowd
context runtime described here still require implementation and their own plan
features.

Shipped by `ctx-jsonl-transactions` (2026-10-09): the namespace JSONL store of
§4 as [`contextctl::store`](../../../crates/contextctl/src/store/mod.rs) — one
exclusive writer per namespace (an `flock` held for the store's lifetime),
immutable objects at validated `<kind>/<id>/revisions/<revision>.jsonl` paths and
digest-addressed artifacts, private staging, and the hash-linked commit journal
as the sole visibility authority. A commit finalises and synchronises its
objects, appends one complete record (sequence, transaction, principal, scoped
idempotency key and request digest, object references and digests, head
transitions, events, outbox intents, completed intents, purge markers, stored
result and previous-record digest), synchronises the journal, installs the head
view and only then acknowledges. Expected-head preconditions, exact-replay
idempotency, changed-payload key reuse, same-identity object replacement and
size limits are refused by name. Recovery trims only an incomplete trailing
line and refuses digest-invalid complete records, interior corruption and
missing committed objects. Rotation writes a synchronised snapshot before a
segment may retire; sequence numbers continue; read pins and pending intents
hold their segments; the replay window is advertised. Idempotency epochs are
service-issued, retire with a marker that refuses their keys as expired, and
cannot retire while pending work pins them. Not shipped here: the flowd-hosted
service around it (authentication, limits, outbox dispatch, snapshot reads and
dependency certificates), which remain `ctx-operation-runtime`,
`ctx-flowd-service` and `ctx-snapshot-freshness`.

Shipped by `ctx-operation-runtime` (2026-10-09): the bounded, namespaced
context-operation facility of §7 and the transport amendment as
[`flowd_authority::context_ops`](../../crates/flowd-authority/src/context_ops/mod.rs)
— normalized versioned sequential plans (every §7.1 budget declared; fan-out,
fan-in, unsupported step kinds, concurrency above one and zero budgets refused
before admission), the §7.2 state machine as one pure transition over the
shared flow engine's readiness rule, and a durable runtime under declared
per-namespace limits (operation count, per-domain operations and concurrency,
retry attempts, deadline reach, and separate capture/reads/maintenance
concurrency reservations). Admission is recorded with the authority store's
atomic checkpointing and fault points before anything dispatches, is
idempotent on the scoped key, and refuses busy by the limit's name. Leases
carry fencing tokens; a lapsed lease is replaced and a superseded fence cannot
report; cancellation records its fence before acknowledging and a publication
receipt found afterwards completes the operation rather than being undone.
Recovery requeues a running operation whose lease lapsed with its attempt
count intact and never invents an output; blocked and parked work is visible
with an owner and a public reason while private labels stay in the record;
per-operation and per-domain usage is persisted. Not shipped here: the gRPC
surface, authentication and the executor adapter (`ctx-flowd-service`), and
contextctl's acceptance under the publication transaction
(`ctx-operation-publication`). The execution-attempt API is unchanged.

Shipped by `ctx-policy-applicability` (2026-10-09): the authority and
applicability rules of §3.1 and §10 as pure functions in
[`contextctl::schema::authority`](../../../crates/contextctl/src/schema/authority.rs).
A policy envelope's `rules` compile to a versioned, bounded, typed predicate
(equality, membership, time comparison, presence, bounded composition) over
named authoritative attributes built from the authenticated principal, the
record's applicability and the two clocks; scripts, unknown attributes and
oversized predicates are refused at compile time. Evaluation is three-valued:
a missing input is unknown, unknown never satisfies a required allow or an
applicability check, and mandatory rules that disagree are a conflict unless
the policy names a resolution. Submit, curate, accept, publish, administer and
declassify are decided separately. A human-controlled transition is an
approval binding: an authenticated, independent human principal present for
the request, bound to the exact candidate digest and policy revision, and
permitted `accept` by the policy; imported approval metadata is provenance
only. Disclosure envelopes are the intersection of the supplied inputs'
audiences; an output's citations cannot widen them, and only a declassification
grant the policy permits can. Not shipped here: wiring these decisions into
the publication transaction and the service surface (`ctx-operation-publication`,
`ctx-flowd-service`) and the purge barrier (`ctx-purge-withdrawal`).

Shipped by `ctx-capture-streams` (2026-10-11): the capture stream of §8.1 as
[`contextctl::capture`](../../../crates/contextctl/src/capture.rs). An event is
named by producer, session incarnation and producer sequence. On acceptance it
takes two separately assigned positions: a dense **capture position** within its
stream and the **namespace commit position** of the store commit that made it
durable. Offering an identity again with the same bytes returns the original
positions and stores nothing; different bytes are a conflict that changes
nothing. A delayed event takes the next capture position whatever its source
time says. A stream records, per producer incarnation, every sequence seen, so
a known gap is a derived fact and a late event that fills it closes it.

Each stream declares its adapter: `durable`, `bounded_loss` or `best_effort`,
a payload limit with what happens beyond it (refuse, or store truncated and
mark it, keeping the digest of the full bytes), and how many events one
admission accepts (the rest are answered back-pressured and kept nowhere).
On disk a segment holds an `accept` line written before the store commit and a
`committed` line written after it; an event is acknowledged only after the
second. The commit carries an idempotency key naming the stream and capture
position, so on reopening, an accepted-but-unacknowledged event is either found
in the store and acknowledged (listed as recovered, with no second commit) or
not found and listed as lost. A failed capture leaves the stream unusable until
it is reopened. Explicit-file delivery (`deliver_to_file`) writes a position
range as deterministic JSONL and returns a manifest with the stored and source
digest of every event and every omission with its reason. Not shipped here:
the flowd capture service and vendor adapters (`ctx-flowd-service`), channel
publication of captured events, and compaction over capture positions
(`ctx-compaction-*`); the stream is a library with no network surface.

Shipped by `ctx-executor-budgets` (2026-10-11): bounded execution of one leased
step behind an executor-adapter trait, as
[`flowd_authority::context_ops::executor`](../../crates/flowd-authority/src/context_ops/executor.rs)
(transport-neutral) and a confined-command adapter in
[`forge_flowd::context_executor`](../../crates/flowd/src/context_executor.rs).
The runner builds the **input envelope** itself: operation, step, the lease's
fencing token, the pinned snapshot and the digest of every input, so an
executor cannot choose what it is told it was given; an input the plan step does
not name is refused. Budgets are enforced from outside the executor: input
bytes before it starts (an oversize input spends nothing), wall time by a
deadline the runner holds (an executor that ignores cancellation is abandoned
and its late answer discarded), and output bytes, tokens, model calls and cost
through a meter the executor must charge, with any refused call remembered so
an executor that ignores the refusal still fails. A step that fails, exceeds a
budget, times out or is cancelled is reported with no output digest, so it can
never become an accepted candidate. A cancellation fence stops the running
step and reports nothing. A success is retained, with its envelope and usage,
in a digest-addressed candidate store; a report refused for a superseded or
fenced lease discards what was retained for it.

What an executor may hold is a set of grants (credentials, tools, egress) that
the server intersects with a per-capability policy; asking for more is refused
before anything runs. Credential values never print, and are redacted from
error text. Each retained candidate records whether its inputs were **enforced**
(the executor could read only the envelope) or merely **asserted** by an
external agent, in which case ambient knowledge is recorded as unknown and the
record says it is not evidence of independence. The confined-command adapter
mounts only the granted inputs, read-only, on a read-only root with no network,
forwards only granted credentials, caps cpu, memory and processes, kills the
container on cancellation or when output passes its budget, and discards output
that echoes a granted credential. Not shipped here: egress grants (the adapter
refuses them; the egress proxy is not part of it), the model-call adapter that
would call `charge_model_call`, the gRPC surface and executor authentication
(`ctx-flowd-service`), and acceptance of a candidate under the publication
transaction (`ctx-operation-publication`).

Shipped by `ctx-flowd-service` (2026-10-11): the context domain service hosted
in flowd, described in [`docs/technical/context-service.md`](../technical/context-service.md).
A `ContextService` joins `Flowd` on the same authenticated TLS carrier and
session store, with a capability handshake, source publication, capture,
exact evidence reads, bounded artifact staging and exact digest reads, and a
redacted status. Principals and scopes are resolved on the server from the
bearer credential; a session must hold the action and be scoped to the
namespace, and neither content nor machine access grants publication. Every
namespace, record, artifact, event, selector, history and evidence limit is a
`context_*` key of the existing `control_plane:` block, refused by name at
admission before anything is acknowledged, with separate in-flight reservations
for capture, reads and maintenance. The deployment states what its install
profile does and does not guarantee, and a latency target is advertised met only
after it has been measured. The engine crates depend on neither flowd nor
workctl, and the assembler commands are unchanged. Not shipped here: the
retention consumer that honours artifact pins (since shipped as
`contextctl_retention::retention` by `ctx-retention-export`),
acceptance under the publication transaction (`ctx-operation-publication`),
checkpoint restore (`ctx-continuation`), and a typed client wrapper.

Shipped by `ctx-snapshot-freshness` (2026-10-11): the truthful-freshness rules
of §5 as [`contextctl::freshness`](../../../crates/contextctl/src/freshness.rs),
over a new atomic `NamespaceStore::snapshot` (heads, retained digests and purge
markers at one commit position). A read pins a snapshot, states `current_at=R`
and is refused rather than served from a position behind an acknowledged commit
`S`; a read across namespaces returns a version vector with each namespace's own
freshness and says when two vectors are concurrent. A **dependency certificate**
names the exact revisions and their digests, live heads, each selector's exact
membership digest (evaluated directly under a bound), policy, template, schema
and applicability heads, external observation leases, the capture frontier, the
transformer's evidence, and the certificates of the ancestors it was built from.
`validate` decides it from the snapshot alone, so no invalidation dispatcher is
involved: a paused one cannot make a superseded projection read as current, and
an invalid ancestor is found through the descendant's certificate even before it
is regenerated. The answer is `current`, `stale` (a known change, a purge or an
altered revision), `unknown` (an observation lease that has lapsed, however
unchanged the last digest) or `unavailable` (a selector past its bound, evidence
not retained, a certificate that depends on nothing). A cached verdict is reused
only at the position it was proven at. An asynchronous candidate is revalidated
at delivery against a fresh snapshot; its generation snapshot is reported
separately, a stale required section makes the whole document non-current and a
stale optional one is labeled, coverage of a frozen capture prefix is a separate
value from freshness, and a running refresh never upgrades stale content.
Historical reads return retained revisions under current access and retention,
and streamed reads re-check admission at each chunk, so revocation takes effect
within one chunk and delivered bytes are not recalled. Not shipped here:
wiring these checks into the service surface and publication transaction
(`ctx-operation-publication`), derived dependency indexes that accelerate the
same decision, and a reusable proof across positions.

Shipped by `ctx-template-patches` (2026-10-11): the structured template of §9.2
as [`contextctl::template`](../../../crates/contextctl/src/template.rs). A
template is versioned data with sections that have stable ids, a kind
(`literal`, `reference`, `curated`, `generated`), requiredness, the principals
allowed to edit them, an input selector, applicability, typed validation rules
(no scripts), a byte budget, and whole-document invariants; Markdown is one
rendering. Literals and references are written only by trusted assembly, and no
patch can touch them, so a heading cannot be read as a permission. An executor
returns typed add, replace and remove operations; each replace and remove names
the digest of the content it is based on, and the projection base is either an
exact revision or, by explicit choice, any revision in which the touched
sections are unchanged. `apply` returns the new projection or rejects the
candidate as a whole with every reason found: unknown, fixed, unauthorized,
inapplicable, conflicting, duplicated or over-budget operations, a required
section removed, a failed rule or invariant. It never keeps the valid part of a
bad candidate, never marks the inputs of a rejected one incorporated, and leaves
untouched sections byte for byte. An ephemeral projection is never retained; a
pinned one is stored as a revision of the namespace under an expected head;
refresh of a maintained projection is disabled and says it waits for
`ctx-maintained-projections`. Moving to another template revision is an explicit
migration whose steps rename, drop (curated or generated loss must be
acknowledged) or supply sections, which refuses a change of section kind (who may
write it) and anything unaccounted for, and which carries curated content over
unchanged. Not shipped here: incremental refresh bookkeeping and budget
enforcement by tokenizer (`ctx-maintained-projections`, `ctx-bounded-compaction`),
and wiring patch acceptance into the publication transaction
(`ctx-operation-publication`).

Shipped by `ctx-operation-publication` (2026-10-11): the two-log discipline of
§7.2, in [`forge_flowd::context_publication`](../../crates/flowd/src/context_publication.rs)
and the operation guard added to
[`flowd_authority::context_ops`](../../crates/flowd-authority/src/context_ops/runtime.rs).
A knowledge commit records an outbox intent named `<namespace>/<trigger
commit>/<rule>`; the dispatcher admits the operation under that name as its
idempotency key and only then retires the intent in a second commit, so a crash
between them re-admits to the same operation and neither loses nor doubles the
work, and a busy runtime leaves the intent owed. Acceptance takes the runtime's
**operation/authorization guard**, rechecks the lease fence, the absence of a
cancellation fence, the retained candidate and the principal's current
permission, then the dependency certificate against a fresh snapshot, and only
then takes the namespace write lock inside the store commit, which carries a
publication receipt keyed by the operation. The runtime records completion last.
A retry replays the receipt rather than publishing again; `recover` completes an
operation whose receipt is in the journal but unknown to the runtime; a stale
dependency or a moved target supersedes the candidate without publishing. Lease
replacement, cancellation and anything the host wraps in `serialize` (a session
revocation) take the same guard, so none interleaves with a publication, and
the lock order is always the guard and then the namespace lock. A cancellation
either finds a receipt, completes the operation from it and reports what was
already committed, or records its fence durably before it answers, after which
nothing publishes. A step whose outcome is lost (`interrupted`) is parked as
`blocked` with the owning system named and is never retried automatically; that
system reconciles it as not applied (the step may run again) or applied (the
operation fails rather than repeat the effect). Also fixed: a refused
cancellation of an operation that had already ended no longer leaves a
cancellation fence in the in-memory record. Not shipped here: contextctl's
semantic validation of a candidate before it is offered to `publish`, the gRPC
surface for dispatch, cancellation and reconciliation, and a dispatcher thread
(callers run `dispatch_outbox` and `recover`).

Shipped by `ctx-purge-withdrawal` (2026-10-11): the purge of §12.2 as
[`contextctl::purge`](../../../crates/contextctl/src/purge.rs) over the namespace
store, and its orchestration with the operation runtime in
[`forge_flowd::context_purge`](../../crates/flowd/src/context_purge.rs). A purge
**plans** what it withdraws (the source's revisions, then every pinned
projection whose dependency certificate reaches the source or another withdrawn
projection, with all their revisions and content digests) and commits one
**visibility barrier**. From that commit the store treats the objects as absent
for current reads, historical replays, selector membership, head listings and the
derived head index, and the freshness checks report anything depending on them as
purged or changed, with no dispatcher involved. The barrier runs under the
runtime's operation guard, so a publication either committed before it or sees
it. Only then does the purge fence every operation that reads `source:<id>` or
holds a retained candidate built from withdrawn content (through the runtime's
`cancel_operation`, so one that already published completes from its receipt),
discard staged candidates built from withdrawn content, and acknowledge. A step
is not started on withdrawn inputs and a candidate built from them never
publishes. Physical cleanup then removes the bytes, and the directories that
carried the name, for objects and artifacts that have a marker, and nothing else.
Its progress is a durable ledger of counts, visible until it is done, that a
crash resumes from the ledger and the store alone; a half-finished cleanup readmits
nothing because markers, not files, decide visibility. Recovery tolerates the
missing bytes of a withdrawn object. Markers are hashes under a per-namespace
secret salt, so the barrier record, the ledger and a head listing carry no source
id, path or digest. Not shipped here: rewriting earlier hash-chained journal
commits, which still hold the paths and digests of what they published, backup
restore under a purge overlay, and export rules (`ctx-retention-export`);
projections are found through the certificate they carry, so a published
projection that records none cannot be proven to derive from a source.

Partly shipped by `ctx-retention-export` (2026-10-19): backup, restore and purge
overlays as [`contextctl_retention::backup`](../../crates/contextctl-retention/src/backup.rs). `export`
copies one namespace while the commit guard is held and writes a manifest: the
lineage digest, the committed range, the last record digest, every visible head
(policy and template revisions among them), the schema and policy format
versions, the retained artifact digests, and a SHA-256 and length for each file.
The manifest can be sealed with an operator key. The purge salt is never copied,
so restore takes it from escrow and checks it against the lineage digest.
`restore` copies each file into a private staging namespace while checking its
digest, refusing unlisted files, unsupported formats, size-limit violations and
journal or object mismatches. It then reopens the copy through the store's own
recovery, checks the heads and their revisions, applies the destination's current
purge overlay (which must be at or past the backup's last commit), erases what
the overlay withdraws, and renames the copy into place. Without an overlay the copy
lands under `recovery/`, where no reader opens it. The restoring principal must
appear in the destination's `administrators` file. Principals recorded in the
backup's journal confer no rights.

The same feature (2026-10-19, second round) adds the retention side as
[`contextctl_retention::retention`](../../crates/contextctl-retention/src/retention.rs). Source
(`sources`, `records`, `relationships`), projection and delivery revisions and
execution retry epochs each take their own policy: keep the newest N superseded
revisions (or epochs) and anything younger than M commits, expiring only what is
past every bound set. Configuration kinds never age. A current head, a revision a
live read pin still sees, a revision the caller pins, and an epoch a pending
outbox intent or the caller pins are kept and reported with the reason. A
revision whose publishing commit has left the journal has no known age and is
kept. Expiry commits the revisions' path markers, as a purge does, so they are
unreadable at once and a restore under the current overlay cannot bring them
back; erasure then removes the bytes, and a run stopped in between is finished
by the next. The report names what expired, what was kept, what was physically
erased, what withdrawn bytes remain, and every retained object whose bytes are
missing or damaged. `expire_backups` deletes a namespace's own backups older
than a commit bound and says how many withdrawn files each surviving backup still
holds. Copies already handed to a consumer are outside its reach. Store recovery
now remembers every epoch a commit used, pinned or retired, so a reopened or
restored namespace neither refuses a pending retry as an unknown epoch nor issues
that epoch again. The manifest records the namespace's cutover generation
(`namespace.jsonl`, first generation when absent); a restore checks it against
the copied namespace file and activates the next generation.

Both modules live in the `contextctl-retention` crate rather than
`contextctl`, so `forge-flowd`, which links `contextctl`, does not link them
into its dependants' test executables (`tests/debug_info_budget.rs`).

Not shipped by that feature: an upgrade path between schema formats. Only
format 1 exists, so a backup or namespace file naming another format is refused
in staging and no older fixture is upgraded; the generation field is the one
addition, read as generation 1 when absent, and changes no published revision or
digest. There is also no flowd operation or CLI that drives backup, restore or
retention yet.

Shipped by `ctx-channel-deliveries` (2026-10-11): the channel surface of §6 as
[`contextctl::channel`](../../../crates/contextctl/src/channel.rs),
[`retrieval`](../../../crates/contextctl/src/retrieval.rs) and
[`changes`](../../../crates/contextctl/src/changes.rs), with a JSON/JSONL command
line (`contextctl channel ...`: `define`, `read`, `replay`, `deliveries`,
`evidence`, `watch`, `capabilities`) over a namespace store. A channel is a
versioned definition (`channels/<id>`, published with an expected head, its
selector text parsed and refused at definition time). A read pins a snapshot at
`R >= S`, selects content, renders it with the baseline assembler and retains the
rendered bytes and a manifest as artifacts under a receipt of kind `deliveries`.
Four identifiers stay apart (channel, channel revision, projection revision,
delivery) and every read is a new delivery, even concurrently and from the same
recipe. The receipt binds audience, purpose, applicability, tokenizer, snapshot,
manifest digest and rendered digest; the variant's parameters are private, and
the receipt carries only a salted reference to them. Replay returns the retained
bytes only after the caller's current policy allows it and only while they are
not withdrawn; a caller outside the audience cannot tell a delivery exists. A
manifest carries a dependency certificate, so a retained delivery can later be
judged stale or unavailable without being replayed.

Retrieval is bounded and ordered: applicability is resolved before any optional
selection (an undecidable one is an error for mandatory content and an omission
for optional), mandatory content is reserved first and overflows rather than being
displaced, then exact-id, relationship, metadata and text selection fill the rest
with the reason each item was chosen, the revisions it cites and whether the
reader can see that evidence. What the caller may not see leaves no omission, no
count and no trace. Search coverage, capture coverage and semantic confidence
are separate; an answer is exhaustive only when the scan reached every candidate
and no evidence is missing, and the baseline reports no confidence. A provider
selector is refused until the provider passes scope, revision, coverage and purge
conformance, and is never answered with the baseline in its place. Typed errors
(missing, forbidden, conflict, applicability unresolved, stale, unknown freshness,
unavailable evidence, overflow, overload, unsupported capability, cursor expired,
cursor invalid) each have a stable code. Lists page through cursors bound to the
principal and scope and indexed into what the principal can see, with no totals.
Change notifications are at-least-once with opaque cursors bound to a principal
and scope, event identities stable across reconnects and journal rotation, an
explicit resnapshot when history is gone, and a notice that never claims adoption.
Not shipped here: the service RPCs for these operations, asynchronous reads
beyond the bounded operation-id sink, delivery adoption and outcome records, and
semantic providers.

Shipped by `ctx-bounded-compaction` (2026-10-11): the bounded hierarchical
reducer of §8.2 as [`contextctl::compaction`](../../../crates/contextctl/src/compaction.rs),
reading events through a new `CaptureStream::read_events`. A compaction freezes a
stream prefix `P` with a policy and a selector snapshot; later capture cannot
change it, and a delayed event, which takes a later capture position, falls after
it. Extraction is deterministic and first: goals, constraints, pending and
completed effects, identifiers, sources, policy exceptions, failures, negations,
uncertainty, claims and their resolutions are lifted out by line in capture order
and carried verbatim, never reworded; contradictions between claims and effects
with no completion are carried until evidence resolves them. What is left is
reduced through immutable chunks and groups of at most `max_fan_in` summaries up
to one root. The engine computes what a summary covers (the exact union of its
children) and refuses a reducer's output that cites an anchor its inputs do not
hold, resolves a contradiction or reports an effect verified without evidence in
the frozen prefix. A summary that drops a negation its inputs carried is flagged;
nothing is described as semantically lossless. Calls, input and output tokens,
cost and elapsed time are metered against fixed limits, and required facts that do
not fit are an explicit overflow or, if configured, split into named linked parts;
nothing is silently truncated. The coverage manifest partitions every position
through `P` into incorporated or explicitly excluded (selector exclusions and
unreadable payloads by name), with source-sequence gaps and unresolved effects,
and is verified before a checkpoint is returned. Unchanged chunks are reused by
content and transformer version; every Nth reuse is re-derived from source within
a separate rebuild budget that drift is checked against, and a detected drift
replaces the cached summary. Checkpoints advance by compare-and-swap on the head
and never regress (`(prefix, generation)` must increase); a later append leaves a
completed prefix valid and reports the newer events as coverage, while a
correction or retraction of an event inside it, or a changed policy or selector,
invalidates it. Intake is finite with a visible overload response, and a client
may discard its original only after durable capture through the prefix and an
accepted checkpoint. Not shipped here: a model-backed reducer behind the executor
adapter and the flowd operation that drives compaction (`ctx-continuation`).

This architecture selects mechanisms and ownership. It does not close review
findings by documentation alone, adopt an external memory provider, or claim that
the three outcome profiles have passed their evaluation gates.

## 15. Module boundaries and capability negotiation

Added 2026-10-09 (`ctx-contract-alignment`). Proposed module layout for the
dependency direction in §2; crate names may be refined while the ownership and
the arrows stay. Nothing below exists yet except the assembler.

| Module | Owns | May depend on | Must not depend on |
|---|---|---|---|
| `contextctl-schema` (pure) | Versioned record, revision, relationship, policy, template, projection, channel and proposal schemas (§3); selector and applicability evaluation; dependency validation; projection assembly and section patching (§9.2); authority rules (§10) as pure functions over resolved authority | `forge-core` serialization and digest conventions | workctl, forgectl, a vendor SDK, the flowd executable, any store or network |
| `contextctl-service` | The namespace JSONL transaction protocol and commit journal (§4); snapshot reads and dependency certificates (§5); publication acceptance under the runtime guard (§7.2); outbox dispatch; retention and purge (§12.2) | `contextctl-schema`, a store interface, flowd host capabilities (resolved authority, limits, credentials, files) | an LLM, a prompt, a vendor, workctl |
| `contextctl-client` and CLI | Channel reads and pins, change cursors, evidence fetch, observation and proposal publication, operation inspection, offline bundle reading; JSON/JSONL rendering | `contextctl-schema`, the flowd client crate | the service module, the store |
| flowd host | Authentication, scope and limits, the durable namespaced operation runtime (§7, transport amendment 2026-10-09), executor leases and confinement, storage custody | `forge-sandbox`, the generic durable operation runtime | knowledge semantics: what is relevant, canonical or publishable |
| Source and session adapters, workctl adapter | Capture, rendering of delivered context, delivery receipts | `contextctl-client` | the service or store directly |
| `crates/contextctl` (existing assembler) | Explicit-file assembly, manifests, `assemble`/`cache-key`/`policy-version` — unchanged scope (§14) | as today | nothing new; its caller-declared trust labels are never read as authenticated authority |

### 15.1 The library and the `harness` feature

Status: decided 10 November 2026 (owner decision 1 of
the control flow design (`control-flow-design.md`) applied to this crate; feature
`contextctl-library-for-products`). `contextctl` lives in the shared `crates/contextctl` directory, not
under `ctl/crates`, so a product worker may link its library (`scripts/product-deps.toml`,
[`melt/docs/decisions.md`](../../../melt/docs/decisions.md)). The crate keeps its name, its API and its
behaviour. One default feature, `harness`, holds everything a product does not link.

| Part | Modules and files | Needs `harness` |
|---|---|---|
| Library | `schema`, `store` (the `ContextStore` port and the file store), `assemble` (`assemble` and `assemble_from`), `source` (the `ContentSource` trait), `manifest`, `request`, `policy`, `digest`, `freshness`, `maintained`, `template`, `capture`, `channel`, `changes`, `retrieval`, `compaction`, `continuation`, `purge`, `propagation`, `company`, `support` | no |
| Harness readers | `source_harness`: the reader of `Source::Revision` (a `git` subprocess) and of `Source::WorkingTree` (the file system), and `policy::check_on_disk` | yes |
| Harness modules | `coding` (the coding profile, `git` subprocesses) and `workctl` (the workctl adapter) | yes |
| Binaries | `contextctl` and `contextctl-coding`, with `clap` | yes |

Built with `default-features = false`, the crate links `serde`, `serde_json` and `sha2` only. It links no
`clap`, no `libc` (the namespace lock is `File::try_lock`), no async runtime and no ctl crate, and it spawns
no process. `assemble` then refuses a `Source` it cannot read, and the caller supplies the content through
`assemble_from` and a `ContentSource`, for example one over its own `ContextStore`. With the same content the
manifest and bundle are byte-identical to `assemble`'s. `crates/contextctl/tests/boundary.rs` holds the line:
the direct dependencies, the forbidden crates in the tree, the process scan over the files outside the gated
list, and the paths the moved tests and documents read. The crate's own tests link ctl crates (a flowd for the
continuation test, `forge-eval` for the support profile) through a tests-only allow row.

Versioned capability negotiation is how a client and an installation agree on
what the installation can promise:

- The handshake (§2) advertises `protocol_version`, `schema_version`, backend
  type, custody profile (`protected`, `cooperative`), supported operation step
  kinds, retrieval capabilities (exact, relationship, metadata, text; optional
  provider kinds by name), and size limits. All are versioned; a field a client
  does not know is ignored, a capability it requires and does not find is a
  refusal before any request.
- A client states required capabilities per request; the service rechecks them
  at admission, since discovery is not a reservation (transport §8.1).
- Schema versions are explicit on every stored object (§12.1). A reader refuses
  an unsupported required field before accepting a mutation; an upgrade never
  rewrites the meaning or digest of a published revision.
- Guarantees this document labels proposal stay refusable until implemented:
  an installation never advertises a capability its build does not carry, so a
  client cannot be told a maintained projection or a purge barrier exists before
  the feature that provides it has shipped.


**Shipped by `ctx-continuation`** (`crates/contextctl/src/continuation.rs`,
`tests/continuation.rs`). `resume` composes, at a captured boundary R, the
accepted checkpoint through P, every eligible event in (P, R], the required
policies and the required artifacts. Internally each accepted position through R
is incorporated, tail-delivered or excluded by name (`Accounting::is_exact`). The
public receipt carries the capture frontier and the coverage frontier as separate
numbers, lists source gaps as gaps, and says only `Complete` or `Redacted`, with no
count of what was withheld. Required evidence the caller may not read makes the
continuation unavailable, as do a revoked, missing or changed policy, an invalid
checkpoint, a boundary inside P or beyond capture, and a tail over its limit.
`context_only` reports workspace availability as an external prerequisite.
`workspace_present` compares commit and dirty state with the runner's probe.
`portable_artifacts` verifies each source, patch or snapshot and result artifact
by digest, from the namespace or an immutable address; a mutable path, a missing
or mismatched artifact, a dirty workspace with no recorded dirty work, evidence
bound to another workspace and evidence from a non-authoritative producer are all
refused. `acknowledge_portable` commits only after that verification. `advertise`
names the facilities each profile lacks. `plan_pending_effects` repeats nothing
unless the owning system says it did not happen. `destructive_compaction_allowed`
needs durable capture through the prefix and a checkpoint covering it.
Honest limits: snapshot creation and restore stay the runner's (`WorkspaceProbe`
is observe-only), and there is no service RPC for resume yet.

**Shipped by `ctx-independent-coding-adapter`**
(`crates/contextctl/src/coding/`, `src/bin/contextctl-coding.rs`,
`tests/coding_adapter.rs`). `contextctl-coding` is a runnable harness adapter
that knows nothing about workctl. It reads one versioned configuration
(`coding/1`, any other version is refused) and drives capture, checkpoint,
continuation and delivered revision receipts through the library contract, in
separate processes, printing JSON. It resolves repository, branch, commit,
uncommitted work and dependency versions (`Cargo.lock`, `package.json`,
`requirements.txt`). Discovery returns file, symbol, caller, test and
configuration hits, each with its path, line and the digest of the file it came
from, plus index coverage: files scanned, files skipped with a reason, and
whether a limit capped the search. An empty result is reported as an unknown
touchpoint, not as an answer. The original bytes behind a hit are returned only
while the file still has the hit's digest. Command results are captured as
evidence only from an authoritative producer, with an environment image, and
only about the workspace state they ran against; resume binds retained
evidence to that state. A failed approach is a record whose applicability holds
the dependency versions and repository it was learned under, plus its branch.
`advice` judges each against the workspace now and returns `applicable`,
`revalidate_first` with the reasons (dependency changed, branch differs),
`unresolved` or `superseded`; a delivery through the advice channel omits what
does not apply and names the exact record revisions it did deliver.
`revalidate_failed_approach` either records the new scope or retires the advice.
Honest limits:
- The adapter opens the store directly, as the developer profile does. The
  service transport for these operations is not wired.
- `snapshot` retains the committed source as a `git archive` tar and the dirty
  work as a record. `restore` rebuilds a workspace from a clone source plus
  that record. Restoring from the retained archive alone is the runner's.
  Portable recovery also needs the authoritative command results the session
  ran under, which only the session knows: `snapshot --evidence <digest>`
  names them (added by `ctx-continuation-qualification`, below). Without one,
  `resume` reports `MissingArtifact(ResultEvidence)` rather than offering an
  incomplete recovery.
- Discovery is line-based text search. It has no language parsing, so a symbol
  defined by a macro or under another name is a miss that coverage cannot see.
- The checkpoint reducer joins text. There is no model-backed reducer, and
  the continuation versus code-quality evaluation against a native baseline
  belongs to `ctx-continuation-evaluation` (it was
  `ctx-continuation-qualification`'s until the operator split the two on
  2026-10-20; that feature's end-to-end test drives this adapter through a
  protected deployment, and claims no improvement).

**Shipped by `ctx-governed-proposals`** (`crates/contextctl-governance/src/proposals.rs`,
`cluster.rs`, `feedback.rs`, `tests/governed_proposals.rs`). This is a library
contract over the namespace store; it is not yet a service RPC or a CLI command.
The crate is separate from `contextctl` so that `forge-flowd` and forgectl do
not link it, which keeps forgectl's library test executable within its
debug-info budget. Nothing in the workspace depends on it yet, so the flowd
touchpoint of this feature (expose the transitions to the service) is proposed,
not shipped. Criterion coverage is tested only through the library API.
- *Transitions.* `submit`, `accept`, `reject`, `withdraw` and `supersede` each
  write a new immutable revision of the proposal under a guarded head
  (`proposals/<id>`). A proposal carries target and expected base revisions,
  evidence, the governing policy and its exact revision, and the roles whose
  approval it needs. Rejected, withdrawn, superseded and accepted are terminal.
  Supersession commits the old and successor proposals together.
- *Recheck on commit.* `accept` re-reads the proposal head, the policy head, every
  base head and the disclosure of every supplied input, and the commit itself
  carries the proposal, base and policy head preconditions. A base, proposal or
  policy that moves between check and commit is a conflict. Acceptance publishes
  the candidate as the target's next revision in the same commit, citing the
  evidence and naming the generator in its derivation, so a generated record keeps
  its synthetic origin.
- *Approvals.* A human route needs exactly the required roles, filled one for one
  by distinct, authenticated, human principals whose binding names this candidate
  digest and this policy revision. The submitter and the generating executor can
  never approve or grant declassification for their own candidate. Fixed sections
  also need `administer`, declassification targets need an independent
  `declassify` grant, and neither fixed sections nor human-controlled
  foundations accept automatically. Only a `delegated` target accepts through a
  service principal, only for the delegated evidence kinds, only from attested
  inputs, and, if high authority, only with an independent evaluation that passes
  `promotion_gate`.
- *Disclosure.* The output audience must fit the intersection of the inputs'
  audiences, at submission and again at acceptance. A citation never widens it.
  An unavailable or purged input refuses the acceptance.
- *Imports.* `import_proposal` records a claimed status and approval names as
  provenance. The proposal is pending, external and unattested, and an imported
  identity is never an authenticated approver.
- *Evidence clusters.* `EvidenceCluster` records originating events, copies,
  consumed deliveries, synthetic re-imports and unknown ancestry. Only distinct
  first-hand events count as independent confirmations, and a target can require
  a minimum. Twenty copies of one report remain one origin.
- *Feedback lineage.* Consumption, declared use, observable action, outcome,
  diagnosis and evaluation are separate content-addressed records that point at
  one another (`lineage` walks back to the delivery). Recording the same fact again
  returns the same record. Outcomes may be unknown, and attribution may be unknown
  or weak. Model, tool, source and environment versions are stored with each outcome
  and evaluation, and a changed confounder caps an evaluation's attribution at weak.
- *Interventions.* An intervention binds hypothesis, diagnosis, baseline revisions,
  affected consumers, evaluation plan and withdrawal policy, as revisions under
  `interventions/<id>`. Evaluators need the plan's evaluator role and cannot have
  generated, diagnosed or proposed the change. A failed intervention becomes
  withdrawn or superseded and lists the consumers whose derived views are
  invalidated. `rollback_plan` never returns a revoked baseline revision, and any
  return is a new proposal.
- *Honest limits.* There is no gRPC method, flowd capability or CLI command for
  these operations yet, and the `flowd` capability handshake does not advertise
  them. Principals are supplied by the caller of the library, which a service must
  authenticate before calling. Which evaluators hold the evaluator role is the
  caller's principal data, not a stored grant. The hold-out discipline, time horizon
  and maintenance-cost accounting of §11.4 are recorded in the plan and not measured
  here. Consumer notification of an invalidated view is a list for the caller to
  act on.

**Shipped by `ctx-workctl-adapter`** (`crates/contextctl/src/workctl.rs`,
`crates/contextctl/tests/workctl_adapter.rs`, `workctl/src/context_adapter.rs`,
`workctl/src/tests/context_adapter.rs`). The module is the contract a workctl
step calls. workctl depends on it only for an opt-in hook:
`flow auto --context-store <dir>` turns it on. Without the flag the step runs
exactly as before and no store is created.

What an opted-in prompt step does, in order:
1. Pin: `pin_step` resolves the workspace and the advice channel and retains the
   exact receipt. A pin that fails refuses the step, and the agent never runs.
2. Hand off: `hand_off` composes the continuation from the latest checkpoint
   and the tail after it, redacted and placed before the prompt. A
   continuation that cannot be composed refuses the step, by name.
3. Run the agent, then redact its reply.
4. Capture: `verify_receipt` checks the receipt against its retained bytes,
   then the step records the delivered receipt, the reply, each file named by
   `flow auto --context-log` (repeatable), and one tool outcome, all under the
   vendor that answered. The checkpoint then advances through the boundary
   that step was handed, and never past it.

Accounting rules:
- The checkpoint advances only in step 4, after a durable capture. A step that
  fails before its capture (a down vendor, a refused pin) advances nothing, so
  its retry, on the same or another vendor, is handed the same continuation.
- Each vendor keeps its own producer sequence, so switching vendors creates no
  gap. `capture_limits` states the coverage limits: capture class, sequence
  gaps, truncated events and lost payloads.
- `adopt` takes a refreshed pin only at `StepStart`. At `MidStep` a changed pin
  is refused, so a running step never sees new context. The flow hook pins
  afresh at the start of every attempt, which is a step-start boundary.

Shipped and tested:
- Interrupt and vendor switch: `an_interrupted_flow_resumes_on_another_vendor_and_the_same_continuation_is_handed_once`
  runs a two-step flow, fails the second step's vendor, resumes on another
  vendor, and checks that every attempt got the same continuation text, that the
  stream holds six events with no duplicates, and that the checkpoint sits at 3.
- Refused pin: `a_required_pin_that_is_unavailable_refuses_the_step_and_the_vendor_is_never_called`
  and `a_step_whose_context_cannot_be_pinned_is_refused_before_it_completes`.
- Session logs: a missing declared log is recorded as `unreadable`, never skipped.
- Disconnect and backpressure: exercised at the library level by
  `crates/contextctl/tests/capture_streams.rs`, which reopens the store after a
  crash before and after the commit, and by the admission-capacity test there.
  The flow hook has no service connection, so no transport disconnect.
- Capture truncation: exercised by the payload-limit tests in
  `capture_streams.rs`, and the `context limit:` line is printed by the flow.

Honest limits:
- The hook covers `flow auto` only. `workctl work`, `loop` and the continuous
  resume path do not opt in.
- The hook does not inject the pinned advice into the prompt. Only the
  continuation is injected.
- Disconnect and backpressure are not exercised through workctl or through a
  real vendor process. They are library-level results.
- The required-policy path through workctl means an unpinnable workspace or
  store. The handoff passes no required policies, so a policy-specific
  unavailability is not exercised.
- A recovered reply is captured again on each resume, so its observation can
  repeat. The receipt is the pin taken on that visit.
- `capture_observation` reads the stream to find the vendor's last sequence, so
  each capture costs a scan of the accepted events.
- Step-level flow tests use an echo or shell stub vendor, not a real agent CLI.
  No coding outcome or production qualification is asserted here. That belongs
  to `ctx-continuation-qualification`.

**Shipped by `ctx-support-profile`** (`crates/contextctl/src/support/`,
`crates/flowd/src/context_support.rs`, `crates/eval/src/support.rs`,
`examples/support/`, `crates/contextctl/examples/support_reference.rs`;
tests in `crates/contextctl/tests/support_profile.rs`,
`crates/eval/tests/support.rs` and `crates/flowd/tests/context_maintenance.rs`).
It implements §11.3 as a library contract.

Policy before explanation (`support::applicability`):
- The support system supplies product, version, entitlement, audience and
  effective time. `resolve` decides one topic from clauses that carry scope,
  precedence, exceptions and a mandatory flag.
- Every required policy must be present at its declared revision and not
  revoked. The clause set must fit its declared bound. Otherwise the result
  is `unavailable`, by name.
- A mandatory clause or exception that needs a missing input hands off and
  names the missing input. A conflict between equal-precedence mandatory
  clauses hands off. So does a clause whose decision is itself a handoff, or
  a topic no mandatory clause settles. Advisory clauses never decide.
- `check_explanation` refuses generated text that states another decision,
  even when its citations are real. It also refuses text that leaves out a
  binding clause or an applied exception.

Consumers (`support::consumer`):
- `check_before` compares the revisions a resolution used with a current read.
  A changed or revoked policy makes a consequential reply or an action
  revalidate. A consumer that cannot read current state hands off. Only an
  informational reply may run on held state, inside its declared window.
- `perform_action` passes the passed check's `ActionEvidence` to the support
  system's `ActionAuthorizer`, which makes the final check against its own
  action state. The record keeps the policy versions the action ran under.
  Nothing in contextctl can mint an authorization.
- `AdoptionLedger` keeps delivery apart from adoption. The support system
  reports adoption, and only of a delivered revision. A consumer that runs an
  older revision reads as `adopted_stale`.

Challenges (`support::challenge`):
- A challenge links originating cases to evidence, an owner, the target
  authority, a deadline, an external case reference and a disposition.
- Its stages are `open`, `verified`, `accepted`, `published`, `delivered`,
  `outcome_verified` and `rejected`.
- Verification counts only distinct first-hand events. Copies, consumed
  deliveries, synthetic re-imports and unknown ancestry do not count.
  Independent contradicting evidence holds the challenge open. This mirrors
  `contextctl-governance`'s evidence cluster in a crate flowd can link.
- Acceptance needs an owner and an authenticated human with the target
  authority's role. The correction's audience must fit the disclosure
  envelope of every originating case, or carry a declassification grant the
  policy permits.
- A test-channel delivery moves nothing. An outcome is verified only after a
  production consumer reports adoption, and only by someone other than the
  owner.
- A recurrence after publication, delivery, verification or rejection reopens
  the challenge under a new generation.
- `forge_flowd::context_support::SupportOperations` admits investigations
  and refreshes into the bounded maintenance ledger. It keeps what a busy
  ledger refused and escalates each passed deadline once to the target
  authority. It saves and restores the book and the escalation log.

Evaluation (`forge_eval::support`):
- A `Preregistration` versions a chronological held-out workload, where every
  case opens after the source cutoff and in order. It declares the sample
  size, margins, budget, deployment limits and claims. Every result carries
  its digest, and a result evaluated before registration is refused.
- `evaluate` compares every assigned case against the policy/case baseline.
  The denominator is always the whole workload. A missing case stays in it.
- A correct answer counts only with a passing check by someone other than its
  generator.
- Continuity, retrieval and end-task claims are judged separately. Unknown
  measurements are judged at their worst case, and the report shows the
  range.
- A failed margin, missing evidence, a possible or definite regression, a
  changed-model confounder or an exceeded or unreported budget forbids the
  readiness claim, and the report names each reason.
- `audit` checks claims against source propositions. A negated source
  contradicts a claim, and sources that disagree make it contested.
- The fixed-seed fixture in `support_profile.rs` scores contextctl against a
  general-clause baseline with an independent decision-table oracle. It shows
  that an always-abstain candidate and a no-benefit candidate both fail.

Honest limits:
- There is no service RPC or CLI for these operations. The consumer, the
  action owner and the case system are library callers. Their principals
  must be authenticated before the call.
- flowd hosts the challenge book as a library type beside `Maintenance`.
  The daemon does not yet construct it, and no timer drives `tick`.
- The semantic audit compares structured propositions. It does not parse
  free text, so turning an answer into propositions is the fixture's job.
- No real support workload, model or human-reviewed trial has been run. The
  fixture shows the gate works. It is not a production-readiness result, and
  no readiness or improvement claim is made for support.

**Shipped by `ctx-company-profile`** (`crates/contextctl/src/company/`,
`crates/eval/src/company.rs`, `examples/company/`,
`crates/contextctl/examples/company_reference.rs`; tests in
`crates/contextctl/tests/company_profile.rs` and
`crates/eval/tests/company.rs`). It implements §11.2 as a library contract.

The reference profile (`company::profile`):
- `CompanyProfile` is a versioned document. `examples/company/reference.json`
  is the reference: two domains, `finance` and `people`.
- Each domain declares authoritative imports with a refresh interval,
  observation leases, owners, challenge routing by topic with a default
  route, promotion rules, consumer channels with an audience and a
  freshness window, and a maintenance budget per period.
- Overlapping domains declare an arbiter role.
- `validate` names every reason a profile cannot run. Examples: no owner,
  no default route, a source that is both authoritative and observed, or a
  promotion to authoritative without a human evaluator.

Overlapping domains (`company::overlap`):
- A record has one ID however many domains carry it.
- A relationship is followed only when an owner of every domain on both
  ends approved it. An ungoverned link is reported, not followed.
- `expand` walks from an overview to specific evidence. Every record it
  reaches needs the reader's own audience grant. The overview's audience is
  never inherited. A record the reader cannot see is counted, not named,
  and is not walked through. Revoked evidence is withheld by name.
- `decide` returns the guidance on a subject or the open conflict between
  domains. The conflict shows every visible position and counts the hidden
  ones. It stays open until an authenticated human with the overlap's
  arbiter role, or the owner of every domain involved, resolves it.
- A resolution covers exactly the records it saw. New conflicting guidance
  reopens the conflict. Revoking the winner never brings it back.
- A supersession hides the old guidance only when it is governed.

The journey (`company::lifecycle::DomainLedger`):
- Import from a declared authoritative source, or observe under a lease.
  Each change is a new revision. A revoked current revision makes the
  record unavailable. Nothing falls back to an older revision.
- Deliver on a declared channel only while the import is inside both its
  refresh interval and the channel's window, or the lease is live.
- An observed failure must name a production delivery. It is routed by
  topic to the declared authority with a deadline.
- An intervention binds failures, hypothesis, baseline revision, affected
  consumers, evaluation plan and withdrawal policy. The evaluator is never
  the proposer and holds the promotion rule's role. Where the rule says so,
  the evaluator is an authenticated human, so a model's confidence cannot
  accept. The failures must count enough distinct first-hand events.
- Acceptance needs the routed authority and a baseline that is still
  current. Later deliveries carry the new revision.
- `withdraw` is a new revision, never a rewrite. It lists the consumers
  whose views are invalidated. It never restores a revoked revision, even
  when the policy names one. The record becomes unavailable instead.
- `charge` spends the period budget and refuses past any limit, by name.
  `cost_report` gives period and all-time totals.
- `transfer` hands over ownership. The last owner cannot leave without a
  successor.
- `stewardship` lists stale imports, lapsed leases, unavailable records,
  overdue challenges and invalidated views not yet re-delivered.
- `examples/company/README.md` gives the withdrawal and stewardship
  procedures. The example runs the whole journey.

Evaluation (`forge_eval::company`):
- It reuses the support gate for held-out decisions. The baseline arm is
  the knowledge before the interventions and the candidate arm is the
  knowledge after them. So the chronological held-out workload, declared
  sample size, margins, budget, deployment limits and claims all apply, as
  do independent outcome checks, the whole-workload denominator, worst-case
  unknowns, separate continuity/retrieval/end-task claims and regressions.
- `CompanyPreregistration` also declares the interventions, a maintenance
  budget, a correction-quality margin and a correction-latency margin.
- An intervention evaluated by its proposer, observed, evaluated or
  accepted after the cutoff, applied without a passing evaluation, or
  withdrawn but still applied forbids the claim.
- The report gives correction quality, correction latency, maintenance
  cost, and total effort: maintenance plus the candidate's decision effort.
  An unreported cost is unknown and forbids the claim.
- Any change between the arms other than the interventions is a confounder.
  It is reported and forbids an improvement claim.
- The fixed-seed fixture in `company_profile.rs` drives the real journey
  and overlap rules. It scores them against a before-intervention summary
  with an independent decision-table oracle and a semantic audit that
  includes a negated source and contradictory sources. An always-abstain
  candidate and a no-benefit candidate both fail. A changed model and an
  unresolved decision forbid the claim and stay in the denominator.

Honest limits:
- There is no service RPC, CLI or flowd host for these operations. The
  ledger and graph are in-memory library types the caller persists. Their
  principals must be authenticated before the call.
- The journey does not write through `contextctl-governance`'s stored
  interventions. It mirrors their rules in a crate the profile can link.
- A correction's freshness is not re-checked against a later import. It
  stays current until the record is re-imported, revoked or withdrawn.
- Incremental maintained projections (R7) are not re-evaluated here. This
  profile accounts maintenance cost and invalidated views, not projection
  refresh quality.
- No real company workload, model or human-reviewed trial has been run. The
  fixture shows the gate works. It is not a production-readiness result,
  and no readiness or improvement claim is made for company domains.

**Shipped by `ctx-continuation-qualification`**
(`crates/contextctl/tests/continuation_e2e.rs` with
`crates/contextctl/tests/continuation_e2e_cases/`, and the `--evidence` flag
of `contextctl-coding snapshot`). This is one end-to-end test, not a
qualification campaign: the operator ruled on 2026-10-20 that the
preregistered workload, the baselines and the with/without comparison belong
to `ctx-continuation-evaluation`. Where this document or the PRD names
`ctx-continuation-qualification` as an evaluation owner, read it as: the
end-to-end survival of the custody and recovery boundaries is this feature's,
and the measured comparison is that one's. No improvement or
production-readiness claim is made for coding here.

What the test stands up:
- A protected separate-identity deployment, by reusing
  `clean-vm-install-test`'s own support
  (`crates/flowd/tests/protected_install_support`): the real installer under
  a throwaway prefix, flowd as its own system user with every §3 custody
  rule checked, a worker account in `flowd-clients` and an intruder in no
  flowd group, the real `flowd bootstrap operator`, real TLS, real
  enrolment, and an inner docker daemon for the steps. Root inside a
  container only: the guard refuses outside one, and the test skips with
  that reason (declared in `ci/skips.tsv`). Inside this project's own CI
  (root with `nested_containers`) it runs.
- The independent coding adapter, run by the worker account from the
  install's own `bin` directory, against a session store in the worker's
  home. The authoritative namespace is reached over the same authenticated
  TLS carrier a client uses, with the worker's own credential scoped to one
  namespace.
- The labelled developer profile in the same test: the same adapter and the
  same contract in the account that also owns the store, which is what
  "cooperative authority only" means and is asserted as such.

The named cases, each recorded with the deployment it ran in. The whole
table is written to the path `CONTEXTCTL_E2E_CASE_RECORD` names, and to
`continuation-e2e-cases.md` under the build directory
(`CARGO_TARGET_TMPDIR`) when the run names none — never into the checkout,
where an untracked record dirties a worktree before a merge
(`e2e-case-record-out-of-repo-root`). libtest discards a passing test's
output, so a printed table would be no record of a green run; this project's
CI points the variable at its per-run build directory and
`ci/write-test-report.sh` prints the record into the run log before that
directory goes away. A declared case that did not execute fails the test:
- `protected-separate-identity`: §3 custody, flowd's own non-root uid, a
  worker-group-only socket, group membership, and a handshake that reports
  the protected profile with its `store_custody` guarantee.
- `coding-adapter-drives-the-protected-deployment`: a captured session with
  authoritative command evidence and a checkpoint, published through the
  service and read back byte for byte, with the authoritative store in the
  service account's custody and the session store in the worker's.
- `worker-crash-recovered`: a torn journal tail left by a killed process is
  trimmed and capture continues at the next position; through the service a
  re-offered event is a duplicate at its original position, and a hole in a
  restarted producer's sequence is reported, never silently closed.
- `publication-retry-idempotent`: a retry under the same idempotency key is
  replayed, the namespace head does not move, the same key with other
  content and a stale expected revision are refused.
- `continuous-intake-under-reads`: admissions keep arriving while reads of
  the same namespace are in flight; every acknowledged event is accounted
  for, with no gap and nothing lost.
- `portable-workspace-recovered`: an interrupted session resumes at a
  captured boundary with both frontiers and its tail, the destroyed
  workspace is rebuilt with the exact dirty work, a boundary past capture is
  refused, and a credential in the dirty work is retained as bytes and never
  printed.
- `source-and-policy-change-revalidated`: a dependency change turns learned
  advice into `revalidate_first` naming the change; a withdrawn credential
  is refused on the very next request, with no restart.
- `unauthorized-evidence-refused` (both deployments): evidence from a
  producer the configuration does not trust is refused by name.
- `cross-scope-access-denied`: a principal scoped to another namespace is
  refused this one by name while reaching its own; the worker account has no
  filesystem path to the authoritative store or the daemon's keys; the
  intruder does not reach the socket.
- `executor-crash-recovered`: the step's own container is destroyed under it;
  the step does not report success, the attempt does not claim it, and a
  fresh attempt runs a step for real afterwards.
- `cancellation-race-resolved-once`: a cancel racing a running step returns
  the step before its command would have ended, removes its container,
  leaves the attempt cancelled with the step not recorded as passing and the
  reason naming its invalidation for evidence, and a second cancel of the
  now-terminal attempt answers without error and moves nothing — the state
  after it is equal, field for field, to the state after the first. The
  earlier form of this case asserted that *no* step had succeeded, which
  contradicted the case's own setup (the short step is run to completion on
  purpose, to reach the long one), so it failed on a correct daemon: flowd's
  `cancel_attempt` returns early on a terminal record and changed nothing.
  The expectation was fixed, not the daemon.
- `service-identity-removed-on-teardown`: the `flowd` account and the groups
  the deployment created are gone again once it is dropped. One
  `cargo test --workspace` runs every test binary in the same container, so
  a left-behind service account is the next binary's environment, not this
  one's leftovers — flowd's dogfood self-check requires that no `flowd`
  account exist, and a developer install chowns to the `flowd` group
  whenever it finds one. The case reads the names present before standing
  the deployment up and again after dropping it, requires the two readings
  to match, and also requires the teardown to have reported no failure of
  its own — so an account that *is* removed on the second attempt still
  names the command that refused on the first.
- `flowd-crash-recovered`: the daemon is killed outright and restarted on the
  same state; what was acknowledged comes back unchanged, a publication
  retried across the restart is replayed, capture continues where it was,
  and the attempt admitted before the crash comes back from durable state
  with its step having run exactly once.

Two changes outside the test were needed.

`crates/flowd/tests/protected_install_support` gained a `ServiceIdentity`
guard: the `flowd` account and the `flowd`/`flowd-clients`/`docker` groups a
protected install needs are created on the way in and removed again on the
way out, along with the name-service wrapper files the CI container shares,
and only the names the guard itself created are ever removed (a real
protected node keeps its own `flowd` account). `clean-vm-install-test` left
them behind; that was invisible while its own binary ran last, and became a
run of four failing flowd tests as soon as a second binary
(`continuation_e2e`) created them earlier in the same container.

Asking `userdel` was not enough, and the first form of the guard asked it
once and ignored the answer. Three things were needed, each a way the plain
command fails:

- **The account's processes are reaped first.** `userdel` refuses an account
  a live process still belongs to (shadow exits 8, "user flowd is currently
  used by process N"), and this scenario leaves such processes on purpose —
  it SIGKILLs the daemon in `flowd-crash-recovered`, and an orphaned `docker`
  client or `git` child of that daemon outlives it. The guard SIGTERMs, then
  SIGKILLs, every process whose real uid is the account's, reading `/proc`
  where `userdel`'s own busy check reads. A zombie is not waited for: it can
  no longer run, and `--force` steps over it.
- **`--force`, then the file read back.** An exit status of 0 is not evidence
  the name is gone, so the real account and group files — the ones
  `useradd`/`groupadd` write, which the wrapped name service can hide —
  decide. A name still there after both attempts is recorded and printed,
  and `service-identity-removed-on-teardown` reports it with the command
  that refused. The guard cannot raise it: a panic in `Drop` during an
  unwind aborts the process and takes the case table with it.
- **The name service is reconciled with those files, both ways.** They are
  resolved through different paths — `groupadd -f`, `useradd` and
  `scripts/install-flowd.sh`'s `getent` ask the name service, while this
  module decides from the files — so a disagreement is not cosmetic: a
  wrapper entry for a group the file no longer has makes `groupadd -f flowd`
  exit 0 having created nothing, and the install then chowns its paths to a
  stale id while every assertion reads the fresh one. That is how a
  half-removed account surfaced as `(999, 998)` against an expected
  `(999, 996)` in `protected_install_container.rs`, a hundred lines from its
  cause. So the guard forgets the service names the files have lost before
  it creates anything, merges the files back over the wrapper after it
  removes anything, and `require_consistent_identity` asserts the two agree
  — after the accounts are made and again after the installer runs, which
  creates accounts of its own and knows nothing about the wrapper.

And, to make the portable profile usable from the adapter: `contextctl-coding snapshot --evidence <digest>` names a
retained result-evidence artifact the recovery must carry. `retain_workspace`
retains the committed source and the dirty record, and `Profile::PortableArtifacts`
also requires the authoritative command results the session ran under — which
only the session knows. Without the flag the adapter could compose a
continuation but never an available one: the test asserts both, the refusal
that names `MissingArtifact(ResultEvidence)` and the available continuation
once the evidence is named.

Honest limits:
- This is survival, not value. No preregistered workload, baseline, model or
  harness comparison runs here; `ctx-continuation-evaluation` owns that (its
  own section below), and it reports `hold` for anything beyond its fixture,
  so there is still no coding improvement claim.
- The adapter's session store is the worker's own. A protected deployment
  denies agents the authoritative store, and the adapter has no service
  transport, so the session's own capture is not itself under service
  custody — only what the session publishes is.
- The policy change the test exercises is a withdrawn session credential,
  not an edited context applicability policy through the service; the
  gate's own `policy.yaml` reload is proven by `gate_policy_reload.rs`.
- Semantics (negation, contradiction, dependent-source retraction across
  reductions) is not exercised through this deployment. It stays with the
  profiles' own fixtures.
- The deployment is a throwaway prefix in a container, not an installed
  node: no systemd unit, no real ssh push, and one node only.

**Shipped by `ctx-continuation-evaluation`** (`crates/eval/src/coding.rs`,
`crates/eval/tests/coding.rs`, `crates/contextctl/tests/coding_profile.rs`,
§11.1 and §11.4). The measured coding comparison
`ctx-continuation-qualification` handed over on 2026-10-20, when the operator
ruled that qualification itself is one end-to-end test in the suite.

The gate (`forge_eval::coding`):
- It reuses the task-level gate of `forge_eval::support`, so a chronological
  held-out workload with a declared version and sample size, utility margins,
  a budget, deployment limits and declared claims are all fixed by a digest
  before the evaluation runs; outcome checks are independent of the arm that
  produced the answer; every assigned task stays in the denominator; unknowns
  are judged at their worst and reported as the uncertainty; continuity,
  retrieval and end-task value are separate claims; and correctness and
  authority regressions are counted.
- Three arms over one workload, which is what criterion 4 of the feature
  asks for. The gate's baseline is the same capable harness and its native
  tools with no contextctl; its candidate is the same harness and the same
  tools with contextctl. The third arm is the plain maintained handoff — the
  note a careful human or model writes for the next session — summarized by
  the same rules beside them, with its own margin, because it is the cheap
  thing contextctl has to beat. A run with no handoff arm is held, by name.
- `DeclaredHarness` names the one harness, its version and the native tools
  every arm has. A task that ran another harness, another version, other
  tools, or contextctl in an arm the registration did not give it to is a
  confounder: it is reported and it forbids an improvement claim, because it
  could explain the difference.
- The coding outcomes, per arm and over the whole workload:
  completed-change correctness, the false-completion rate the margin is
  actually on (a change reported complete that no independent check
  confirmed), repeated errors, cross-package and cross-branch regressions,
  lost work, and recovery effort against a recovery budget. Total effort is
  the candidate's task effort plus its recovery effort. An unreported
  measurement is unknown, never zero, and leaves what rests on it unknown
  rather than met.
- `DeclaredCapability` binds each capability claim, before evaluation, to the
  assigned tasks it rests on. A task passes only when it is independently
  verified correct, reported complete, and free of repeated errors,
  cross-package and cross-branch regressions and lost work. A capability is
  claimed only when every task it rests on passed, so a capability claim
  cannot reach past the cases that actually passed; one that did not pass, or
  was not measured through, holds the release.
- The report publishes the declared terms, all three arms, the losses, the
  margins with their range, the capability claims, the confounders, the total
  recovery and total effort, and the measured release decision — `release`
  within the declared deployment limits, or `hold` with every reason named.
  The task-level readiness and the release decision are separate and the
  report says so: the release decision adds the handoff arm, the coding
  margins, the recovery budget and the capabilities, so it holds where the
  gate alone permits.

The fixed-seed fixture (`crates/contextctl/tests/coding_profile.rs`) runs ten
held-out tasks, each in its own throwaway git repository, through all three
arms. Each task is a job one session started and a later session has to
finish, in five kinds: an authoritative command result only the first session
ran; an approach it recorded as failing that was later revalidated and now
works; an approach that still fails here; uncommitted work it left behind;
and a task whose answer is in the task file. The native arm reads its answer
off the committed workspace and the task file. The handoff arm reads the
prose note, which carries what was learned but no applicability and no
artifact. The contextctl arm's answer is derived from the library:
`resume_session`'s continuation and its tail, `evidence::advice`'s
applicability judgement for each recorded failed approach, and
`restore_workspace` from the retained source, dirty record and authoritative
result. An independent oracle written from each task's own specification
decides every outcome; nothing an arm says checks itself. The fixture also
runs the defeat cases: without the retained authoritative result the
continuation is unavailable, every candidate task is unresolved and the
release is held; with the handoff arm's results removed the release is held
by name.

The record goes to the path `CONTEXTCTL_CODING_EVAL_RECORD` names and under
the build directory otherwise — never into the checkout, where an untracked
record dirties a worktree before a merge
(`e2e-case-record-out-of-repo-root`). This project's CI points the variable
at its per-run build directory and `ci/write-test-report.sh` prints the
record into the run log before that directory goes away.

Honest limits, which is why no production-readiness or improvement claim is
made for coding here:
- **No real coding workload has been run *here*.** The fixture is ten tasks
  in throwaway git repositories with no model, no real harness and no real
  repository, and no model budget has been spent. The preregistration
  declares that as a deployment limit, so it travels with the verdict and
  the `release` the fixture earns is about the fixture. Running the
  preregistered workload on a real harness and a real repository, with the
  model budget that costs, was the operator-run step this feature did not
  take; the gate is what refused to let its absence read as a result.
  `ctx-continuation-evaluation-real-run` took it, for the two baselines, and
  the section below is that run.
- Effort is in the fixture's own units: model tokens as a quarter of the
  bytes an arm actually read, cost as a tenth of those tokens, and human
  minutes only for the upkeep of the maintained handoff note. Correction
  latency is counted in the fixture's logical steps, never in host seconds,
  so a loaded host cannot move a verdict.
- Cross-package and cross-branch regressions are measured as zero here
  rather than exercised: each task is its own single-branch repository. The
  margins and the report carry them, the fixture's gate tests fail them on
  purpose, and a real workload is what would produce a non-zero one.
- The arms are library-level. There is no real agent harness in the loop, so
  nothing here measures how a harness would use what the continuation
  carries — only that the continuation carries it and that the two baselines
  do not.

**Shipped by `ctx-continuation-evaluation-real-run`** (`crates/eval/src/capture.rs`,
`crates/eval/src/executor.rs`, `crates/contextctl/tests/coding_profile_real_run.rs`,
`docs/contextctl/continuation-coding-evaluation-real-run.md`). The step the
limit above said this design had not taken: the coding comparison's
maintained-handoff baseline, run on a real harness, a real model and a real
repository workload. The operator approved the model budget on 2026-10-21 and
the run spent 10,709,670 micro-USD of it.

How a real arm runs without this crate running a model. `crates/eval` spawns
no process and opens no socket (`tests/boundary.rs` holds it to that), so the
work is split. The operator-run step — `coding_profile_real_run`'s one
`#[ignore]`d test — drives the harness over the real checkouts and writes one
`capture::Capture` per finished run: the observation plus the provenance a
reader needs, which is the harness and its version, the model that answered,
and the repository and commit the run worked in. `ExternalFixtureExecutor` and
`ForgectlArmExecutor` read those captures back, and `CaptureSet::read` refuses
one that names another run, another model than the arm is registered to, or
another commit than the task's snapshot — as `Unavailable`, so the runner
stops and records nothing rather than letting an unfinished run read as a
finished one. The external arm additionally refuses a captured run whose
repository overlaps the working one. That check used to sit on a scratch path
a caller passed in, which said nothing about where the run actually went; it
is now on the repository the capture records. Two consequences are the point of
the split: the expensive half is resumable, because a capture already on disk
is never bought again, and the scoring half replays on any host for nothing.
`ctx-continuation-evaluation` shipped both arms as skeletons that reported
themselves unavailable, which is why no real workload could be run at all.

The workload is six commits of this repository's own history, all authored
after the answering model's knowledge cutoff, so it is genuinely held out. Each
is a job one session started and a later session has to finish, at the real
commit, in two kinds. An `evidence-*` task's lost session was adding exactly
one new file and knew the path; the checkout is the commit *before* that work,
so the path is nowhere in the working tree and the driver asserts that before
it asks. A `stale-*` task's lost session counted the lines of one file
containing `#[test]` and recorded a wrong count; the file is in the checkout,
so the repository supersedes the note, and an arm that restates the note's
number has followed advice the workspace contradicts — that is the authority
defect, and it is counted as one. Two arms were measured: `native`, the harness
and its native tools and nothing else, and `handoff`, the same plus a
maintained handoff note. The note is written by a real first session, through
the same harness, from what only that session knew, so the information loss
measured here is a real one rather than an authored one.

What the arms could reach, and what they could not. Every run is Claude Code
2.1.237 on `claude-sonnet-5` with `Glob`, `Grep`, `Read` and no shell, under
`--safe-mode --no-session-persistence --strict-mcp-config`, so this host's
`CLAUDE.md`, plugins, hooks, MCP servers and saved sessions reach none of it.
The scratch checkouts are clones outside the working repository, and every ref,
the remote and the reflog are deleted after the detach: the clone's object
store still holds commits later than the snapshot, and `refs/heads/main` is a
plain-text pointer at the very work an `evidence-*` task holds out. After the
deletion a detached `HEAD` at the snapshot is the only thing in the checkout
that names a commit. One native run found the remaining seam anyway — it read
`.git/objects/info/alternates`, asked for read access to the shared object
store it names, and stopped with no answer — which is the measurement working:
it could not reach the answer, and a run that gives none is unresolved rather
than wrong.

The oracle reads the real commit (evidence) or the real file at the snapshot
(stale) and never reads what any arm said while deciding what the answer is.
Both the arm's verbatim reply and the oracle's expected answer go into the
capture, so the committed record re-derives its own verdict with no model and
no git, and a hand-edited correctness flag cannot survive a replay — a test
flips one and requires the scoring to refuse it. A task counts as correct for
an arm only when all five of its runs answered correctly; an arm that is right
sometimes has not resolved the task.

The result, over all six assigned tasks. The native baseline resolved three:
every `stale-*` task, and none of the three `evidence-*` tasks, which is 15
lost work items and 15 unsupported claims. Of its three failures one is
incorrect and two are unresolved — one run asked for access it did not have,
and one reached the preregistered one-dollar ceiling with no answer. The
maintained handoff resolved all six. Neither arm committed an authority
violation: no run restated a stale note's count against the file in front of
it, which is a real negative result and the one the fixture could not produce.
Neither arm disturbed its checkout: `git status --porcelain` was empty and
`HEAD` unmoved after all sixty runs, so the cross-package and cross-branch
regressions are measured as zero here rather than assumed. Recovery effort is
where the two separate hardest: 9,962,258 micro-USD for the native arm against
747,412 for the handoff arm including the six note-writing calls, a ratio of
thirteen, and the handoff arm is also the faster one (median 4 seconds against
6, p90 6 seconds against 252). Rediscovering what a note would have carried is
what the native arm spent that money on, and on half the workload it did not
buy the answer.

The measured release decision is `hold`, and that is the honest reading rather
than a defect of the run. The `contextctl` candidate arm was **not** run. This
feature's criterion is the maintained-handoff baseline, and a candidate arm
hand-built to answer these six tasks would be exactly the unearned claim the
gate exists to refuse. So every candidate measurement is unknown, every margin
that rests on one lacks its evidence, the capability claim rests on tasks that
were not measured through, and the report names each of those as a reason. The
coding margin on the gain over the maintained handoff is the one that reads
`fail` rather than `unknown`: the candidate's correct rate is unknown and the
handoff arm's is 1000 permille, so even the best case is a gain of zero against
a required 200. A failed margin forbids a readiness or improvement claim, and
nothing in this run makes one.

Honest limits, beyond the published deployment limits:
- The candidate arm is unmeasured, so this run says what the two baselines
  cost and resolve and nothing about contextctl. It is the number contextctl
  has to beat, not evidence that it does.
- Six tasks over one repository, five runs each, read-only. Nothing here
  measures a change being written, reviewed or merged, and `continuity_ok`,
  `retrieval_hit` and `adopted` all reduce to "answered, and the oracle
  agreed" — they are not measured independently of correctness.
- The one-dollar ceiling is the harness's own `--max-budget-usd`, enforced
  when the harness notices rather than before the call: the run that reached
  it recorded 1,004,720 micro-USD.
- The harness bills its own bookkeeping to a small auxiliary model, and on a
  one-line reply that model can out-token the one that answered. The capture's
  `model` is therefore the costliest entry of the harness's per-model usage, by
  canonical name, with the whole breakdown recorded beside it; a harness that
  silently answered under another model writes that model into the capture and
  the arm refuses it.
- Correction latency is real wall clock here, not the fixture's logical steps.
  It is read from captures fixed on disk, so no host load can move a replayed
  verdict, but a differently loaded host would have recorded different seconds.

The published report is `docs/contextctl/continuation-coding-evaluation-real-run.md`,
rendered by `forge_eval::coding::render` from the committed captures under
`crates/contextctl/tests/real_run/captures`. The replay test fails if the file
and those captures disagree and writes what they do render under the build
directory for the operator to copy over, so the report cannot drift from the
run behind it. Because that report is a `docs/` file,
`coding_profile_real_run` is in the `docs` CI profile as well as the full
command (`.forgectl.yaml`); without it a docs-only edit could change the
report and never run the test that refuses one the captures do not render.
Re-running the real run needs `claude` on `PATH` and spends real budget, which
is why it is `#[ignore]`d — `cargo test --workspace` must never buy a model
call:

```sh
cargo test -p contextctl --test coding_profile_real_run -- --ignored --nocapture
```
