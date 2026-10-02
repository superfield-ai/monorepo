# CCSD adversarial design review — 28 September 2026

**Reviewer:** Codex
**Review type:** adversarial specification and cross-document review; not a runtime penetration test or independent cryptographic certification.
**Baseline:** working-tree documentation on top of `863cc967b3b50aae88f33f10999d352b8ab74292`. Most of the reviewed design is uncommitted or newly added; reviewing that commit alone would not reproduce this assessment. The coverage inventory below fingerprints the files actually reviewed.
**Scope:** every existing Markdown document in the repository, including all design/ADRs, product requirements, harness design, plan, CI policy, documentation governance and the previous review. Rust crate stubs were inspected only to confirm implementation status.
**Disposition:** nine new findings: six High and three Medium. All were open at review time; see the [current disposition](#current-disposition--2-october-2026) for each finding's status. No implementation vulnerability has been experimentally demonstrated; findings identify contradictory contracts or missing security mechanisms with concrete failure cases.

## Assessment

Proceed with the harness-first approach, but use it to falsify the contracts below before treating them as stable implementation requirements. The most immediate issue is the policy combination algorithm: a straightforward reading permits a caller to evade a restrictive rule by asking for more authority. The most significant product gap is the lack of an ordinary production mode for static API keys. That would reproduce the limited-provider scope CCSD is meant to overcome.

The documents now correctly acknowledge host compromise, provider-specific expiry, trusted brokers, the limits of password delivery, and the difference between a local test and provider conformance. Those caveats resolve several earlier overclaims. They do not resolve object-version binding, request interpretation, durable emergency denial, or concrete recovery fencing.

The integrated-product goal is coherent: internal services may have different trust levels while sharing a distribution and interface. No finding below recommends making iron-proxy, Bitwarden, or another credential-management product mandatory.

High means a plausible authorization/containment failure or a major gap in the core product scope that must be resolved before the affected capability ships. Medium means a material trust-contract gap that must be resolved before its specific integration or release claim. These are design priorities, not CVSS scores.

## Findings

### AR-01 — High: a caller can escape tighter policy limits by making that rule stop matching

**Evidence:** [ADR 0004](../adr/0004-policy.md), lines 15–23, especially line 21. The rule schema includes limits, evaluation requires a fully satisfying allow, and the most restrictive limits apply only where several complete rules match.

**Failure case:** two allow rules cover the same principal/path/action. Rule A permits upstream lifetime up to 3,600 seconds; rule B permits at most 300 seconds. A 300-second request fits both. A 3,600-second request fails B, leaves only A as a complete match, and can pass. Requesting more scope can have the same effect if the restrictive rule is removed before combining constraints. The proposed “most restrictive” behavior is not defined independently of the value controlled by the requester.

**Impact:** an operator cannot safely express a narrower constraint on an otherwise permitted operation. Two reasonable implementations of the current text produce different authorization results. This is an ambiguous algorithm with a concrete unsafe interpretation, not proof that implemented code already takes that path.

**Required change:** define rule applicability using identity/resource/action selectors separately from constraint satisfaction. Choose explicit grant/constraint semantics, reject incompatible combinations, and define which rate buckets are charged. If allows are instead deliberately additive, remove the claim that overlapping rules narrow authority and provide a separate mandatory-constraint mechanism.

**Acceptance counterexample:** golden policy tests for overlapping lifetimes, scopes, delivery modes and budgets; increasing a requested value must not make an applicable restrictive constraint disappear. Test both ordering permutations and concurrent reservations.

**Gate:** M1 policy contract, before real grants.

### AR-02 — High: the tier model has no routine production path for a static paid-service API key

**Evidence:** [PRD](../prd.md), lines 45–51; [ADR 0002](../adr/0002-derivative-credentials.md), the reference-adapter and consequences sections; [testing design](../testing-design.md), “Integrated product and generality requirement” and A2; [architecture](../architecture.md), lines 65–71 and guardrail 1.

**Failure case:** a paid service issues one long-lived API key and has no derivative-token API. A team wants its CI and isolated agents to use that key without seeing it. Tier 0 is described as sandbox/static development; Tier 1 requires an expiring derivative; Tier 2 requires quorum for each operation. The available choices are to reject ordinary unattended use, mislabel the key as Tier 1, or invent a production Tier 0 behavior outside the documented model.

**Impact:** broad API support is blocked even though native proxy injection could serve this workflow. Introducing an informal exception would also conflict with the execution guard's derivative-only role and the blanket “no root key in disposable guards” invariant. A root API key injected by a guard is still a root credential, even if the child never receives it.

**Required change:** decide how production use of non-derivable credentials is represented. One option is a distinct brokered-static capability with explicitly trusted key-holding service, per-operation authorization, upstream scope, and honest non-revocable-copy risk. Keep custody/tier and issuance capability separate enough to represent this case. Define exactly which CCSD process sees the static key. Do not solve it by adding an external vault or falsely shortening the provider key's lifetime.

**Acceptance counterexample:** a synthetic paid provider supporting only a static key must work under a documented production policy, reveal no key to the agent, stop new brokered uses after local revoke, and still demonstrate that a copied real key remains usable until upstream rotation. Compromising the key-holding service must show its actual blast radius.

**Gate:** product/tier decision before claiming general provider support; include its fixture in M0.

### AR-03 — High: approval bytes do not require the exact resource version that the human approved

**Evidence:** [ADR 0001](../adr/0001-approval-protocol.md), lines 15–25; [architecture](../architecture.md), lines 43–47; [ADR 0007](../adr/0007-rotation-and-releases.md), lines 9–13. The approval envelope binds a target and payload hash, but no mandatory target secret version, key generation, or expected current-state hash is specified for read/export/rotation operations.

**Failure case:** an approver reviews an operation on `/team/key` when it refers to version 7. Before execution, another authorized operation activates version 8 without changing policy or roster epochs. A path-based executor rechecks the current policy/roster and acts on version 8. The signature is valid, but the resource differs from what was reviewed. “Operation-specific payload schemas” could prevent this, but the required binding is not presently stated or instantiated.

**Impact:** signed intent and executed state can diverge without breaking the cryptography. Policy mutations similarly need a mandatory expected-base binding and atomic compare-and-swap, not just a human-readable diff.

**Required change:** define schemas requiring immutable resource/key versions, expected prior state, and exact result/recipient semantics for every sensitive action. Reject a stale precondition or obtain a new approval. Also reconcile the restoration epoch introduced by ADR 0005 with approval/lease/share envelopes: the current approval array includes policy and roster epochs but no separate store incarnation. The existing requirement to invalidate pending requests on restore helps, so absence of this field alone is not proof of a replay exploit; its relationship must nevertheless be explicit.

**Acceptance counterexample:** approve one version, rotate/reimport the same path, then execute the old bundle. Race two approved mutations of the same base state. Restore into a new incarnation and replay pending bundles/share envelopes. Only the originally bound operation may execute, once.

**Gate:** M3 approval schemas; incorporate the state/version model in M1.

### AR-04 — High: authorization is not bound to an unambiguous upstream HTTP request

**Evidence:** [architecture](../architecture.md), lines 65–69; [testing design](../testing-design.md), E's HTTP steps 4–6 and E-04/E-09. The design constrains destination/method/resource and replaces declared authentication fields, but does not specify the canonical request representation or supported forwarding semantics.

**Failure case:** a hostile HTTP client supplies ambiguous authority, duplicate authentication fields, conflicting framing, or an encoded target that the policy layer and upstream interpret differently. The policy check approves one resource while the serializer/downstream sees another. Redirect/DNS tests do not cover differences between HTTP parsers or HTTP-version translation. This is particularly consequential for the endpoint exclusions used to prevent credential-reflection and key-creation operations.

**Impact:** a supported proxy could inject a credential into an operation that was never authorized, including an endpoint the adapter excludes from strong mode. The concrete exploit depends on parser/library choices; the specification currently supplies no invariant preventing it. HTTP request-smuggling risks from differing message interpretation are documented in [RFC 9112 §11.2](https://www.rfc-editor.org/rfc/rfc9112.html#section-11.2); authority handling is specified in [RFC 9110 §7.2](https://www.rfc-editor.org/rfc/rfc9110.html#section-7.2).

**Required change:** define one validated request object that drives authorization and reconstruction of the upstream message. Specify authority consistency, path/query normalization, duplicate-header handling, body framing/size limits, hop-by-hop fields, auth-field replacement, redirects, protocol upgrades and HTTP-version support. Reject ambiguity; do not authorize parsed fields then forward the original untrusted bytes. Specify body-dependent authorization for adapters whose operation is selected inside JSON/RPC payloads.

**Acceptance counterexample:** raw-wire clients, conflicting authority/framing, duplicate auth fields, encoded path separators, version translation and forbidden body-selected operations. The independent upstream observer must see exactly the authorized semantic operation or no request. Keep these cases alongside successful traffic so denying everything cannot pass.

**Gate:** M2 proxy and G-02 adapter contract.

### AR-05 — High: emergency denial can be lost on restart when storage is unavailable

**Evidence:** [architecture](../architecture.md), lines 45 and 77–79; [security design](../DESIGN.md), “Approvals and recovery”; [PRD P7](../prd.md#2-goals-and-acceptance-criteria); [ADR 0006](../adr/0006-monitoring.md), line 19.

**Failure case:** a shard's journal/audit disk is full or unavailable. An incident triggers an immediate local revoke/freeze, as the design allows even when auditing fails. The process reports or applies denial in memory, crashes, and restarts after space is freed. The last durable state still contains an active lease and no freeze. The documents do not say what prevents that authority from returning or distinguish a durable revoke from a temporary emergency stop.

**Impact:** P7's no-revival guarantee is not supported by the storage-degraded path. Simply ordering “revoke, then audit” does not fix the missing durable state.

**Required change:** define separate emergency-denial and durable-revocation outcomes. Provide a persistent fail-closed latch independent of the failed path, or a conservative restart rule that invalidates affected leases and requires explicit reconciliation before granting anything. If no denial can be persisted, keep the service stopped and never acknowledge durable revocation. Define how provider revocation status survives the same failure.

**Acceptance counterexample:** fill the journal, freeze/revoke, crash before persistence, free space, restart and replay an old handle. Repeat with monitor-triggered denial and provider unavailability. No old managed authority may revive; the report must accurately distinguish local denial and confirmed provider invalidation.

**Gate:** M1 recovery semantics; M4 incident integration.

### AR-06 — High: recovery promises fencing but supplies only a local writer lock

**Evidence:** [ADR 0003](../adr/0003-remote-identity.md), line 13; [ADR 0005](../adr/0005-sealing-and-recovery.md), line 36; [testing design](../testing-design.md), shard creation steps 4–8, D-05/D-07 and the rescheduling paragraph.

**Failure case:** the operator cannot reach old host A and restores the shard on host B. A later returns, or never actually stopped. A and B have different disks and can each acquire their local exclusive lock. A might still hold unsealed keys, provider authority and authenticated connections even if B has a fresh backend binding. Recording a new epoch in B's registry does not by itself revoke A's ability to act.

**Impact:** two cores can issue authority and produce diverging audit histories despite the single-writer invariant. This does not require implementing active-active replication; it occurs in the proposed manual disaster-recovery path.

**Required change:** define a recovery state machine that cannot activate B until there is verifiable fencing of A. Specify acceptable evidence—such as trusted infrastructure termination plus revoked instance/provider authority—and behavior when that evidence is unavailable. Distinguish prevention of future unseal from termination of already unsealed authority. If the product chooses manual physical fencing, make the operator dependency and failed-closed condition precise rather than claiming the local lock enforces the cross-host property.

**Acceptance counterexample:** partition A instead of shutting it down, request restore on B, then let A reconnect using cached authority. B must refuse activation without the required fencing evidence, or the enforced mechanism must demonstrably prevent A's future issuance. Report residual upstream credentials separately.

**Gate:** M5 shard provisioning/recovery, before D-05/D-07 can pass.

### AR-07 — Medium: audit shipping acknowledgements have undefined authority

**Evidence:** [architecture](../architecture.md), line 36 and lines 77–79. The shipper is described as able to delay/drop events, while acknowledgement age controls whether core continues granting access and the sink is expected to acknowledge durable retention.

**Failure case:** a compromised or buggy shipper discards events and reports successful acknowledgements with fresh timestamps. If core trusts those messages, its 60-second unshipped-data bound never triggers. Alternatively, replay an old valid acknowledgement to refresh the apparent shipping health of a newer stream or shard.

**Impact:** the shipper's actual authority includes suppressing the fail-closed audit condition, beyond the stated delay/drop role. Write-only storage credentials do not authenticate receipts back to the networkless core.

**Required change:** choose and document the trust boundary. Either classify the shipper as trusted for retention claims and adjust the threat model, or require independently verifiable receipts/checkpoints bound to store ID, stream epoch, sequence, record hash and freshness. Explain who signs/verifies them for the selected sink and how acknowledgement state advances monotonically. An independent verifier alarm is useful but is not the same as core enforcing the retention deadline.

**Acceptance counterexample:** a transport that lies, replays a receipt, supplies another shard's receipt, or acknowledges a non-retained object must not advance protected acknowledgement state. If the shipper is deliberately trusted, demonstrate this compromise consequence and the independent detection path explicitly.

**Gate:** M5 audit sink/verifier integration.

### AR-08 — Medium: CI run-wide budgets are required by tests but absent from the policy identity contract

**Evidence:** [testing design](../testing-design.md), B-CI-05 and “Cost and abuse controls”; [ADR 0004](../adr/0004-policy.md), lines 15, 19 and 23; [ADR 0003](../adr/0003-remote-identity.md), line 15.

**Failure case:** a matrix job or retry receives distinct principals/sessions. Each stays inside its own principal/rule token bucket while the combined execution exceeds the promised run-wide limit. A self-supplied common run ID could instead let one job drain another job's budget or select a fresh bucket on every request.

**Impact:** B-CI-05 can be “implemented” in the test controller without the product enforcing the claimed aggregate boundary. This concerns operation budgets, not a universal monetary cap; the existing warning about provider billing limits is correct.

**Required change:** define an authenticated budget scope and lifecycle for repository/workflow/run/attempt/shard, with precise treatment of retries and matrix jobs. Gateway claims must bind the scope; callers cannot choose it. Specify atomic aggregate and local charging, persistence, resets and refunds. Extend the shared policy/identity schema rather than adding an issuer-specific bypass.

**Acceptance counterexample:** parallel matrix sessions and retries with distinct principals must share the intended aggregate limit across restarts. Forged run IDs and another repository's claims must not select or debit that bucket. Observe actual upstream counts independently of the runner's own limit.

**Gate:** protected CI identity adapter, before B-CI-05 support.

### AR-09 — Medium: cloud sealing has no component placement consistent with the networkless-core boundary

**Evidence:** [architecture](../architecture.md), component ownership table and guardrail 1; [ADR 0005](../adr/0005-sealing-and-recovery.md), lines 13–15; [PRD](../prd.md), deployment constraints. Cloud KMS is a proposed backend, while core owns KEKs, has no network connection path, and the provider broker receives no KEK.

**Failure case:** an implementation invokes a KMS unseal API from core and introduces network/TLS/response parsing there. Moving that call to the existing provider broker may instead hand plaintext wrapping-key material to a component expressly documented not to receive a KEK. Neither choice is represented in the component/trust table.

**Impact:** a sealing integration can silently expand the trusted computing base or break an architectural invariant. This does not block the offline software backend or every possible hardware-backed implementation; it blocks claiming the cloud path fits the current architecture without a design decision.

**Required change:** specify a CCSD-owned trusted seal helper with explicit plaintext custody and authenticated IPC, a non-exportable remote-operation design with its own contract, or a deliberate revision of core's network rule. Define bootstrap credentials and shard-scoped backend permissions, not merely the abstract `SealBackend` methods. Ordinary KMS use remains optional operator infrastructure, not an external credential-manager requirement.

**Acceptance counterexample:** trace which processes hold KEK plaintext and open network sockets during unseal; inject forged/replayed backend responses and cross-shard context; deny backend access and prove there is no software fallback. Test the declared helper-compromise consequence.

**Gate:** M5 qualification of a cloud seal backend.

## Coverage of the complete documentation set

Every document listed below was reviewed, including documents with no new standalone finding. The previous review was treated as historical plus a current disposition appendix, not as a current normative specification. Hashes identify reviewed working-tree contents; line references above refer to this snapshot and may move after edits.

SHA-256 prefixes below are 16 hexadecimal characters; they identify this review snapshot, not release signatures.

| Document | SHA-256 prefix | Coverage / disposition |
|---|---|---|
| [README.md](../../README.md) | `96644b1a47599fba` | Product scope, integrated distribution, status, license; AR-02 and sequencing observation. |
| [docs/CI.md](../CI.md) | `dd4555d2b7b36f14` | Docs/source policy, real versus simulated checks, release evidence; AR gates and coverage observation. |
| [docs/DESIGN.md](../DESIGN.md) | `48ac0841d68f6efd` | Threat model, controls, residual risks, agents/shards; AR-05–AR-07 and explicit accepted limits. |
| [docs/adr/0001-approval-protocol.md](../adr/0001-approval-protocol.md) | `04fb8196abe0cd36` | Canonical signatures, enrollment, expiry and replay; AR-03. |
| [docs/adr/0002-derivative-credentials.md](../adr/0002-derivative-credentials.md) | `0ca39c574fbe3c55` | Mint/revoke contract, provider authority, TTL and static-key gap; AR-02. |
| [docs/adr/0003-remote-identity.md](../adr/0003-remote-identity.md) | `cb3b312576b0e3c0` | Gateway trust, SVID updates and store ownership; AR-06/AR-08. |
| [docs/adr/0004-policy.md](../adr/0004-policy.md) | `c932ba6ec39e1d17` | Matching, constraints, budgets, mutations; AR-01/AR-08. |
| [docs/adr/0005-sealing-and-recovery.md](../adr/0005-sealing-and-recovery.md) | `646b5d3c7d3da648` | Custody, bootstrap, restoration, migration and backend ownership; AR-03/AR-06/AR-09. |
| [docs/adr/0006-monitoring.md](../adr/0006-monitoring.md) | `b69fc14d09659965` | Adapters, bounds, cursor/incident commit and denial; AR-05; health-pause observation. |
| [docs/adr/0007-rotation-and-releases.md](../adr/0007-rotation-and-releases.md) | `57d44ce0514b8aac` | Rotation states, overlap, release trust and rollback; AR-03 state-change interaction; no additional standalone finding. |
| [docs/adr/README.md](../adr/README.md) | `6217958d5a0aa2c5` | All seven records and proposed/accepted process; no new standalone finding. |
| [docs/adr/template.md](../adr/template.md) | `496e82c776d8333e` | Required contract, validation and evidence structure; no new standalone finding. |
| [docs/architecture.md](../architecture.md) | `3342a0ddaf503ffe` | All components, protocols, state, audit and guardrails; AR-03–AR-07/AR-09. |
| [docs/code-reviews/2026-09-18-200107-nemotron-3-ultra.md](../code-reviews/2026-09-18-200107-nemotron-3-ultra.md) | `2c29cb5da1039ca3` | Entire historical review plus all 13 current dispositions; specification responses are not semantic or implementation closure. |
| [docs/plan.md](../plan.md) | `bfd26ebc8af471f3` | M0–M6, dependencies, support claims and deferrals; resolution gates and README mismatch. |
| [docs/prd.md](../prd.md) | `f98825699be46741` | All P1–P10, tier/scope/deployment claims; AR-01–AR-06, AR-08/AR-09. |
| [docs/testing-design.md](../testing-design.md) | `c9e19fe3d6bb2a59` | All A–E/G scenarios, M0, observations and gates; AR-02–AR-08 and coverage observation. |

## What remains correct or explicitly bounded

- The design separates a seamless CCSD product from its internal process boundaries and does not require iron-proxy or Bitwarden.
- A compromised core host, malicious quorum, and copied upstream credential are explicitly outside several containment claims. Re-listing those acknowledged limits as newly discovered bugs would be misleading.
- The harness includes unsafe controls, service-side observations, real protocols, separate-host tests, unsupported/error outcomes and live conformance gates. These are sound mechanisms; AR-01 through AR-09 add missing counterexamples.
- The agent suite correctly rejects treating fd/passfile delivery to hostile code as password secrecy, recognizes reflected credentials, and distinguishes token hiding from prevention of billable abuse.
- Independent signatures are distinguished from Shamir custody and threshold signing. Hardware validation remains open rather than being presented as a completed capability.
- ADR 0006 bounds normalization and accounts for source gaps. ADR 0007 distinguishes minting from root rotation and defines unknown external outcomes. No additional standalone finding was identified in those particular decisions during this pass.
- The ADR index/template and prior-review disposition distinguish Proposed, specified, implemented and validated. The old review's “specified” statuses should not be read as closure of this review's semantic findings.

## Additional cross-document observations

These are not counted among the nine findings:

1. **README sequencing is stale:** it calls the Linux development workflow the first milestone, while the plan makes harness construction M0. Change the README to call that workflow the first product milestone.
2. **A separate recovery-incarnation identifier needs a cross-schema decision:** approval bytes, lease state, seal bindings and audit stream epochs use different epoch vocabulary. Resolve it with AR-03/AR-06; do not assume all fields named “epoch” have the same meaning.
3. **Freeze versus degraded-source pause needs distinct state names:** ADR 0006 pauses mandatory-source sessions until healthy while forbidding automatic unfreeze. Define resumable health pauses separately from incident freezes requiring authorization.
4. **Coverage gates should become data in M0:** prose maps suites to milestones, but the runner still needs a versioned required-case inventory recording real versus simulated boundaries. Test removal of a required case and injected `unsupported`/`infrastructure_error` results so a subset cannot accidentally appear as a complete release gate. This strengthens an already stated requirement; it is not evidence of a current CI bypass.
5. **Same-agent self-review:** the reviewer also drafted much of the baseline in this session. This adversarial pass is useful but cannot satisfy the documents' independent security/cryptographic review gates.

## Recommended resolution order

1. Make AR-01 and AR-05 deterministic M0 counterexamples; settle their state/policy contracts before M1 code uses them.
2. Resolve AR-02 as a product/custody decision. Include a provider with only a static key in the early harness so generality is tested directly.
3. Freeze approval resource/state bindings for AR-03 and the HTTP authorization/serialization contract for AR-04 before M3/M2 respectively. Do not code generic placeholders and infer their security semantics later.
4. Before protected CI, specify the run identity and budget aggregation in AR-08.
5. Before hardened shard deployment, resolve fencing, receipt trust and the seal-helper boundary in AR-06/AR-07/AR-09 with real multi-host/backend tests.

M0 work is not blocked wholesale by these findings. It should encode the counterexamples and report unsupported product behavior honestly. Mark a finding closed only with updated owning documents and appropriate executable evidence once implementation exists; a new paragraph alone does not demonstrate containment.

## Review validation

This pass used document inspection, cross-document reasoning, crate-stub inspection and primary HTTP standards. It did not execute security exploits, contact paid providers, use hardware keys, or run a product test suite. The review document's local links and referenced files were checked, and whitespace validation was run. Original design files were not rewritten as part of this review.

## Current disposition — 2 October 2026

The feature record that commissioned this pass counts seven open High findings. This review records six High findings (AR-01–AR-06) and three Medium. AR-07 is the seventh finding in sequence and is closed here as well, because the durable-denial design for AR-05 depends on the audit receipt deadline being real; its severity stays Medium as recorded above. AR-08 and AR-09 remain open Medium findings and are outside this disposition.

"Closed in design" means the owning documents now state one unambiguous contract with a named executable gate. It does **not** mean implemented, independently reviewed, or validated: every ADR remains Proposed, no crate contains the mechanism, and each row names the milestone whose evidence must exist before the capability ships. A written owner-approved exception would appear in this table as `Exception approved by <owner> on <date>` with its rationale; none was needed.

| Finding | Status | Owning documents | Decision recorded | Executable gate |
|---|---|---|---|---|
| AR-01 | Closed in design | [ADR 0004](../adr/0004-policy.md); [architecture §3](../architecture.md); [DESIGN.md](../DESIGN.md) | Rules apply by selectors only; constraints never select; all applicable allow rules intersect; incompatible intersections rejected at compile and apply time; `constrain` rules for narrowing; all-or-nothing budget charging across every applicable bucket | M0 golden counterexamples and monotonicity property; M1 before any real grant |
| AR-02 | Closed in design | [ADR 0008](../adr/0008-brokered-static-credentials.md); [PRD §4](../prd.md); [architecture §1/§4](../architecture.md); [ADR 0002](../adr/0002-derivative-credentials.md); [testing design A2/G-02](../testing-design.md) | Issuance capability (`derivative`/`static`) separate from tier; production `brokered-static` delivery through a trusted per-provider static-key broker that is the only process besides core to see the key; non-revocable-copy exposure always reported; no guard-side delivery of static keys in production | M0 static-key-only fixture (A-API-06); M2 proof on the HTTP slice |
| AR-03 | Closed in design | [ADR 0001](../adr/0001-approval-protocol.md); [ADR 0010](../adr/0010-denial-durability-and-fencing.md); [ADR 0005](../adr/0005-sealing-and-recovery.md); [architecture §2](../architecture.md) | Signed array carries `store_incarnation`, `target_version` and `expected_base_hash`; payload schemas fix result and recipient semantics; execution is a compare-and-swap in the consumption transaction returning `stale_precondition`; one incarnation vocabulary across approvals, leases, share envelopes, seal bindings and audit epochs | M1 state model; M3 approve-rotate-execute, racing mutations and incarnation replay cases |
| AR-04 | Closed in design | [ADR 0009](../adr/0009-proxy-request-contract.md); [architecture §4](../architecture.md); [testing design A2/G-02](../testing-design.md) | One validated request object drives authorization and reconstruction; authority consistency, path normalization, duplicate-header, framing, hop-by-hop, authentication replacement, redirect, upgrade, version and body-selected-operation rules; ambiguity rejected and audited; original bytes never forwarded | M2 raw-wire observer cases (A-API-07) with a success path in every run; G-02 per adapter; M1 fuzz smoke |
| AR-05 | Closed in design | [ADR 0010](../adr/0010-denial-durability-and-fencing.md); [architecture §5](../architecture.md); [DESIGN.md](../DESIGN.md); [ADR 0006](../adr/0006-monitoring.md); [PRD P7](../prd.md) | `emergency_stop` versus `durable_revocation`; preallocated denial latch independent of journal and spool; `stopped` state when the latch cannot be written; unclean restart invalidates every active lease until reconciled; provider status derived on reconciliation and never overstated; `source_paused` distinct from freeze | M1 full-disk, crash, restart and replay cases; M4 monitor-triggered denial |
| AR-06 | Closed in design | [ADR 0010](../adr/0010-denial-durability-and-fencing.md); [ADR 0003](../adr/0003-remote-identity.md); [ADR 0005](../adr/0005-sealing-and-recovery.md); [testing design D-05/D-07/D-11](../testing-design.md); [PRD P7](../prd.md) | `requested → fenced → verified → activated`; activation needs both prevention of future unseal (backend rebinding, provider and gateway identity revocation, registry incarnation) and evidence that unsealed authority is terminated or expired; explicit manual-fencing attestation; `unfenced_activation` exception recorded and unavailable in hardened mode; no implicit activation | M5 partition-then-restore (D-11) before D-05/D-07 can pass |
| AR-07 | Closed in design | [ADR 0011](../adr/0011-audit-receipts.md); [architecture §1/§5](../architecture.md); [DESIGN.md](../DESIGN.md) | Shipper not trusted for retention; signed receipts bound to store ID, incarnation, stream epoch, sequence and record hash, verified by core against a pinned issuer key; monotonic acknowledgement; receipt issuer is the sink or the independent verifier with a stated compromise consequence; development-mode shipper trust declared | M5 lying, replayed, cross-shard and non-retained receipt cases (D-12) |

Of the additional cross-document observations, the epoch vocabulary (2) is resolved by `store_incarnation` in ADR 0010 and the freeze/pause distinction (3) by `source_paused` in ADR 0006 and ADR 0010. Observations 1, 4 and 5 are unchanged.

### Validation of this disposition

`scripts/check-ccsd-design-findings.sh` asserts that every High finding in this review has a row here whose status is either "Closed in design" with owning documents that exist and reference the finding, or an owner-approved exception naming its approver and date; `tests/ccsd-design-findings-selftest.sh` proves the check fails on a missing row, an unapproved exception, a dangling owner link and a document that drops its reference. That check validates the documentation contract only; it is not evidence that any mechanism works.

