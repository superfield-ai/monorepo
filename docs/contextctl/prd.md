# contextctl product requirements

**Status:** proposal, 2026-10-06. This document owns the proposed product scope
for contextctl. Requirements below describe target behavior unless explicitly
identified as implemented. Delivery stages are proposals; the forgectl plan
remains the source of truth for scheduled work and completion.

## 1. Product definition

contextctl provides durable, governed context for humans and agents. Users
define knowledge domains, the authority and relationships of their information,
the rules for changing it, and channels through which consumers obtain useful,
bounded views. Context survives individual processes, workflow steps, model
changes, and context-window limits.

A channel is a stable address for context about a domain and purpose. Its
contents can evolve while each published revision remains identifiable and
reproducible. An agent can start from a channel, inspect supporting evidence,
contribute observations, and leave a continuation checkpoint for its successor.
This works with an interactive agent, a custom runner, or workctl.

The long-term ambition is infrastructure for a maintained organizational
knowledge base: accumulated evidence, explicit policies, accepted knowledge,
and derived explanations connected through user-defined relationships.
“Company brain” describes a possible application. The product promise is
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
| Support any agent | Offer a documented protocol, CLI, and portable artifacts without requiring workctl | A consumer must explicitly integrate reads and writes; automatic transcript capture needs adapters |
| Govern knowledge authority | Enforce authorized publication, promotion, and policy changes at the storage boundary | Labels alone cannot prevent a model from following malicious text |
| Explain decisions and summaries | Preserve sources, producer identity, versions, and transformation lineage | A citation proves traceability, not that the cited source supports the claim |
| Continuously maintain knowledge | Run bounded, observable update cycles through external executors | More summarization is not proof of better knowledge; bad transformations can amplify errors |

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

## 5. Core model

| Primitive | Required meaning |
|---|---|
| Domain | A named scope such as a feature, policy, customer, or product; domains may overlap |
| Record | A stable identity with versioned content, type, provenance, lifecycle, and access rules |
| Revision | An immutable published version, carrying content digest, parents, author, and publication sequence |
| Relationship | A typed link such as supports, contradicts, derives-from, governed-by, or supersedes; semantics are declared |
| Policy | Versioned rules for allowed changes, required evidence, access, retention, and publication |
| Proposal | A candidate change with its base revisions, evidence, and required authorization |
| Projection | A bounded view derived from identified source revisions for a purpose and audience |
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
contract. Physical storage choices follow a separate design and recovery proof;
the existing forge plan format does not automatically determine this store's format.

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

Local CLI/library access and portable artifacts ship first. A later authenticated
remote service exposes the same logical operations over a documented transport,
with encrypted communication and bounded payloads. Wire protocol choice is an
engineering decision before that release. Contextctl owns the information contract;
deployment may use existing flowd custody and identity services without requiring
standalone consumers to install workctl.

## 9. Compression and retrieval

Compression creates a derived record. Its inputs, transformation definition,
producer/model identity when applicable, output, and validation results are
retained. Given fixed published artifacts and selection parameters, assembly is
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
may be deterministic commands or agentic work. Contextctl emits durable work
requests; external executors claim them with leases and submit candidate results.
Model calls, process supervision, and privileged effects remain executor concerns.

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
| contextctl | Knowledge revisions, channels, policies for content publication, lineage, freshness, invalidation, work requests, and context delivery |
| workctl or another runner | Agent invocation, workflow sequencing, transformation execution, runtime recovery, and choosing when to adopt context |
| forgectl | Feature specification, claims, branch facts, test evidence, and merge readiness |
| flowd or deployment authority | Authenticated protected operations, process isolation, credentials, and custody where required |
| Consumer adapter | Capturing supported observations, rendering delivered context, and reporting what was actually supplied |

Contextctl stores references or observed snapshots of operational facts rather
than becoming another authority for whether work merged or an operation succeeded.
Workctl is one client and executor. No context channel requires a workctl flow ID.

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

The current [contextctl crate](../../crates/contextctl/src/lib.rs) implements a
deterministic assembler for caller-selected instruction files, task text,
touchpoints, and tests from a git revision or working tree. It emits an ordered
bundle and a manifest with digests, provenance, trust labels, omissions, and
truncation. It estimates tokens, checks paths, and filters known secret patterns.
Its [CLI](../../crates/contextctl/src/main.rs) exposes `assemble`, `cache-key`, and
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
| A: durable continuation | Local publication authority; versioned records and channels; explicit capture; checkpoints plus tails; deterministic packing; external summarizer request/result seam; basic policy enforcement; export/restore | An interrupted standalone worker resumes in a new process using only public artifacts; concurrent writes and crash recovery preserve acknowledged input |
| B: shared governed channels | Authenticated remote reads/writes; replayable events; configurable information classes; promotion proposals; dependency invalidation; one workctl adapter and one independent consumer | Two distinct consumers share a channel, reconnect without silent loss, and cannot publish beyond their authority; policy changes invalidate dependent views |
| C: bounded maintenance | Cascading update rules; multiple projection purposes; retrieval expansion; budgets, parking, corrections, and retention propagation | Continuous updates converge or park observably under failures and racing edits; evaluation shows useful compression and controlled cost |
| D: organizational scale | More connectors, schema evolution tools, delegated domain administration, availability and storage improvements guided by measured demand | Cross-domain access, backup, deletion, and operational performance meet published workload targets |

Each stage needs its own plan features and engineering contracts. Production
adoption must follow installed-system evidence, not only passing library tests.
Remote transport cannot ship before its authentication and revocation contract;
automatic promotion cannot ship before target policies are enforceable.

## 15. Acceptance and evaluation

### Contract acceptance

| Scenario | Required observable result |
|---|---|
| Kill a worker between checkpoints | Every acknowledged captured event is recoverable; uncaptured intervals are identified where known |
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

### Product value

Build a fixed evaluation corpus covering feature continuation, workflow handoffs,
long sessions, policy changes, contradictory observations, and inaccessible sources.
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

- Physical store, transaction/recovery mechanism, and backup implementation.
- Remote transport and how deployment identity/custody integrates with flowd.
- Policy syntax, policy administration bootstrap, and authenticated human actions.
- First transcript adapters and their exact capture coverage and loss bounds.
- Projection schemas and validation methods for each initial domain.
- Transformer execution contracts, tokenizer support, and resource accounting.
- Retention defaults and deletion guarantees across replicas and backups.
- Evaluation corpus, preregistered utility margins, and deployment scale targets.

These decisions refine implementation. The durable channel, explicit authority,
traceable derivation, observable freshness, and independent-consumer contracts
above define the product they must support.
