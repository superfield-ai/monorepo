# Adversarial review of the contextctl PRD

**Status:** review record, 2026-10-06. Findings concern the proposed contract,
not demonstrated vulnerabilities in a shipped context service.

**Reviewed document:** [contextctl PRD](../technical/contextctl-requirements.md)

**Reviewed revision:** `957fdfc5969379b8bd1acba1e4379477ce309d78`

**Method:** read all 614 lines of the PRD and construct failure sequences against
its stated requirements. Line references below refer to that revision. Scenarios
are analytical counterexamples, not executed tests. No runtime, Nexum integration,
or performance claim was verified. The reviewer also authored the draft; this is
an adversarial second pass, not independent review.

## Assessment

The PRD identifies a credible product: durable context that survives agent
processes and can be maintained under explicit authority. Immutable inputs,
versioned projections, JSONL portability, optional graph/vector acceleration, and
separation from workctl are useful foundations.

It is not yet a sufficient implementation contract for reliable continuation.
The highest-risk gaps concern what a checkpoint actually covers, whether
compression can make progress while input changes, when freshness becomes visible,
which provenance can be trusted, and whether the work described by a checkpoint
can actually be recovered. An implementation could satisfy many individual
requirements and still lose context, perpetually overflow, disclose restricted
content, or resume from a convincing description of missing work.

There are **five P1 and five P2 findings**. P1 means resolve before implementing
the affected guarantee. P2 means resolve before freezing its public contract or
claiming the corresponding release outcome. These are design priorities, not
incident severity scores.

| ID | Priority | Finding |
|---|---|---|
| R1 | P1 | Checkpoints have no exact coverage and tail-composition contract |
| R2 | P1 | Continuous capture can prevent checkpoint advancement indefinitely |
| R3 | P1 | Freshness has no visibility boundary relative to source publication |
| R4 | P1 | Caller-declared lineage cannot enforce inherited confidentiality |
| R5 | P1 | Narrative continuity is not tied to recoverable artifacts |
| R6 | P2 | Channel revision identity is ambiguous across request variants |
| R7 | P2 | Acyclic derivation is not defined at record versus revision level |
| R8 | P2 | Compression bounds the delivered output but not the work to produce it |
| R9 | P2 | Semantic acceptance can pass while consequential distinctions are lost |
| R10 | P2 | Stage A depends on capabilities deferred to later stages |

## R1 — Checkpoint coverage is insufficiently defined

**Evidence:** PRD lines 78–87 promise the latest checkpoint plus captured tail;
lines 458–468 record a session sequence and acknowledged position and compose
that tail at resume. The schema does not define which events a checkpoint covers,
how multiple sessions contribute, or how delayed capture is reconciled.

**Failure sequence:** two sessions contribute to one feature. A checkpoint includes
session A through sequence 40 and B through sequence 7. B's sequence 8 arrives
while the checkpoint is being generated; A retries an already acknowledged event.
A single “last captured sequence” cannot express this coverage. Using checkpoint
publication time as the tail boundary can omit B's event. Including everything
after checkpoint creation can repeat already incorporated information without
preserving which assertions were superseded.

**Consequence:** all accepted events can remain on disk while the resumed agent
silently misses some. Durable storage alone does not satisfy continuation.

**Required decision:** define the checkpoint's exact input set or coverage frontier
and event identity. A namespace log offset with explicit input membership, or a
per-session frontier with gap accounting, can work; this is a semantic choice,
not a demand for one storage implementation. Acknowledge what was durably captured
separately from what was incorporated into a checkpoint. Resume selects a coherent
checkpoint and complete eligible tail at a named boundary. Late observations
remain visible as late observations and cannot masquerade as causal history.

**Acceptance addition:** interleave two writers, duplicate retries, delayed capture,
checkpoint publication, and restart. Every accepted event at the resume boundary
must be classified as incorporated, delivered in the tail, or explicitly excluded
with a reason. No event may disappear because of a timestamp cutoff.

## R2 — Superseded-input handling can starve continuation

**Evidence:** lines 102–110 require periodic compression during long sessions;
lines 437–440 reject old-input results or retain them as historical candidates;
lines 464–466 require the checkpoint plus tail to fit or report overflow.

**Failure sequence:** a worker appends an observation every second. Summarizing a
captured batch takes thirty seconds. Every completed summary is behind the source
head. A compliant implementation rejects it as superseded, or stores it as a
historical candidate that never advances the active checkpoint. The tail grows
until every resume request overflows. Debouncing until input stops never fires.

The PRD permits labeled stale reads, but that does not specify whether a completed
prefix summary is eligible to advance continuation. Rejecting stale work is
appropriate for some policy changes and inappropriate for simple tail appends.

**Required decision:** distinguish a stable captured prefix from dependencies whose
change invalidates its interpretation. Permit checkpoint advancement over a fixed
prefix while newer events remain in the tail. Track coverage, freshness, and
policy validity separately. Required policy changes can still block use; an
appended observation should not by itself discard completed compression work.
Specify lag/backlog limits and the behavior when processing cannot keep up.

**Acceptance addition:** sustain input for longer than several compression cycles
without pausing the writer. Checkpoint coverage must advance monotonically under
the stated capacity envelope. Under overload, backlog and admission/overflow
behavior must be explicit; unlimited accumulation is not an implicit success.

## R3 — Invalidation lacks a publication visibility contract

**Evidence:** lines 241–243 make source publication and its event recoverable
together; lines 349–354 promise coherent channel snapshots; lines 415–429 define
freshness and dependent invalidation. They do not state whether invalidation is
visible before the source write is acknowledged or evaluated during a read.

**Failure sequence:** source S2 is durably published and acknowledged. Its update
event is queued. Before the invalidation worker runs, a reader asks for current
context and receives projection P1, built from S1, with its cached `current`
label. Both the event and projection are internally intact. A durable notification
does not make the freshness label current.

**Required decision:** define the observation boundary of a channel read. A read
begun after an acknowledged source change within the same authority must not
declare a superseded projection current. Implementations can compare authoritative
dependency versions at read time, commit an invalidation barrier with the change,
or use another equivalent mechanism. Asynchronous traversal may find and refresh
dependents, but cannot be the sole basis for an unqualified freshness claim.

Specify query membership and policy versions in that comparison, and distinguish
“current at snapshot X” from “current now.” Historical reads may be coherent and
stale without being erroneous.

**Acceptance addition:** stop the event dispatcher, publish a source change, then
read its channel with a fresh-input requirement. The result must be stale,
unavailable, or rebuilt from the new state, never falsely current. Repeat for
source-set membership and policy changes.

## R4 — Confidentiality inheritance depends on an undefined provenance boundary

**Evidence:** lines 176–179 preserve synthetic provenance; lines 431–440 permit
external executors to submit results naming inputs; lines 484–494 promise inherited
restrictions and authorized disclosure. The service does not define who attests
the completeness of a submitted result's input list.

**Failure sequence:** an agent may read both a confidential incident report and a
public reference. It is authorized to contribute to a public projection. It copies
incident details into generated text while declaring only the public input.
Every declared reference is real and accessible. ACL inheritance calculated solely
from those references assigns public access to the confidential result.

This is not a demand that contextctl detect all information in model memory.
The problem is that the proposed enforcement claim needs a producer trust model.
Rechecking references proves neither complete lineage nor authorized release.

**Required decision:** identify trusted capture/transform producers and fix output
publication scope from an authorized work request or conservative input envelope.
An executor cannot broaden that scope by omitting citations. Treat arbitrary
external submissions as assertions subject to the submitter's disclosure policy,
not as verified transformations. Cross-boundary release requires explicit
declassification authority. If external executors have ambient inputs the service
cannot observe, document that trust assumption instead of promising complete taint
tracking. Apply the same rule to attempts to re-import synthetic content as a new
high-authority source.

**Acceptance addition:** a producer with restricted input access submits a public
result that omits restricted lineage. The service must refuse the publication or
require a separately authorized release; valid public citations alone must not
make it acceptable.

## R5 — A checkpoint can describe work that no longer exists

**Evidence:** lines 79–87 use artifact references and promise useful continuation;
lines 141–158 explicitly allow unavailable external artifacts; lines 251–253
mention required artifacts in backup; stage A at line 532 promises resumption
using only public artifacts. “Required” is not defined for the recovery journey.

**Failure sequence:** a worker reports that its implementation and tests are
complete. The checkpoint references a mutable working-tree path and a temporary
test log. Its process/container disappears, taking uncommitted files with it. The
next process receives a valid summary with “verified progress,” but cannot inspect
or restore the implementation. The same problem can happen without losing the
host if another worker modifies the referenced path after capture.

**Required decision:** define continuation profiles and their prerequisites. A
context-only handoff may depend on an existing workspace and must say so. A
portable recovery checkpoint must identify retained artifact revisions or an
external durable workspace snapshot and validate availability when published.
Record whether observations correspond to that snapshot; context publication does
not itself make filesystem state atomic. Delegating snapshots to another tool is
appropriate, but the dependency must be part of the checkpoint contract.

**Acceptance addition:** destroy the originating disposable workspace and remove
temporary logs after checkpoint publication. Portable recovery either reconstructs
the required state or explicitly fails its recovery precondition. It must not
present missing implementation artifacts as recoverable completed work.

## R6 — One channel head cannot identify all consumer-specific outputs

**Evidence:** lines 136–137 define projections and channels; lines 337–340 vary a
read by consumer, purpose, budget/profile, and freshness; lines 349–354 pin a
channel revision and record the revision delivered. The relationship between the
channel revision and a particular output artifact remains unspecified.

**Failure sequence:** an operator reads an 8,000-token internal projection and a
contractor reads a 1,000-token restricted projection of the same channel head.
If both receipts record only the channel revision, replay cannot identify the
delivered bytes. If each request advances the shared channel head, changing budget
or audience can make unrelated readers invalidate each other's view.

**Required decision:** distinguish channel definition/publication revision, source
snapshot, projection variant, and delivered artifact identity. Variant identity
must cover template/selector versions, relevant access scope, tokenizer, budget,
and other output-affecting parameters. An opaque artifact digest can identify
actual bytes without exposing sensitive audience metadata. Define whether a read
materializes a variant and whether that changes any shared publication state.

**Acceptance addition:** concurrently request different audiences and budgets,
retain receipts, then replay both. Each authorized reader gets the correct
retained artifact without moving the other's channel configuration or leaking
the other variant.

## R7 — The derivation DAG can forbid normal incremental maintenance

**Evidence:** lines 169–179 maintain projection identities and allow projections
as inputs; lines 424–429 require acyclic derivation; lines 443–448 allow feedback
between downward refresh and upward promotion. Edges are not defined at record
or revision granularity.

**Failure sequence:** a maintained dossier revision D2 incorporates D1 and new
observations. At record granularity this is a self-cycle. Alternatively, summary
S1 derives from canonical record C1 and later supports a proposal accepted as C2.
Record-level edges form a cycle even though revision-level evidence is causal.
Rejecting these edges breaks useful maintenance; accepting arbitrary cycles makes
invalidation and lineage traversal ambiguous.

**Required decision:** define immutable revision-level evidence edges separately
from live subscriptions and trigger relationships. Causal derivation can remain
acyclic across revisions while rule execution may loop under explicit budgets.
Define which graph drives stale marking and how obsolete dependency subscriptions
are replaced. Incremental reuse of prior output must not erase its source lineage.

**Acceptance addition:** publish D1 → D2 incremental regeneration and
C1 → S1 → proposal → C2 promotion. Both should retain finite evidence traversal.
Reject an actual revision cycle and bound a rule loop independently.

## R8 — Long-session compression has no bounded production strategy

**Evidence:** lines 107–110 suggest regeneration from retained sources;
lines 380–394 budget projection output; lines 431–448 budget update work;
lines 464–466 allow a new projection or overflow when the tail is too large.
No contract explains how a transformer operates when its inputs exceed its own
context or processing budget.

**Failure sequence:** a long session has millions of tokens of retained material.
The output budget is 4,000 tokens, but the configured summarizer can consume only
32,000. Rebuilding from all sources is impossible for that invocation. Truncating
inputs loses evidence; repeatedly summarizing prior summaries compounds errors;
reporting overflow forever satisfies the error contract but defeats the product.

**Required decision:** define a bounded compaction strategy or extension contract
with independently capped input, output, total work, and retries. Require chunk
coverage, retained evidence anchors, and explicit partial/failed reductions.
An incremental or hierarchical approach is possible; the PRD need not pick one
algorithm. It does need a supported capacity envelope and a result when it is
exceeded. Periodic rebuilding should have a cost ceiling, not an unbounded
obligation to reread all history.

**Acceptance addition:** use retained history substantially larger than the
transformer's input window. Demonstrate advancing continuation within declared
cost limits while preserving designated critical facts and exposing omissions.
Track cost over successive compactions, not only one final summary.

## R9 — Semantic fidelity is measured too loosely for a release gate

**Evidence:** lines 396–405 distinguish verified state, hypotheses, and uncertainty
and acknowledge semantic validation limits. Lines 572–592 propose broad outcome
metrics but defer the corpus, margins, and sample sizes. The mechanical acceptance
matrix chiefly checks storage, policy, and freshness behavior.

**Failure sequence:** a summary changes “the integration test was not run” into
“the integration test passed,” or omits the single counterexample to a policy
recommendation. Its citation points to a real source; all required fields are
present; the next task happens to pass. End-task success and reference integrity
do not expose the lost distinction. Repeated compaction can further normalize it.

**Required decision:** add mandatory semantic challenge categories to the product
contract now, even if thresholds and sample sizes are selected later. Include
negation, uncertain versus observed outcomes, conflicting evidence, failed
approaches, exact operation IDs, superseded facts, and policy exceptions. Where
an authoritative operation result exists, “verified” status should derive from
that structured evidence rather than generated narrative. Distinguish a source
reporting a claim from the service validating it.

**Acceptance addition:** adversarial fixtures cover those categories across
multiple compaction/handoff cycles. Report unsupported assertion and critical
omission rates separately from task success, with blind human source comparisons
where needed. Publish workload-level failures even if aggregate cost improves.

## R10 — Stage boundaries defer prerequisites of stage A's claims

**Evidence:** line 532 puts maintained templates, channels, basic policy enforcement,
and standalone recovery in stage A. Line 533 defers dependency invalidation and
named consumer integrations to B; line 534 puts retention propagation in C.
Lines 195–205 already require section invalidation and template migration, and
lines 254–257 require purge effects on derived content.

**Failure sequence:** stage A ships maintained projections without B's invalidation.
A source changes and the saved projection remains apparently current. Alternatively,
source deletion removes a confidential record but leaves a saved projection until
C supplies retention propagation. A local cooperative profile can be useful, but
“basic policy enforcement” is too vague to establish which guarantees users get.

**Required decision:** name the capabilities that every stage must enforce. Stage A
needs either minimal exact invalidation or explicitly manual/pinned-only views,
and deletion must invalidate or withdraw derived content from its first release.
It needs one concrete capture/read consumer and a declared cooperative or protected
deployment profile. Advanced cascades, remote transport, and automatic promotion
can remain later. Move those prerequisites rather than moving all of B and C
into an oversized MVP.

**Acceptance addition:** each stage has a capability matrix, explicit exclusions,
and fixtures for every guarantee it advertises. Unsupported modes are refused
rather than activated with weaker implicit behavior.

## What this review does not reject

- **JSONL and semantic directories:** the PRD already acknowledges that the format
  does not provide transactions. Choosing JSONL is consistent with the requested
  product. The open issue is observable recovery behavior, not replacing it with
  a database by default.
- **Optional graph/vector backends:** the PRD separates similarity from authority
  and calls for measured benefit. Nexum reuse is correctly left unclaimed.
- **Immutable sources and templated projections:** the distinction is useful;
  per-section update validation is more concrete than treating all context as an
  editable summary. It needs the coverage and dependency semantics above.
- **External executors:** workctl need not become a prerequisite. External execution
  does require a clear trust and publication contract, especially for confidentiality.
- **Explicit limits on intelligence:** the draft does not promise perfect semantic
  compression or that citations establish truth. R8 and R9 concern whether the
  remaining useful behavior is sufficiently specified and evaluated.

## Recommended revision order

1. Specify checkpoint coverage, artifact prerequisites, and monotonic progress
   under continuous capture (R1, R2, R5). These define the first useful product.
2. Define the read freshness boundary and trusted publication envelope (R3, R4).
3. Fix channel/variant identity and revision-level dependency semantics (R6, R7).
4. Give compaction a capacity contract and strengthen semantic fixtures (R8, R9).
5. Rewrite the stage matrix around those prerequisites (R10).

Exact directory sharding, graph engine, vector index, remote wire protocol, and
template syntax can remain engineering choices after these decisions. Their
implementations cannot resolve contradictory continuation and authority semantics
on behalf of the product without changing its promises.
