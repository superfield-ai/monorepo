# contextctl product requirements

**Status:** proposal, 2026-10-06; amended 2026-10-09 (`ctx-contract-alignment`,
see §17 and the matching [flowd transport amendment](../flowd-transports.md#2026-10-09-amendment-bounded-namespaced-context-operations)).
This document owns the proposed product scope for contextctl. Requirements below describe target behavior unless explicitly
identified as implemented. Delivery stages are proposals; the forgectl plan
remains the source of truth for scheduled work and completion.

The proposed [architecture](../contextctl/architecture.md) defines component ownership, storage
and publication, flowd-managed operations, recovery, and application profiles. It
also records proposed clarifications arising from the adversarial reviews; its
mechanisms are not evidence of implemented behavior.

## 1. Product definition

contextctl provides durable, governed context for humans and agents. It is a
fundamental information tool across levels of detail and breadth: one event,
a long-running task, a policy domain, or an organization can use the same
record, revision, relationship, projection, policy, and channel contracts. Users
define knowledge domains, the authority and relationships of their information,
the rules for changing it, and channels through which consumers obtain useful,
bounded views. Context survives individual processes, workflow steps, model
changes, and context-window limits.

A channel is a stable address for context about a domain and purpose. Its
contents can evolve while each published revision remains identifiable and
reproducible. An agent can start from a channel, inspect supporting evidence,
contribute observations, and leave a continuation checkpoint for its successor.
This works with an interactive agent, a custom runner, or workctl.

Contextctl is a peer of workctl and depends on flowd for durable workflow
management, service custody, and the protected authority boundary. Workctl can
prepare context for a session, capture its logs and observations for later
compaction, let agents in workflow steps read channels, and submit their updates.
Contextctl does not require a
workctl flow to define or serve a channel. Flowd does not decide what information
is relevant or canonical; contextctl owns those rules and defines bounded
context operations for flowd to manage. The current assembler is a narrower
local utility, described in section 13; this dependency describes the proposed
durable context system.

At organization scale, the same primitives support a maintained knowledge
base: accumulated evidence, explicit policies, accepted knowledge, and derived
explanations connected through user-defined relationships. “Company operating
system” or “company brain” describes a possible application, not a separate
product tier. The product promise is
durable information, governed change, and traceable context delivery; semantic
correctness and increasing intelligence must be demonstrated through outcomes.

The core is unopinionated about organizational structure, model vendor, workflow
engine, and domain taxonomy. Users supply schemas, policies, selectors, and
transformations through versioned interfaces. Reference configurations make the
system usable without turning one organization's hierarchy into a built-in rule.

## 2. Problem and intended users

Agent sessions routinely contain useful state that outlives their processes:
decisions, attempted solutions, relevant evidence, unresolved questions, and
operations whose outcomes are not yet known. A transcript preserves a sequence
of messages, but it can be too large to read and can mix superseded conclusions
with current facts. An informal handoff can discard the distinction.

The same problem exists across teams and domains. A policy change may invalidate
several working assumptions and summaries. New observations may justify changing
canonical guidance. Without explicit relationships and update rules, each agent
constructs a different picture and derived documents quietly become stale.

Primary users are:

- **Agent operators** who need interrupted work to resume with known losses and
  evidence of what was carried forward.
- **Workflow authors** who need steps and vendors to exchange durable context
  without depending on private session formats.
- **Knowledge stewards** who define sources, authority, retention, and promotion
  rules for a domain.
- **Domain operators**, such as customer service policy owners, who need agents
  to deliver approved guidance and route recurring factual errors into a
  controlled correction process.
- **Agent and application developers** who need a stable read/write contract
  that can be used independently of the ctl suite.

Initial adoption is justified when interruptions, repeated rediscovery, or stale
shared knowledge have measurable costs. A single short task with adequate files
and a handoff may not benefit enough to justify another system.

## 3. Outcomes and bounded claims

| Desired outcome | Product commitment | Limit that must remain visible |
|---|---|---|
| Resume useful work after process death | Preserve acknowledged observations and checkpoints; expose capture coverage and unresolved operations | Unrecorded work and private model state cannot be recovered |
| Supply current compressed context | Publish projections tied to source revisions, with freshness and update progress | Current means current relative to observed inputs; external changes can be unknown |
| Preserve relevant information within a budget | Pin required material, summarize selected evidence, retain retrieval paths, report omissions | Lossless semantic compression into arbitrary budgets is impossible |
| Support any agent | Offer a documented protocol, CLI, and portable artifacts without requiring workctl; flowd hosts the durable authority boundary | A consumer must explicitly integrate reads and writes; automatic transcript capture needs adapters and a reachable flowd deployment |
| Govern knowledge authority | Enforce authorized publication, promotion, and policy changes at the storage boundary | Labels alone cannot prevent a model from following malicious text |
| Explain decisions and summaries | Preserve sources, producer identity, versions, and transformation lineage | A citation proves traceability, not that the cited source supports the claim |
| Continuously maintain knowledge | Have flowd manage bounded, observable context workflows whose results contextctl validates and publishes | More summarization is not proof of better knowledge; bad transformations can amplify errors |

## 4. Primary journeys

### 4.1 Interrupted worker

A worker on a feature reads a continuation channel and records its consumed
revision. During work it publishes observations, artifact references, decisions,
and periodic checkpoints. The process dies without a final handoff.

The next process reads the latest accepted checkpoint plus the captured tail
after it. It learns the objective, relevant constraints, verified progress,
uncertainties, and next actions. It reconciles pending operations with their
owning systems before repeating effects. The response identifies the last
captured session sequence and any known gaps. Contextctl does not turn a missing
result into success or claim to recover actions never recorded.

### 4.2 Workflow and vendor handoff

A research step publishes findings with evidence and unresolved questions. An
implementation step consumes a projection suited to implementation; a checking
step consumes the acceptance requirements and resulting evidence. Each step
records its actual input revision. A vendor change uses the same public records
and artifacts rather than assuming sessions or hidden reasoning are portable.

Workflow execution, feature completion, and operation status remain owned by the
systems that perform them. A narrative checkpoint cannot override those facts.

For a workctl flow, the runner may resolve and pin a context channel before
starting a session, render the selected projection into that session, and capture
supported logs, tool outcomes, and observations as the session proceeds. A later
step may start from that captured state, request more evidence directly from
contextctl, or submit a proposed update. Capture acknowledgement and compaction
publication are separate events. The workctl step records the context revision
actually delivered; contextctl cannot assume the model read or obeyed it.

### 4.3 Long-running session

A session periodically persists new material. A configured threshold of elapsed
time, captured volume, or context usage requests a new continuation projection.
The consumer adopts a new projection at an explicit boundary, retaining recent
unprocessed material. Older evidence stays retrievable under the retention policy.

Compression must preserve outstanding questions, contradictory evidence,
negative results, and uncertain effects. Periodic regeneration from retained
sources limits drift from repeatedly summarizing summaries. A bounded prompt
does not imply bounded storage: retention is a separate policy.

### 4.4 Policy update and knowledge promotion

A human publishes a new policy revision. Contextctl identifies declared dependent
records and projections, marks them stale, and issues reconciliation requests.
Agents can suggest changes; publication obeys each target's rules.

Conversely, several workers collect observations that challenge canonical
guidance. A rule requests a synthesis and a promotion proposal. Authorized
reviewers or configured automatic checks accept, reject, or revise it. The
accepted record preserves the observations and decision that justified it.
The system does not infer truth from repetition or number of model outputs.

### 4.5 Customer service policy and factual correction

A customer service bot answers a customer question using a channel for the
relevant product and audience. The channel combines permitted product facts with
a projection distilled from carefully maintained policy: what the bot may say,
what it must disclose, and when it must hand off. The bot receives the policy
revision and evidence references actually used. A flowd-managed retrieval may
search, resolve applicable rules, assemble a bounded answer context, and return
unavailable when required policy or facts cannot be verified as current. A
generated explanation cannot override a protected policy rule.

Across conversations, bots encounter the same apparent factual error, such as
an obsolete eligibility condition or product limit. Each allowed observation
records the claim, source of the discrepancy, time, affected product, and
customer-data handling restrictions. A flowd-managed bottom-up challenge groups
the reports, checks independent operational or human evidence, and identifies
which reference, canonical record, or policy revision would need correction.
Repeated reports trigger investigation; they do not by themselves prove the
correct value or authorize a change. Contextctl publishes a proposal to the
appropriate authority class. Once accepted, the corrected revision invalidates
dependent bot projections, and flowd manages their top-down refresh. Until then,
the bot sees a labeled conflict, an approved fallback, or a handoff path under
the channel's policy, rather than silently treating the proposed fact as true.

This journey works whether the service bot is invoked by workctl or another
harness. Workctl can sequence customer service steps; flowd manages the context
retrieval, challenge, and refresh operations; contextctl governs what is stored,
promoted, and delivered.

## 5. Core model

| Primitive | Required meaning |
|---|---|
| Domain | A named scope such as a feature, policy, customer, or product; domains may overlap |
| Record | A stable identity with versioned content, type, provenance, lifecycle, and access rules |
| Source material | An immutable captured input or pinned external reference; curation and annotations are separate records |
| Revision | An immutable published version, carrying content digest, parents, author, and publication sequence |
| Relationship | A typed link such as supports, contradicts, derives-from, governed-by, or supersedes; semantics are declared |
| Policy | Versioned rules for allowed changes, required evidence, access, retention, and publication |
| Proposal | A candidate change with its base revisions, evidence, and required authorization |
| Projection template | A versioned definition of a generated artifact: sections, fixed content, input bindings, update permissions, and validation |
| Projection | A generated artifact derived from identified inputs, optionally using a template; it may be ephemeral, saved, or maintained through new revisions |
| Channel | A stable address and selection definition that resolves to an authorized published projection or explicit unavailable state |
| Event | A durable notification of an accepted change or state transition, with identity and replay position |
| Work request | A durable request for an external transformation, with inputs, output contract, limits, and publication preconditions |

Records can contain text or refer to artifacts. References distinguish retained
content from external content that may become unavailable. Time fields distinguish
when something happened, when it was observed, and when it was recorded; a timestamp
alone is not a concurrency mechanism or proof of causal order.

User-defined schemas describe entity types, required fields, and relationship
types. The initial ontology capability is explicit structure and validation.
General logical inference, automatic ontology discovery, and arbitrary semantic
equivalence are later research questions, not prerequisites for useful channels.

### 5.1 Source material and synthetic projections

Source material and projections have distinct native lifecycles. Captured source
content is read-only: a changed upstream document produces a new source revision.
Corrections, annotations, and curation reference the original rather than rewriting
it. An external reference alone does not guarantee retained bytes; its digest and
availability must be explicit. Deletion still follows the retention exceptions
in section 7.

Projections are generative artifacts: a continuation summary, a policy brief, a
maintained feature dossier, or a structured manifest. A projection can be a full
document; channel delivery may select or compress it for a consumer's budget.
The storage model distinguishes:

| Lifecycle | Behavior |
|---|---|
| Ephemeral | Generated for a request or cached temporarily; expiry is explicit and permanent replay is not promised |
| Saved, pinned revision | Retained by policy at an exact revision; automatic refresh cannot replace that revision |
| Saved, maintained projection | Stable identity and definition; accepted refreshes advance its head while published revisions remain immutable |

Pinning an artifact revision freezes its content. Saving or pinning a projection
definition keeps that view available while allowing configured sections to change.
The interface must name which object is pinned. Retention pinning is a separate
setting; it does not waive authorized deletion.

Source/projection kind is distinct from authority class. A generated document
can become canonical only through the configured promotion process, retaining its
synthetic provenance. A projection can feed another projection, but derivation
must remain traceable to retained sources or explicitly unavailable evidence.

### 5.2 Templates and controlled updates

A projection template defines stable section identities, structure, required
fields, input selectors, and per-section update rules. Sections can hold literal
fixed content, exact references to authoritative records, curated text, or generated
content. Fixed and curated sections have named editors; a generator receives
permission only for its declared generated sections. Structural boundaries are
validated as fields or section IDs, not inferred from prose delimiters alone.

For example, a feature dossier template can include human-maintained acceptance
requirements, source-linked implementation state, generated findings, and generated
next actions. Refreshing findings cannot rewrite the requirements. A manifest can
use the same pattern with fixed schema fields and computed entries.

Each section records its inputs and transformation where applicable. Changing an
input invalidates the affected sections and declared dependents. A refresh submits
section updates against the template version and expected projection revision;
validation checks permissions, required fields, references, and whole-document
invariants before atomically publishing a new projection revision. Concurrent
curator edits cause a conflict rather than being overwritten by generated text.
Required stale sections prevent a channel from claiming that the whole artifact
is current; optional stale sections remain labeled under the channel's policy.

Changing a template is a governed revision with explicit migration or regeneration
of its instances. Template policy changes cannot be bypassed by pinning an older
template version. Custom templates are portable data with versioned schemas; no
particular company document structure is built into the engine.

## 6. Configurable information hierarchies

The following is an example configuration, not a fixed taxonomy:

| Class | Content changes | Curation and publication |
|---|---|---|
| Human-controlled foundations | New revisions require an authenticated, authorized human action | Agents may submit proposals; they cannot change this requirement |
| Reference information | Imported source revisions preserve their original content | Authorized curators may select, annotate, link, and supersede references |
| Canonical content | Authorized contributors propose changes against a named base | Configured evidence and approval rules govern acceptance |
| Synthetic content | Approved transformations may generate new revisions | Publication requires valid inputs, lineage, and target policy checks |

“Immutable except by a human” means agents cannot replace the accepted revision;
authorized human changes create history. A user-supplied `human: true` flag is
not authentication. Policy administration uses separately granted authority.

Authority, derivation, containment, and confidentiality are separate dimensions.
A summary can derive from several domains while remaining synthetic. A hierarchy
does not have to be a single numbered ladder. Domain membership does not grant
access, and promoting content does not automatically broaden its audience.

Users configure edit, curate, propose, accept, publish, and administer rights;
allowed transitions; and evidence requirements. Policy changes are versioned
and invalidate affected publication decisions where applicable. Conflicting
mandatory policies yield a named conflict unless explicit resolution rules
exist. The service never invents a precedence order from prose.

Every authoritative write must pass the enforcing boundary. A local store fully
writable by its agents offers cooperative rules only. Claims of protected human
authority require storage custody and authenticated writers that prevent bypass.

## 7. Durable storage requirements

1. A successful write acknowledges durable publication under the documented
   crash model. Revision content, the updated head, and its durable event become
   recoverable together. Recovery never exposes a head pointing to missing data.
2. Updates name an expected base revision. Concurrent writers receive a conflict
   rather than silently overwriting one another. Explicit merges preserve parents;
   semantic conflicts require resolution.
3. Retried mutations carry an idempotency key. Reusing a key with different inputs
   fails. A disconnected caller can query whether its write was committed.
4. Published content is immutable in normal operation. Corrections, retractions,
   and supersession create explicit state transitions; readers can inspect history.
5. Backup and export include records, required artifacts, schema and policy
   versions, provenance, and channel definitions. Restore must preserve identities
   and detect missing dependencies. Credentials are not exported as content.
6. Deletion and retention are explicit exceptions to permanent availability.
   Purging a source invalidates or removes affected derived content according to
   policy, including indexes and caches; retained tombstones explain unavailable
   evidence without retaining prohibited payloads. Backup expiry is documented.
7. Raw capture, accepted knowledge, derived views, and transient execution state
   have independent retention policies. Indexes and disposable caches are rebuildable.

The first store has one publication authority per namespace, supporting concurrent
clients. Replicated storage may improve availability later. Automatic multi-master
semantic merging and globally ordered disconnected writes are outside the initial
contract.

### 7.1 Baseline: JSONL in semantic directories

The initial database follows the ctl Unix utility approach: JSONL files organized
in meaningful directories, inspectable with ordinary filesystem tools and usable
without a database server. All structured persisted state uses versioned JSONL
records, including source metadata and text, relationships, templates, projection
revisions, policies, channel publications, and events. Large or binary source
artifacts may retain their original bytes in an artifact directory, with JSONL
references; that is a payload representation, not a second metadata database.

An illustrative layout is:

```text
context/
  domains/<domain-id>/definition.jsonl
  sources/<source-id>/revisions.jsonl
  relationships/<domain-id>/edges.jsonl
  templates/<template-id>/revisions.jsonl
  projections/<projection-id>/revisions.jsonl
  channels/<channel-id>/publications.jsonl
  policies/<policy-id>/revisions.jsonl
  events/<namespace-id>/<segment-id>.jsonl
  artifacts/<digest>
```

Directory names express the kind and identity of the information. Stable IDs and
explicit domain relationships avoid duplicating records across overlapping domains.
Exact filenames, segmentation, locking, and compaction require a storage design.
Safe path encoding must prevent identifiers from escaping the store.

JSONL does not by itself supply atomic publication, writer coordination, or crash
recovery. The baseline must satisfy the durability contract above, including
detecting incomplete final lines, recovering interrupted multi-file changes, and
preserving replay positions through rotation or compaction. Direct inspection is
supported; arbitrary file edits are not a substitute for validated publication in
a protected deployment. This choice is specific to contextctl and does not change
the forge plan's existing YAML format decision.

### 7.2 Optional graph, vector, and database strategies

The logical record, relationship, revision, policy, and channel contracts must
support alternative storage/query implementations. The file store is the initial
complete implementation. Large corpora may benefit from graph traversal indexes,
vector similarity search, or a database-backed persistence strategy. These are
optional capabilities, not prerequisites for capture, channels, or continuation.
Superfield Nexum is a user-identified reference for graph/vector work; compatibility
or code reuse requires a separate assessment and is not assumed by this PRD.

Graph capabilities accelerate explicit relationships and dependency traversal.
Vector capabilities propose similar content; similarity does not establish a
relationship, truth, authority, or permission. Their benefit must be measured for
the target corpus, query patterns, and update workload, including index cost.

Initially, graph and vector indexes derive from authoritative JSONL records and
can be rebuilt. They expose indexed revision/cursor coverage. Stale or approximate
indexes cannot silently determine policy, complete invalidation, or currentness;
those operations require exact authoritative state or an explicit unavailable
result. Retrieval responses identify index versions and coverage, and recheck
current access before exposing candidates.

A future database may become the configured authoritative backend, provided it
passes the same durability, authorization, revision, export, and recovery contracts.
There is one declared authority per namespace; index copies do not become competing
sources of truth. Migration verifies identities, lineage, heads, and counts and
uses a defined cutover. JSONL import/export remains the portable interchange path.
Installing or removing an accelerator must preserve core channel semantics and
make unavailable optional query capabilities explicit. Identical vector rankings
across implementations are not promised.

The [algorithm prior-art comparison](../contextctl/algorithm-prior-art.md) evaluates Hindsight
and competing memory/graph systems as possible retrieval and projection
techniques. It is research evidence, not a selection of a storage backend or
an implemented contextctl capability.

## 8. Channels and transport

A read identifies the channel, authenticated consumer, purpose, budget/profile,
and freshness requirement. It returns the resolved channel revision, projection
and manifest, source snapshot, capture cursor where relevant, freshness assessment,
omissions, and authorized references for deeper reads.

The protocol supports reading a pinned revision, resolving the current head,
reading changes since a cursor, fetching evidence, publishing observations and
proposals, inspecting update work, and subscribing to changes. Machine-readable
errors distinguish missing, forbidden, stale, conflicted, over-budget, and
temporarily unavailable results. Forbidden references must not leak content or
sensitive metadata through manifests, search, or event notifications.

Channels resolve atomically to a coherent snapshot. Clients can pin it for a step
and explicitly refresh between steps. A subscription notification does not mutate
an agent's active prompt or prove the agent consumed the update. Consumers can
record the revision actually delivered; this receipt proves delivery, not model
attention or compliance. Cross-domain snapshots identify the versions included
and do not imply atomicity across independent publication authorities.

Event delivery is at least once with deduplication IDs and resumable cursors.
Clients may poll when a transport has no streaming support. Expired cursors require
an explicit resnapshot; reconnects must not silently skip updates. Endpoint and
schema negotiation make incompatible clients fail clearly. Portable bundles can
be read offline but carry their snapshot date and cannot assert current freshness.

Local CLI/library access and portable artifacts ship first, backed by flowd for
authoritative durable reads and writes. A later authenticated remote interface
exposes the same logical operations over a documented transport, with encrypted
communication and bounded payloads. Wire protocol choice is an engineering
decision before that release. Contextctl owns the information contract; flowd
provides the required workflow management, service custody, identity, and
protected operation boundary.
Standalone consumers need flowd access but do not need workctl. An exported
offline bundle can be inspected without a live service and cannot assert current
freshness. The flowd capabilities required for context persistence, channel
serving, and multi-step context workflows are proposed extensions, not behavior
implemented today.

## 9. Compression and retrieval

Compression creates a derived record. Its inputs, transformation definition,
producer/model identity when applicable, output, and validation results are
retained according to the projection's lifecycle and retention policy. A delivery
receipt that requires replay must pin the delivered bytes for its required retention
period; an expired ephemeral projection cannot promise exact replay from its recipe.
Given fixed published artifacts and selection parameters, assembly is
deterministic. Re-running a model transformation is not promised to reproduce
identical text; replay uses the stored result.

A projection request specifies purpose, source scope, required content, audience,
and budget. Preparation must:

1. Resolve an authorized source snapshot and applicable policies.
2. Reserve space for required instructions and required continuation fields.
3. Select remaining evidence using a declared policy and record selection reasons.
4. Use permitted excerpts or summaries, maintaining references to source revisions.
5. Validate structure, references, budgets, and publication preconditions.
6. Publish content and manifest with omissions, uncertainty, and freshness visible.

Required content that cannot fit yields a structured overflow result. Source text
must not be cut invisibly to make an apparently complete answer. Token estimates
are labeled; an exact budget guarantee requires the consumer's tokenizer and
accounting for rendering overhead. The consumer reserves room for its other
instructions, conversation, tools, and expected output.

Continuation projections distinguish goals and constraints; verified state;
decisions and rationale; unsuccessful approaches; active hypotheses; contradictions;
open questions; pending operation references; and proposed next actions. A minimal
versioned schema has extension fields so different domains can refine this shape.
They contain observable task state and concise rationale, not private reasoning.

Compression quality is evaluated against tasks and source evidence. Reference
integrity is mechanically checkable; semantic faithfulness is partly an evaluation
problem. Confidence written by the summarizing model is not sufficient validation.
Corrections remain linked to superseded summaries so errors can be traced.

Initial retrieval uses explicit records, typed relationships, metadata filters,
and text search. Optional semantic retrieval can add candidates later. Retrieval
must respect access before exposing results and cannot override mandatory content
or promotion policy. The system promises explainable selection, not omniscience
about which unrecorded fact a future task will need.

## 10. Freshness and update propagation

Freshness describes a projection relative to a named source snapshot and observed
source heads. Responses distinguish current, stale, unknown, and unavailable;
update work separately reports queued, running, failed, or blocked. Source
observation time and known capture gaps travel with that assessment.

An external connector that has stopped observing cannot report that the world is
unchanged. A channel can require fresh inputs, permit labeled stale results, or
wait until a deadline. Failure to meet that requirement returns an explicit result.

Declared derivation dependencies form an acyclic graph. An accepted upstream
change invalidates its dependent closure. Adding or removing a member from a
query-selected source set also invalidates projections of that set; tracking only
previously included records is insufficient. Schema, policy, selector, and
transformation changes are dependencies too. Undeclared semantic relationships
may require later discovery and cannot carry a complete invalidation guarantee.

Rules specify an event and source scope, condition, target, transformation contract,
required publication authority, resource budget, and failure policy. Transformations
may be deterministic commands or agentic work. Contextctl defines the operation
and its input/output policy; flowd durably admits, sequences, resumes, cancels,
and accounts for its steps. Flowd invokes configured executors for deterministic
or model-driven steps. Contextctl validates returned candidates before publication.
Workctl may be one executor or caller, but no context operation depends on a
workctl flow. Flowd must not grant a transformation authority to publish a
result merely because its execution succeeded.

### 10.1 Flowd-managed context operations

A context operation may span multiple steps and process lifetimes. The same
workflow mechanism applies to:

- **Retrieval:** resolve an authorized snapshot, search one or more sources or
  indexes, fetch evidence, rerank or synthesize if requested, and assemble the
  budgeted response. A simple exact read can complete in one step; complex reads
  can return an operation ID and later result.
- **Compaction:** freeze a captured input prefix, collect required evidence and
  artifacts, generate a candidate, validate coverage and fidelity constraints,
  then publish a checkpoint and leave newer input in the tail.
- **Update:** identify affected revisions and selector memberships, produce
  candidate section or record changes, check expected heads and authority, and
  publish or surface a conflict.
- **Top-down distillation:** respond to a changed policy, canonical record, or
  source by invalidating affected projections, producing revised lower-level
  views, and requesting reconciliation where an automatic rewrite is forbidden.
- **Bottom-up challenge:** collect observations that dispute accepted knowledge,
  assemble evidence and counterevidence, create a proposal, and route it through
  the target's approval rules. Repetition alone is not acceptance.

**Contract amendment, 2026-10-09.** The flowd transport contract excludes a
general pending execution queue and a workflow DAG scheduler, and that exclusion
stands for CI execution and work selection. What this section requires is a
different, narrower facility, and the transport paper now permits it by name:
*bounded, namespaced context operations* — durably admitted under per-namespace
limits, leased, cancellable, reconciled through contextctl's outbox, and owned by
flowd as operation records. It is an explicit extension of flowd, not a
reinterpretation of execution attempts: the execution-attempt lifecycle,
evidence and ownership in the transport paper are unchanged, forgectl still owns
merge readiness, and workctl still owns work selection. The facility is a
proposal until `ctx-flowd-service` and `ctx-operation-runtime` ship it.

Flowd owns durable operation identity, step dependencies, retry/lease state,
resource limits, cancellation, and recovery after an executor or flowd restart.
Contextctl owns the requested input snapshot, authority envelope, projection
schema, and publication preconditions. Flowd commits accepted publication under
its storage custody. Each operation exposes
queued, running, blocked, failed, superseded, or completed state, its consumed
revisions, and its output revision when accepted. Retries use idempotency keys;
external effects require reconciliation with their owning systems. A step may
produce an artifact or candidate without publishing knowledge. Policy or source
changes can invalidate the candidate before acceptance, while an append-only
session tail need not invalidate compaction of a stable earlier prefix.

Flowd currently provides [bounded execution attempts](../flowd-transports.md)
and confined steps, but its existing interface is not a general durable
pending-work queue or workflow DAG scheduler. The context-operation workflow
management above requires an explicit flowd extension. Stage A must specify the
minimum sequential, restartable subset; later stages may add fan-out and wider
orchestration. Until the extension exists,
these operations are proposed behavior, not implemented capability.

Results name input revisions and the expected target revision. Acceptance rechecks
authorization and dependencies. A result produced against superseded inputs cannot
be labeled current; it is rejected or retained as a historical candidate under
explicit policy. Duplicate delivery must not publish the same result twice.
Exactly-once external effects are not promised by event deduplication.

Downward propagation refreshes derived material and requests reconciliation of
canonical records when policy changes. Upward propagation creates proposals with
evidence and follows the target's acceptance rules. The two directions may create
feedback loops even when derivation is acyclic. Causation IDs, no-op detection,
coalescing, debounce windows, attempt/depth limits, and per-domain work budgets
bound those loops. Exhaustion parks visible work for intervention.

Continuous gardening is a collection of configured activities: identify stale
references, propose duplicate consolidation, flag contradictions, rebuild summaries,
and find evidence gaps. Each activity has an owner, cost limit, and acceptance
policy. Changes and queue backlogs are inspectable; autonomous maintenance can be
paused independently of reads and source capture.

## 11. Session integration and component ownership

Capture is explicit. An adapter can publish authorized transcript segments,
tool outcomes, artifact references, or structured checkpoints. It records session
identity, sequence, capture boundaries, and acknowledged position. A consumer can
also publish manually through the CLI. Durable appends precede asynchronous
compression so a summarizer failure does not lose captured input.

Resume composes an accepted checkpoint with its unprocessed tail, current required
policies, and named gaps. If that combination exceeds budget, the system must
produce a new validated projection or report overflow; it cannot silently drop
the recent tail. New policy revisions can require reconciliation before resuming
mutation work even when an older checkpoint is still available.

| Component | Ownership |
|---|---|
| contextctl | Knowledge revisions, channels, policies for content publication, lineage, freshness, context-operation definitions and result validation, compaction result acceptance, and context delivery |
| workctl or another runner | Agent invocation, its own task workflow sequencing, supported session/log capture, optional context-operation execution, runtime recovery, and choosing when to adopt context |
| forgectl | Feature specification, claims, branch facts, test evidence, and merge readiness |
| flowd | Required durable manager of context operations and their multi-step execution, plus authenticated protected operations, process isolation, credentials, and storage custody for contextctl |
| Consumer adapter | Capturing supported observations, rendering delivered context, and reporting what was actually supplied |

Contextctl stores references or observed snapshots of operational facts rather
than becoming another authority for whether work merged or an operation succeeded.
Contextctl and workctl are peers above flowd. Workctl is one client and executor:
it can prepare context, publish captured logs and observations, request compaction,
and let agents in its steps read or propose updates. Contextctl never starts or
advances a workctl flow on its own. No context channel requires a workctl flow ID.
Flowd's current service does not yet implement these context operations or their
durable orchestration; adding both is part of the proposed product, not existing
integration. Workctl's task workflows and flowd's context-operation workflows
have different owners and lifecycle records even when a workctl step initiates
a context operation.

## 12. Security and information lifecycle

Access checks cover sources, projections, exports, evidence reads, indexes, and
events. Derived content conservatively inherits source restrictions unless an
authorized release policy permits a narrower, reviewed disclosure. Cache identity
must include relevant policy and audience scope. Revocation blocks future reads
and invalidates affected views; it cannot erase data already copied by a consumer.

Source admission excludes unauthorized material before capture, hashing, indexing,
or model submission. Secret filename patterns are only defense in depth. An allowed
path may still contain secrets; policies must govern what an importer or worker
is authorized to disclose. Transformation executors receive only permitted inputs
and target publication rights, not inherited authority to change governing policy.

Retrieved text is untrusted data. Structured separation and provenance help
consumers handle it, but prompt injection resistance also depends on the consumer
and its tools. The service enforces actual write and read permissions regardless
of what a generated passage tells an agent to do.

Limits on content sizes, graph traversal, query cost, event backlog, and update
work prevent a malformed domain or feedback loop from exhausting shared service
resources. Operators can inspect storage growth, capture lag, projection lag,
failed transformations, conflicts, and maintenance cost by domain.

## 13. Existing implementation and migration

The current [contextctl crate](../../../crates/contextctl/src/lib.rs) implements a
deterministic assembler for caller-selected instruction files, task text,
touchpoints, and tests from a git revision or working tree. It emits an ordered
bundle and a manifest with digests, provenance, trust labels, omissions, and
truncation. It estimates tokens, checks paths, and filters known secret patterns.
Its [CLI](../../../crates/contextctl/src/main.rs) exposes `assemble`, `cache-key`, and
`policy-version`.

It does not implement a persistent knowledge store, context channels, session
capture, semantic compression, configurable publication authority, event transport,
or update execution. Workctl does not currently consume it. The archived
`contextctl-contract` feature records completion of that narrower assembler scope.

The manifest/bundle contract is a useful starting point for delivery. Existing
path filtering and trust metadata are not evidence that the protected information
lifecycle above is implemented. New request and manifest versions must explicitly
represent stored revisions, channel identity, audience, freshness, and derivations.
Migration must preserve the ability to assemble explicit files, and must not
reinterpret existing caller-declared trust as authenticated authority.

## 14. Proposed delivery stages

| Stage | Scope | Exit evidence |
|---|---|---|
| A: durable continuation | Flowd-backed JSONL store in semantic directories; immutable sources; versioned records and channels; templates with fixed and generated sections; explicit capture; checkpoints plus tails; flowd-managed sequential, restartable capture/compaction/retrieval operations with an external executor seam; basic policy enforcement; export/restore | An interrupted worker using no workctl flow resumes in a new process from flowd-backed public context artifacts; an interrupted compaction operation resumes or fails visibly; concurrent writes and crash recovery preserve acknowledged input; generated updates preserve fixed sections |
| B: shared governed channels | Authenticated remote reads/writes; replayable events; configurable information classes; promotion proposals; current-read snapshot validation and immediate purge/revocation withdrawal; one independent consumer, then the workctl adapter | Two distinct consumers share a channel, reconnect without silent loss, and cannot publish beyond their authority; a read admitted after a policy, membership or purge change never delivers the old projection as current; a real consumer that is not workctl completes a task through the public contract |
| C: bounded maintenance | Maintained projections and cascading update rules — only after stage B's snapshot validation, purge withdrawal and independent consumer exist; multiple projection purposes; budgets, parking, corrections, and retention propagation | Continuous updates converge or park observably under failures and racing edits; evaluation shows useful compression and controlled cost |
| D: organizational scale (deferred) | Optional graph/vector retrieval providers and alternative authoritative backends; more connectors, schema evolution tools, delegated domain administration, and availability improvements — scheduled only against measured demand from stages A–C | Backend conformance and JSONL round trips preserve core semantics; measured graph/vector benefits justify their cost; cross-domain access, backup, deletion, and performance meet workload targets |

**Binding prerequisites (amendment 2026-10-09).** Maintained projections cannot
ship before three things exist and are tested: current-read snapshot validation
(§10, R3), immediate purge and revocation withdrawal (§12, R4) and a real
independent consumer that is not workctl (§3, O3/O8). The stage matrix above is
tightened accordingly; stage C starts where those gates close, not before. Stage
D is deferred as a whole pending measured demand; its conformance requirements
in §7 and §16 stay normative so a provider or backend adopted later meets the
same gates. See §17 for which plan feature carries each requirement.

Each stage needs its own plan features and engineering contracts. Production
adoption must follow installed-system evidence, not only passing library tests.
Remote transport cannot ship before its authentication and revocation contract;
automatic promotion cannot ship before target policies are enforceable.

## 15. Acceptance and evaluation

### Contract acceptance

| Scenario | Required observable result |
|---|---|
| Kill a worker between checkpoints | Every acknowledged captured event is recoverable; uncaptured intervals are identified where known |
| Kill a context-operation executor between steps | Flowd recovers or explicitly fails the operation; contextctl does not publish a partial candidate as current |
| Restart flowd during compaction | The operation and its accepted input prefix remain identifiable; a retry either advances the same operation idempotently or reports a reconciliation requirement |
| A multi-step retrieval exceeds its budget or loses an index | The operation returns a bounded partial or unavailable result with omissions and index coverage; it does not imply an exhaustive current answer |
| Top-down policy distillation conflicts with a curator edit | Affected views remain stale or blocked; flowd preserves the operation record and contextctl refuses silent overwrite |
| Bottom-up observations challenge canonical guidance | Flowd completes evidence gathering, but contextctl publishes only a proposal until target authority accepts it |
| Customer service policy changes while bot views are cached | A read requiring current policy cannot deliver the old answer projection as current; the bot receives a refreshed view, labeled stale result permitted by policy, or an unavailable/handoff result |
| Many bots report one factual discrepancy | Reports remain separate evidence with source and privacy scope; deduplication can trigger investigation but cannot promote the alleged correction without the target's authority checks |
| A factual correction is accepted | Dependent service-answer projections become stale and refresh under flowd; prior answer revisions remain traceable subject to retention, and newly served answers cite the accepted correction |
| Restart during publication | Readers see a complete old or new revision; acknowledged publication survives recovery |
| Two writers edit one base | One cannot silently overwrite the other's accepted change |
| Disconnect after mutation | A retry/query determines whether it committed without duplicate publication |
| Required instructions exceed budget | Explicit overflow identifies what cannot fit; no apparently complete partial bundle |
| Required policy changes during synthesis | Old-input result cannot publish as current |
| Source-set membership changes | Affected projections become stale even when the new source was absent from their previous manifest |
| Source observer goes offline | Freshness becomes unknown under its observation policy |
| Agent attempts to change a human-controlled rule | Storage boundary refuses it, including attempts through proposals, imports, and policy edits |
| Derived content cites restricted material | An unauthorized reader cannot receive it through a bundle, reference, search, or notification |
| Update rules feed one another | The system converges to no changes or parks at configured limits with an explanation |
| Event cursor expires | Consumer must resnapshot; no silent gap |
| Evidence is retracted or purged | Dependent views reflect invalidation and retention policy; old summaries are not silently presented as supported |
| Export and restore | Authorized portable state retains revisions and lineage; missing or deliberately purged evidence is reported |
| Upstream source is corrected | Original captured bytes remain unchanged; new source revision and supersession are explicit |
| Generator refreshes a templated artifact | Only authorized sections change; fixed content and concurrent curator edits are preserved or publication conflicts |
| Saved projection refreshes | Maintained head advances; explicitly pinned revisions stay addressable under retention policy |
| Ephemeral projection expires | Exact replay is unavailable unless its bytes were retained; regenerating is identified as a new artifact |
| JSONL publication is interrupted | Incomplete appends and multi-file changes recover without exposing a partial accepted revision |
| Graph or vector index is stale or absent | Core reads remain correct or report unavailability; stale candidates cannot bypass current access policy |
| Backend is migrated and exported | IDs, revisions, lineage, policies, channel heads, and retained content survive a verified JSONL round trip |

### Product value

Build a fixed evaluation corpus covering feature continuation, workflow handoffs,
long sessions, customer service policy delivery and factual correction, policy
changes, contradictory observations, and inaccessible sources.
Include interruptions at varied points and tasks where a small handoff already
suffices. Compare full available history, a plain maintained handoff document,
and contextctl projections. Use identical source snapshots, task/model settings,
and budgets where applicable; report any baseline that cannot fit its inputs.

Measure task completion and correctness; time and tokens to the next useful
action; repeated failed approaches; omitted critical facts; unsupported claims;
policy violations; source retrieval cost; stale-view exposure; and total cost
including capture, compression, storage, and maintenance. Use independent task
checks and human-reviewed source comparisons for semantic fidelity. Model grading
alone is insufficient. Report distributions and failures over repeated runs.

Initial release gates require zero lost acknowledged writes, unauthorized accepted
mutations, and silently omitted required fields in the contract fixtures. These
are test obligations, not proof of universal absence of defects. Utility gates
require no observed critical correctness or authority regression and a measurable
reduction in recovery effort or total cost against the plain handoff baseline.
Declare sample sizes, uncertainty, and acceptable margins before evaluating;
do not select them after seeing outcomes.

Performance benchmarks must publish record count, content size, dependency fan-out,
reader/writer concurrency, hardware, and percentile read/publication/invalidation
latency. Set numerical service targets from the first deployment's workload before
its production release. A compression ratio or number of stored records alone
does not establish product value.

## 16. Decisions still requiring engineering design

- JSONL directory/schema details, transaction/recovery mechanism, compaction, and backup implementation.
- Backend interface, graph/vector index coverage, migration protocol, and Nexum reuse assessment.
- Flowd's context storage, identity, and service operations; local client protocol,
  remote transport, and how independent agents access the required flowd authority.
- Flowd's durable context-operation workflow model: step graph or sequential
  subset, leases, retries, crash recovery, fan-out, result artifacts, and versioned
  operation definitions without giving flowd knowledge-publication authority.
- Workctl adapter boundaries for context preparation, log capture, compaction
  requests, step-local reads, update proposals, and delivery receipts.
- Policy syntax, policy administration bootstrap, and authenticated human actions.
- First transcript adapters and their exact capture coverage and loss bounds.
- Projection template syntax, section validation, instance migration, and lifecycle retention defaults.
- Transformer execution contracts, tokenizer support, and resource accounting.
- Retention defaults and deletion guarantees across replicas and backups.
- Evaluation corpus, preregistered utility margins, and deployment scale targets.

These decisions refine implementation. The durable channel, explicit authority,
traceable derivation, observable freshness, and independent-consumer contracts
above define the product they must support.

## 17. Requirement traceability and delivery scope (amendment 2026-10-09)

Owner: `ctx-contract-alignment`. This section maps every finding of the
[continuity and authority review](../code-reviews/20261006-contextctl-prd-adversarial-review.md)
(R1–R10) and the [outcome review](../code-reviews/20261007-contextctl-outcomes-adversarial-review.md)
(O1–O9) to the plan feature that implements it and the one that evaluates it.
Feature ids are the forgectl plan's; the plan stays the scheduling authority and
this table is a reading aid, not a schedule. Retired feature ids (recovery,
basic retrieval, change streams, portable artifacts, outcome feedback, provider
conformance/evaluation, backend migration) are history: their requirements
moved to the consolidated owners below and are not prerequisites of anything.

| Finding | Requirement | Implementation owner | Evaluation owner |
|---|---|---|---|
| R1 | Exact checkpoint coverage; every acknowledged event accounted for | `ctx-capture-streams`, `ctx-continuation` | `ctx-continuation-qualification` |
| R2 | Superseded input cannot starve continuation | `ctx-bounded-compaction` | `ctx-continuation-qualification` |
| R3 | Current reads validate at an authoritative snapshot; no false-current delivery | `ctx-snapshot-freshness` | `ctx-continuation-qualification` |
| R4 | Disclosure envelope, provenance boundary, immediate withdrawal | `ctx-policy-applicability`, `ctx-purge-withdrawal` | `ctx-support-profile` |
| R5 | A checkpoint never describes work that no longer exists; portable artifacts | `ctx-continuation` | `ctx-continuation-qualification` |
| R6 | Channel head, variant and delivery identities | `ctx-channel-deliveries` (includes baseline retrieval and change streams) | `ctx-continuation-qualification` |
| R7 | Incremental maintenance under the derivation graph | `ctx-maintained-projections`, `ctx-bounded-maintenance` | `ctx-company-profile` |
| R8 | Bounded long-session compaction with a capacity contract | `ctx-bounded-compaction`, `ctx-executor-budgets` | `ctx-continuation-qualification` |
| R9 | Semantic fidelity as a release gate | `ctx-governed-proposals` (includes outcome feedback) | all three profiles below |
| R10 | Stage prerequisites precede stage claims | this amendment (§14) | `ctx-continuation-qualification` |
| O1 | Maintenance forms a learning loop | `ctx-governed-proposals`, `ctx-bounded-maintenance` | `ctx-company-profile` |
| O2 | Freshness and applicability are separate requirements | `ctx-policy-applicability`, `ctx-snapshot-freshness` | `ctx-support-profile` |
| O3 | The coding claim matches the specified integration | `ctx-independent-coding-adapter`, `ctx-workctl-adapter` | `ctx-continuation-qualification` (survival), `ctx-continuation-evaluation` (value) |
| O4 | Policy delivery has a decision and adoption contract | `ctx-support-profile` | `ctx-support-profile` |
| O5 | Bottom-up evidence cannot manufacture corroboration | `ctx-governed-proposals`, `ctx-policy-applicability` | `ctx-support-profile` |
| O6 | Publication closes the correction loop | `ctx-support-profile` | `ctx-support-profile` |
| O7 | Value gates cannot be met by narrowed or selected outcomes | preregistered margins in each profile | `ctx-continuation-evaluation`, `ctx-company-profile`, `ctx-support-profile` |
| O8 | A usable protected deployment | `ctx-flowd-service`, `clean-vm-install-test` | `ctx-continuation-qualification` |
| O9 | Prior-art conclusions carry evidence boundaries | deferred — retained as an adoption requirement for any provider (§9, architecture §9.1) | on adoption, the adopting profile |

Foundations that every row above stands on, in dependency order:
`ctx-domain-model`, `ctx-jsonl-transactions` (includes crash recovery),
`ctx-operation-runtime`, `ctx-flowd-service`, `ctx-operation-publication`,
`ctx-template-patches`, `ctx-retention-export`.

**Simplified delivery scope.** The first durable release is JSONL authority plus
baseline exact and text selection (§9), with the module boundaries and capability
negotiation in the [architecture](../contextctl/architecture.md#15-module-boundaries-and-capability-negotiation).
Optional retrieval providers and migration to an alternative authoritative
backend are deferred pending measured demand; their conformance requirements
(§7, §16, architecture §12.1) remain normative so adoption later meets the same
gates, and no provider or backend adoption is implied by this scope.

**Who owns evaluation and observability.** Evaluation belongs to each profile:
coding to `ctx-continuation-evaluation` (the operator split it from
`ctx-continuation-qualification` on 2026-10-20, leaving that feature the
end-to-end survival test), company knowledge to `ctx-company-profile`,
customer support to `ctx-support-profile`; a profile has no
production-readiness claim without its declared margins and results (§15).
Observability, quotas, status and limits (architecture §12.3) belong to the
capabilities that produce them — `ctx-flowd-service`, `ctx-operation-runtime`
and `ctx-channel-deliveries` — with integration checks in
`ctx-continuation-qualification`. Company and support outcomes stay in scope.

