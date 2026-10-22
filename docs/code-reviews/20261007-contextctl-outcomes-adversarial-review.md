# contextctl: adversarial review of the promised outcomes

**Status:** review record, 2026-10-07. Reviewed commit
`2f69299f79182340838b539fccd8a629b705a828` on
`feature/contextctl-product-prd`. Evidence locations below refer to that commit.
This review evaluates the [PRD](../technical/contextctl-requirements.md),
[algorithm comparison](../contextctl/algorithm-prior-art.md), and relevant
implementation boundaries. It does not measure a running memory system.
The [previous review](20261006-contextctl-prd-adversarial-review.md) remains
applicable where noted; this review concentrates on the three requested outcomes.

## Verdict

**The design could support all three outcomes, but implementing the current PRD
would not be sufficient evidence that it achieves them.** It specifies durable
information, controlled publication and observable maintenance much more precisely
than it specifies how useful knowledge is discovered, applied and improved.
The existing assembler supplies none of the proposed autonomous maintenance loop
(PRD §13, lines 628–639; `crates/contextctl/src/lib.rs`, lines 1–15).

| Requested outcome | What is credible in the design | What is still missing | Assessment |
|---|---|---|---|
| Company knowledge bases improve through agentic work | Sources and derived content remain distinct; proposals preserve evidence; authority and update rules constrain publication | Outcome feedback tied to consumed revisions, independent evaluation, correction of mistaken learning, and a sustainable stewardship process | Credible infrastructure for maintained knowledge. Self-improvement remains an unproven application loop. |
| Coding agents improve on large software products | Task continuity, decisions, failed attempts, artifacts and constraints can survive sessions | Branch/release applicability, source discovery and repository navigation, exact code/test evidence, and comparison against a capable existing coding harness | Strongest case is reduced rediscovery and handoff loss. Better large-product engineering is a separate claim. |
| Customer support transfers knowledge in both directions | Policy distillation and evidence-backed challenges are explicit journeys, with guarded promotion | Applicable policy resolution, runtime adoption, case ownership, and verification that accepted corrections reduce the original errors | A credible two-way publication workflow. Better customer outcomes require the consuming support system to complete the loop. |

P1 means a gap can defeat one of these outcomes despite a conforming implementation.
P2 means a gap makes adoption, evaluation or operation materially unreliable.
These are specification priorities, not allegations of production incidents.

| ID | Priority | Finding |
|---|---|---|
| O1 | P1 | Maintenance has no required outcome-feedback and regression-control loop |
| O2 | P1 | Current knowledge can be inapplicable to the consumer's branch, product or effective time |
| O3 | P1 | Large-product coding lacks a source-discovery and grounded repository-context profile |
| O4 | P1 | A current support projection does not establish a complete or enforceable policy decision |
| O5 | P1 | Repeated evidence can amplify the system's own original mistake |
| O6 | P2 | Bottom-up challenges can be accepted without resolving the originating customer problem |
| O7 | P1 | The value gates can pass without improving any of the three requested outcomes |
| O8 | P2 | Broad primitives lack a minimum usable configuration for each promised application |
| O9 | P2 | The prior-art comparison is not reproducible enough to support algorithm selection |

## O1 — Maintenance does not yet form a learning loop

**Evidence:** PRD §10, lines 555–566, defines bounded gardening activities and
their acceptance policies. §8, lines 409–413, explicitly limits delivery receipts
to proof of delivery. §15, lines 708–721, defines evaluation metrics. The core
model (§5, lines 181–195) has no required association between a consumed revision,
the action it informed, the independently observed result, and a subsequent
knowledge intervention.

**Counterexample:** a generated deployment playbook omits a rare prerequisite.
Workers use it, fail, and produce incident notes. Gardening processes those notes
and publishes a more polished playbook. Every revision has citations, permitted
editors and valid dependencies. Nothing requires the system to connect the failures
to the consumed playbook, test the correction, or withdraw the new revision when
the failure recurs. The knowledge base is busier without becoming more useful.

The PRD correctly says more summarization does not prove better knowledge. It needs
an observable mechanism that makes an improvement claim possible. A generic record
schema can represent feedback, but leaving the entire loop to custom content means
two conforming installations may have no comparable improvement behavior.

**Required decision:** define an optional, conforming improvement profile. Its
feedback records identify the consumer task/case, actual delivered artifact,
relevant source/policy versions, subsequent action or decision, outcome evidence,
evaluator and uncertainty. Feedback opens a diagnosis and candidate intervention;
evaluation can accept, quarantine, supersede or withdraw that intervention.
Automated promotion needs an independent acceptance signal appropriate to its
authority class. Preserve human-only controls and label attribution as uncertain
when a model, tool, source or environment changed at the same time.

**Acceptance:** seed a playbook defect, observe its failure through a real consumer,
propose and evaluate a repair, deliver it to a later consumer, and verify reduced
recurrence on new cases. Then seed a plausible harmful repair and demonstrate
rejection or withdrawal. Count curator time and rejected work as costs. Stored
history must permit investigation without restoring revoked policy as current.

## O2 — Freshness and applicability are different requirements

**Evidence:** PRD §5 provides domains, revisions and timestamps; §8, lines 397–414,
identifies audience, purpose and source snapshots; §10, lines 481–495, defines
freshness. None establishes a required applicability contract for code branches,
deployed versions, product variants, customer entitlements or effective-time policy.
User-defined metadata can hold these fields, but there is no corresponding required
selection or refusal behavior.

**Counterexample:** a source and projection correctly describe an API at the newest
main commit. A worker is fixing a supported release branch where that API does not
exist. The projection is current and authorized, yet gives the wrong instructions.
Likewise, a newly published refund policy applies next month to one subscription
tier; using the latest head for today's different tier produces the wrong answer.

**Required decision:** distinguish publication revision, observation time, effective
time and applicability predicates. A coding profile identifies repository, exact
commit/workspace state and relevant dependency versions. A support profile resolves
product/version, audience/entitlement and policy effective time from authoritative
inputs. Missing dimensions yield an explicit unresolved applicability result, a
question, or the configured fallback. Domain adapters own the business-specific
fields; contextctl owns the declared predicates and delivery evidence.

**Acceptance:** two active branches, two product tiers and a future-dated policy
share a domain. Each consumer gets compatible evidence, even when another variant
was published more recently. A stale branch name, unknown entitlement or unresolved
cross-repository version cannot silently select the globally latest summary.

## O3 — The coding claim exceeds the specified retrieval integration

**Evidence:** PRD §4.1–4.3 emphasizes continuation. §9, lines 473–477, specifies
explicit records, relationships, filters and text search. §13, lines 628–639,
accurately describes today's caller-selected files and absent workctl integration.
The algorithm note's workloads emphasize interrupted tasks and corpus questions;
it has no required large-product change task with dispersed implementation evidence.

**Counterexample:** a worker resumes a payment change with a correct summary of
its previous edits, but never retrieves the serializer in another package, a
feature-flag default, or a migration ordering constraint. Its local tests pass.
Durable memory has preserved the worker's original incomplete understanding and
made it easier for the next worker to repeat it.

**Required decision:** specify a coding integration profile that can expand from
a task into relevant code, symbols, callers, tests, configuration and accepted
architecture decisions, using existing repository tools where appropriate. It
must support follow-up retrieval and visible missing coverage. Bind observations
about code and test results to the exact source/workspace, command, environment
and result evidence; invalidate learned advice when its scope no longer matches.
Treat source-linked summaries as navigation aids whose consequential claims can
be checked against code. Do not require a graph database or move testing and
patch execution into contextctl.

**Acceptance:** use a multi-package change with a dependency outside declared
touchpoints, a moved symbol, a previous failed approach that becomes valid after
a code change, and competing branches. Compare the same capable coding agent
with its native search/tools and maintained handoff against that agent plus
contextctl. Measure correct completed changes, cross-package regressions, time,
tokens and repeated mistakes; assess restart recovery separately.

## O4 — Policy delivery needs a decision and adoption contract

**Evidence:** PRD §4.5, lines 152–160, describes allowed statements, disclosures
and handoff; §6, lines 283–288, requires explicit conflict resolution; §8, lines
409–413, says a notification does not update the active prompt. The support fixture
at line 674 checks a new current read, not an already-running conversation or tool
action. §12 expressly acknowledges that consumer tools remain part of enforcement.

**Counterexample:** a bot reads a current general refund summary, misses an
applicable exception excluded by the source selector, then issues a refund after
the policy is revoked. The projection was structurally valid at its read snapshot.
No new read occurred, and storage correctly enforced every write permission.

**Required decision:** define which policy decisions are authoritative structured
inputs and which explanations may be generated. A support profile must declare
required policy sources, applicability inputs, exceptions, precedence and the
fallback when completeness cannot be established. Its adapter contract must define
when to refresh or revalidate before a consequential answer/action, and how to
handle a mid-conversation revocation. The support application or tool service owns
action authorization and any required action-time check; contextctl supplies the
versioned evidence. A bounded exposure window may be acceptable if explicitly
declared. Reading current context cannot guarantee later model compliance.

**Acceptance:** test an exception omitted from the general summary, conflicting
rules, an oversized required policy set, a policy change after retrieval but before
action, and a consumer unable to refresh. Each case yields the configured decision,
handoff or refusal, with the policy version used recorded at the actual action.
Include conversational explanations that are misleading despite valid citations.

## O5 — The bottom-up loop can manufacture apparent corroboration

**Evidence:** PRD §4.5, lines 162–171, requires independent operational or human
evidence and rejects repetition as proof. §10.1, lines 525–527, asks for evidence
and counterevidence. These are good requirements, but neither defines how a
consumer-generated report is linked to the context that caused it, nor how
derivative copies are kept from becoming apparently independent support.

**Counterexample:** one bad synthetic article reaches twenty bots. Their answers
become transcripts, a staff member copies an answer into a ticket, and a summarizer
imports the ticket as reference material. The next challenge sees bot reports and
human-authored text agreeing. All can carry valid source IDs while ultimately
depending on one unsupported claim. A popularity or proof-count threshold amplifies
the error, and a nominal human approval can accept the same circular evidence.

**Required decision:** record known evidence ancestry, originating case/event and
the consumed knowledge revisions where capture supports it. Preserve claimed facts,
contradictions and sources separately from accepted conclusions. Assessment must
distinguish independent corroboration, derivative copies and unknown independence;
unknown ancestry cannot count as verified independence. Accepting a correction
requires the target's validation rule, with access to counterevidence. Reimporting
a synthetic artifact cannot erase its known provenance or manufacture authority.

**Acceptance:** twenty reports copied from one bad answer plus one independent
contradiction must not become twenty independent confirmations. Re-import a
generated page through a human-managed source and retain known ancestry. Then
introduce a genuine operational correction and demonstrate that evidence diversity,
scope and verification affect disposition without overriding policy ownership.

## O6 — Publication does not close the customer-support correction loop

**Evidence:** PRD §4.5 and acceptance lines 675–676 cover grouping, approval,
invalidation and future answer revisions. Gardening has owners (§10, lines
562–566), but no support-specific challenge lifecycle connects reports to a named
case owner, disposition deadline, downstream adoption and resolution evidence.

**Counterexample:** agents report the same incorrect limit every day. A proposal
sits with an unavailable reviewer, or is accepted and delivered to a test channel
while the production bot keeps its pinned projection. The system shows successful
knowledge publication while customers continue receiving the same wrong answer.

**Required decision:** provide a challenge profile linking cases to a cluster,
owner, target authority, status, age, disposition and reason. Distinguish correction
accepted, projection published, active consumer delivery and outcome verified.
Define escalation when work is blocked and a reopening path when recurrence
continues. Case management can live in an external support system; its reference
and feedback contract must be explicit. Cross-customer synthesis must obey existing
privacy/disclosure rules, and lack of disclosure authority may block promotion.

**Acceptance:** duplicate reports, a false report, an absent owner, a rejected
proposal, a delayed production consumer and a persistent post-correction error
all reach visible dispositions. Measure time from first credible observation to
verified correction in the affected population, with unresolved cases counted.

## O7 — The value gates permit success through narrower or selected outcomes

**Evidence:** PRD §15, lines 700–721, already calls for fixed corpora, independent
checks, costs, uncertainty and preregistered margins. However, its utility gate is
improved recovery effort or cost against a plain handoff. That can pass while a
company knowledge base degrades, a large-product coding harness gains nothing,
or support shifts all difficult cases to people. The algorithm comparison's
evaluation paragraph controls retrieval settings but does not define longitudinal
knowledge-intervention evaluation.

**Counterexample:** the system refuses every difficult support question, lowering
observed policy violations among answered cases. Easy coding restarts save tokens
while cross-service changes regress. A projection generated using all later tickets
answers historical test cases well because it contains their future resolutions.
Aggregate retrieval or recovery metrics can hide all three failures.

**Required decision:** add a separate utility gate for each advertised application.
Use chronological source cutoffs and held-out future tasks; distinguish allowed
past resolution memory from leakage of the tested outcome. Compare consumer +
native tools against that same consumer + contextctl under controlled model/tool
settings. Include common operational RAG for support and code navigation for coding,
alongside the existing handoff baseline. Record all assigned cases, unresolved work,
abstentions, escalations, human minutes and delayed regressions. Separate framework
reliability, compression fidelity, retrieval utility and learning effectiveness.

**Acceptance:** preregister outcome-specific margins and time horizons before the
trial. Report cohort and hard-case results as well as aggregate results. An
always-abstain support system, an always-regenerate expensive KB and a memory
system trained on future evaluation resolutions must all fail the relevant gate.

## O8 — Extensibility is specified more clearly than a usable deployment

**Evidence:** PRD §1 promises reference configurations (lines 43–46), §5 permits
custom schemas, and §14 postpones connectors and scale work while grouping a large
set of prerequisites into stage A. Flowd's missing workflow capabilities are
honestly identified at lines 541–547. The draft leaves the three applications
without a defined minimum adapter/template/policy/evaluation package.

**Counterexample:** a team installs a correct generic store and workflow engine,
then must invent importers, source ownership, evidence rules, templates, debugging
views and all quality checks. The engineering and curator cost outweighs the saved
agent time. Another team configures the same primitives differently and gets
untraceable correction delays. Both deployments conform to the core PRD.

**Required decision:** specify minimal reference profiles for coding continuity,
a maintained company domain and support correction. Each declares supported inputs,
required adapter capabilities, schema/template versions, example rules, owners,
freshness/latency targets, failure behavior and acceptance fixtures. Keep these
configurations replaceable so the core remains general. Publish installation and
stewardship cost, and state which flowd extension each profile requires.

**Acceptance:** a team outside the implementation effort deploys one profile from
the documented inputs and completes its full outcome scenario. Measure setup and
ongoing operator effort. A profile that only demonstrates record CRUD cannot be
advertised as demonstrating autonomous improvement.

## O9 — Prior-art conclusions need tighter evidence boundaries

**Evidence:** `algorithm-prior-art.md`, lines 17–23 and 37, ranks systems as the
strongest/best inspected references for several functions. It correctly calls
itself desk research, but most links target mutable `main` or live documentation,
and the note has no per-system source revision or evidence confidence table.
Labels such as lower-cost remain architectural expectations without workload
measurements. Passing link checks establishes accessibility, not algorithm behavior.

**Counterexample:** an engineer selects a library because the row describes a
maintained projection or additive update algorithm. The installed release differs
from the documented branch, or the chosen backend/configuration takes a different
path. The table's relative ranking then becomes an unsupported implementation
assumption in contextctl's design.

**Required decision:** pin source versions for consequential algorithm claims;
identify documented, source-inspected, experimentally reproduced and inferred
evidence separately. Name default versus optional paths and state what the ranking
means: fit to a specified mechanism, not measured task superiority. Carry deletion,
concurrency, token-accounting and policy-boundary limitations into provider
conformance cases. Control model/embedding variables where configurable and report
necessary deviations; do not silently alter a system's intended algorithm merely
to claim identical settings.

**Acceptance:** reproduce one representative ingest/update/delete/retrieve/refresh
trace per candidate at a recorded version before selection. Independently record
which contextctl contract gaps remain. No provider's benchmark result counts as
proof of customer support, code change quality or organizational judgment.

## Previous review and scope boundaries

The current draft improves several previously reviewed points. Stable-prefix
compaction and the append-only tail exception now appear in §10.1 (R2); workflow
resource limits are clearer (part of R8); an authority envelope is named (part of
R4). These improvements are specification text, not proof of implementation.

The exact capture-coverage contract (R1), current-read visibility boundary (R3),
portable artifact prerequisites (R5), and stage ordering (R10) remain material.
Stage A still includes maintained projections while dependency invalidation is
listed in B and retention propagation in C (lines 652–655). A minimal implementation
must invalidate/withdraw maintained views from its first release, or explicitly
restrict that release to pinned/manual projections. Do not treat recommendations
in the research note as amendments already incorporated into the PRD.

The design has sound foundations worth preserving: immutable source revisions,
explicit authority distinct from derivation, expected-head publication, protected
template sections, JSONL with a stated crash contract, optional indexes and the
flowd/workctl ownership split. The review does not require contextctl to run code
tests, issue refunds, own customer cases or infer universal truth. It requires
explicit contracts with the systems that perform those actions, and evidence that
the resulting knowledge helps subsequent work.

## Minimum demonstrations for the three promises

| Demonstration | Full loop | Required evidence |
|---|---|---|
| Company-domain improvement | Imported evidence → maintained guidance → real use → observed failure → challenge → evaluated revision → later use | Better held-out decisions or lower repeated-error rate, no unacceptable authority/correctness regression, and total maintenance cost including people |
| Large-product coding | Task + exact workspace → repository discovery → proposed change → independent checks → captured results → compatible reuse across sessions/releases | Better completed-change outcomes or lower total effort against the same capable harness, with regressions, branch contamination and missing artifacts reported |
| Support two-way transfer | Applicable policy → delivered answer/action → discrepancy case → independent verification → authorized correction → consumer adoption → recurrence check | Policy compliance and factual correctness, resolution and escalation rates, correction latency, privacy boundaries and human effort across all cases |

The near-term credible claim is that contextctl can make knowledge maintenance and
agent continuity explicit, inspectable and governable. Each stronger improvement
claim should be enabled by its corresponding demonstrated profile and utility gate.
