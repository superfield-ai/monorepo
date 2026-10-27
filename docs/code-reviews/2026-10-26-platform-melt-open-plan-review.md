# Platform, Melt, and the open plan: holistic review

Date: 26 October 2026. Repository snapshot: `2efd95359639636f2e1046b520db3022c2cffabf`.

Scope: Platform's five canonical product documents; Melt's README, product plan, architecture, engineering plan, decisions, relevant HTTP/UI/deploy/runtime/scheduler designs, conformance ledger, and all three September code reviews; the twelve runtime architecture chapters and their October adversarial review; the relevant FastEnv, CCSD, Blueprint, and CI contracts and selected implementation paths. All **44 nonarchived feature records** in `~/superfield/monorepo.plan/features/` were examined, with archived prerequisites consulted where their actual delivered scope matters. The earlier conversational count of 43 was incorrect; this snapshot contains 44.

Method: document and source inspection, YAML dependency traversal, and targeted checks of historical findings against current source. No runtime tests, defeat runs, benchmarks, deployments, or provider calls were executed. A proposed failure case below is a review argument, not a reproduced exploit. This report records review findings and proposed plan amendments; the forgectl plan remains the only tracker. No plan records were changed.

## Judgment

| Question                  | Assessment                                                                                                                                                                                                                                                                                                                                                                            |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Are the features correct? | The revised runtime direction is mostly correct. Several older features contradict current decisions, and some security and product requirements have no corresponding implementation criteria.                                                                                                                                                                                       |
| Are they sufficient?      | No. Completing the listed work does not yet establish the complete Platform customer workflow or Melt's broader requirements. Important integration and release obligations can fall between features.                                                                                                                                                                                |
| Are they achievable?      | The bounded single-organization runtime and its staged migration appear achievable. The current large handoffs are unsuitable for predictable autonomous completion. Protected execution, hard storage bounds, actual image compatibility, recursive containment, and model quality still require concrete evidence or decisions. No defensible delivery date follows from this plan. |

The strongest parts are immutable incarnation identity, explicit unknown outcomes, preparation before credential activation, destination-level effect deduplication, controller fencing, honest provider refusals, and preservation of existing consumers until replacement evidence passes. The revised design directly addresses the fourteen October adversarial findings. The principal remaining problem is connecting those contracts to working products and executable acceptance.

The active dependency graph has **no missing dependency IDs and no cycles among active features**. That is a useful structural result. It does not establish that all necessary dependencies are present. One dependency resolves to a `wontfix` item (`blueprint-import-retire-old-repo`); ctl deliberately counts that outcome as done (`ctl/crates/core/src/model.rs:16`), so this is not a broken dependency.

## Findings

### F1 — High: Platform's service execution lifecycle is missing from the implementation plan

**Evidence:** `platform/src/requests.rs:16` explicitly says Platform records requests but does not execute them. Its schema at line 61 has queued/running/succeeded/failed states, but no cancellation outcome. `platform/tests/service_requests.rs` tests result discovery by inserting an artifact row directly. `platform/docs/onboarding.md`, “Filing a request,” confirms that nothing advances a request past queued. The open Platform work consists of audit integration, the expert model, and acceptance features. There is no explicit implementation feature owning CI/task/deployment dispatch and the shared execution lifecycle.

**Consequence:** a task can have a correct runtime and still remain queued forever in the product. An acceptance feature would have to invent dispatch, execution ownership, recovery, cancellation, result storage, and artifact delivery. The generic runtime acceptance can pass by driving a runtime directly without proving that a customer's public API request ever reaches it.

**Required amendment:** give the Platform request executor explicit ownership and criteria before its acceptance gate. Cover authenticated dispatch from a durable source snapshot; retry/restart reconciliation by request and runtime incarnation; status and cancellation; authorized artifact retrieval and retention; and an observable terminal outcome. Prove the path from an actual `POST /v1/tasks` or CI request through useful work to a retrievable artifact. Delete or move the source ref after submission and prove that an accepted request retains its exact source. Couple execution to the existing billing gate and idempotent usage ledger, with quotas checked before expensive work. Request-record idempotency alone proves neither execution idempotency nor billing integration. This is not a claim that an unused queued record currently incurs a charge.

### F2 — High: release acceptance does not depend on its actual prerequisites

**Evidence:** `platform-tasks-ci-acceptance.yaml:14` depends only on four archived features: service requests, the Platform flowd lane, the older FastEnv workspace seam, and job telemetry. Its transitive closure contains **zero active features**. Its handoff still discusses the old eBPF/design blockers. It does not wait for native service integration, the CI backend, monitored credentials, the independent deadline mechanism, or applicable protected evidence.

Separately, `melt-runtime-credential-orchestration` and every downstream native-default/Platform/agent cutover lack `ccsd-proxy-transport-and-monitor` in their dependency closure. That real proxy feature is ranked 1,000,000 despite being essential to the promised proxy mode. Its absence is confirmed in `ccsd/docs/architecture.md:108`: the broker path has no process, socket, TLS, child network isolation, or real provider.

**Consequence:** dependency readiness can select work whose test plan cannot pass without building unlisted prerequisites. Leaving the proxy late also conflicts with priority inheritance once its real consumers are recognized.

**Required amendment:** attach product dispatch, the actual selected task/CI profiles, signed protected execution, native lifecycle/deadline/storage/credential evidence, and actual isolation acceptance to Stage 4. Add the real proxy dependency before monitored credential acceptance and inherit the consumer's priority. The GitHub App wire adapter is a separate path: the existing static-key broker contract does not require it. Require it only where an advertised provider profile promises derivative GitHub credentials. Keep single-organization acceptance distinct from the later multi-organization VM gate.

### F3 — High: merged prerequisites leave integration work without an explicit completion owner

**Evidence:** the implementation matrix in `crates/fastenv/docs/service-seam.md:259` distinguishes libraries from the absent native service. Specific gaps remain:

- The authorized cache uses `FixtureSource`; there is no implementation against the real registry, no descriptor wire transport, and no mapping from socket-grant identity into the registry authorization request (`service-seam.md:578`). Both registry/cache prerequisites are already archived.
- The wire backend refuses streaming events and logs (`crates/fastenv/src/backend.rs:1225`). Its bounded in-memory stream type is not a wire implementation.
- The merged worker registration feature did not implement authentication of API callers or the wake transport (`melt/docs/design/scheduler.md:66` and `:71`).
- The merged Docker backend's `local-app` profile is incomplete. It refuses files, networking, logs, and other operations needed by real app profiles (`service-seam.md:809`).
- The conformance catalog still assigns uncovered cases to archived cache/Docker features (`service-seam.md:532`). An owner name in a catalog is not an active completion task.

**Consequence:** `fastenv-seam-services` and `melt-scheduler` inherit substantially more work than their apparent integration scope. `melt-deploy-compose-ramp` can finish a converter while lacking a backend that can run its supported networking/volume/file subset.

**Required amendment:** explicitly assign the registry transport and live authorization bridge, native client/server streams, authenticated worker API and wakes, Docker supported app subset, and real-provider conformance cases. Reopen or add narrowly bounded owning work in the plan; update the conformance catalog to name those active owners. Require one real cross-process path and its failure case for each integration. Preserve the useful library work without treating it as proof of the absent service.

### F4 — High: the nesting features do not cover the confirmed containment contract

**Evidence:** `crates/fastenv/docs/prd.md:95` requires recursive containment and parent-owned lifetime rather than a sibling with a parent label. Lines 123–153 require independently enforced parent authority, containment even after an incorrectly approved child request, and a durable policy-tightening transaction. `docs/technical/fastenv-nesting.md:135` gives the corresponding child/grandchild and fault-injection cases.

The same PRD and runtime chapters also say sibling placement versus native nested scopes remains undecided. `runtime-sibling-placement-decision` records a future answer, while `ctl-nested-containers-via-fastenv` primarily specifies attenuated launch grants, shared budgets, and cleanup. Its test plan covers nested database/mail fixtures and a removed check; it does not explicitly require recursive namespace containment, independent parent-policy reconstruction, or fencing/verification of policy tightening.

**Consequence:** a sibling-service mechanism could meet its own listed criteria while failing the native nesting product requirement. An allowlist and kernel rules generated from the same wrongly approved request do not establish the independence the PRD requires.

**Required amendment:** reconcile the internally inconsistent canonical decision state without inventing owner approval. Then specify and prove a three-level containment prototype, independently sourced parent resource authority, child/grandchild escalation attempts, and revocation while spawning or running. If bounded sibling services remain a supported separate operation, name their actual semantics and do not count them as native recursive containment. Keep payload namespace denial until its design is explicitly amended.

### F5 — High: connected-descriptor transfer leaves a gap in the peer-bound token claim

**Evidence:** `docs/technical/runtime-architecture/09-security.md` says a copied token must fail from another process/incarnation and rejects transferable connection capabilities. `crates/fastenv/src/socket_grant.rs:244` pins the original connection peer. `StreamPeer::now` at line 302 re-observes that pinned process, not the sender of each request. `crates/fastenv/docs/service-seam.md:454` expressly acknowledges that passing both the connected descriptor and token retains the holder's peer identity.

The Linux [unix(7) manual](https://man7.org/linux/man-pages/man7/unix.7.html) confirms that `SO_PEERCRED` reports credentials captured at connection creation. It separately documents per-message sender credentials through `SO_PASSCRED`/`SCM_CREDENTIALS`.

**Consequence:** the library's documented limitation is narrower than the canonical peer-binding promise. Tests using a fake peer or a new connection do not settle use through a transferred live connection. This finding does not claim that any protocol can stop an authorized holder deliberately acting as a proxy for another party.

**Required amendment:** make the exact protection boundary explicit and add a real cross-process descriptor-plus-token transfer test while the original holder remains alive. If the contract requires identifying the actual sender, select a transport/framing mechanism that verifies it and binds it to enrollment. Otherwise seek an explicit canonical amendment accepting holder-mediated delegation. Assign this work before delegated CI or agent profiles can be accepted.

### F6 — High: ordinary CI does not run the new FastEnv regression suites

**Evidence:** `ci/select-packages.sh:22` builds the allowed package universe. It includes Platform, Melt, CCSD, anomaly, ctl, and selected other packages, but excludes FastEnv. `ci/skips.tsv:35` explicitly says FastEnv is not a CI package. The admission, journal, socket-grant, and layer-cache tests live in that package. Selected Melt conformance/Docker tests call some FastEnv library paths; that does not run FastEnv's own unit/integration tests. `CI_FULL=1` selects all packages in this allowed universe, not every workspace package.

**Consequence:** a green merge run can omit the precise regression tests for the authority/state mechanisms on which the migration depends. The protected grant-host release feature is needed, but its eventual execution does not supply continuous regression coverage for tests that ordinary CI could already run.

**Required amendment:** add the runnable FastEnv contract/state-machine/security-library tests to ordinary CI and retain explicit prerequisite handling for actual grant-host tests. Check that the selected package/test record proves those suites executed. Keep the protected host lane for the isolation claims Docker cannot establish. This is a repository CI coverage gap; a change to forgectl itself is not established by this review.

### F7 — High: broader Platform requirements have fallen out of the open plan

**Evidence:** Platform's PRD makes projects the basic unit and requires the company interface, scoped catalogs, publication authority, and audience roles. `platform/docs/architecture.md`, “Tenants and Git ingress,” explicitly says projects do not exist yet. `platform/docs/ui-scheme.md:3` says Platform does not host Chord or Vamp. The API catalog remains proposed. Source searches find no Platform implementation of that catalog/publication lifecycle.

`platform/tests/stage5_surface.rs` exercises a Chord service and Wham adapter in a test fixture; it does not provide Platform's stored surface versions, browser sessions, preview/publication/revocation routes, or authorized catalog. `platform/tests/stage5_hosting.rs:16` also says deployed telemetry is tested through an in-process library because `melt deploy` does not wire that sink. The encompassing hosting/UI acceptance feature is archived. None of the open Platform features explicitly owns these remaining product implementations.

**Required amendment:** map each PRD requirement to actual implementation, its externally visible acceptance, or an explicit deferred scope. Restore ownership for projects/service enablement, the company catalog and surface lifecycle, and deployed telemetry access/retention. Treat the existing integration fixtures as useful evidence for their actual scope. Do not let hosting Platform itself stand in for the complete customer application-hosting product.

### F8 — High: historical Melt review findings still need explicit disposition

**Evidence:** the September reviews correctly preserve later remediation in the full review's checklist. They must not be read as a claim that every original finding remains open. However, two concrete reviewed defects are still visible in current code:

- `cli-15`: `melt/crates/melt-cli/src/main.rs:279` constructs operator identity and cutover scopes from caller environment variables and treats a terminal as evidence of a human. `melt/docs/blockers.md`, “Runbook operator identity,” still defers authentication to an HTTP layer that now exists.
- `auth-1`: `melt/crates/melt-auth/src/support_recovery.rs:255` returns the enrollment grant to the approving caller; `finish` also returns it. `recovery_flow.rs:395` consumes it using grant ID and user ID without binding it to a distinct recovering device/key. The old review identified exactly this recipient-binding problem.

The current 44 open features do not own either repair. These are library/runbook security gaps, not proof that Platform's separate CCSD browser recovery currently exposes the same path.

**Required amendment:** reconcile original review IDs against code and the plan, recording repaired, superseded, deferred, or still-open dispositions with evidence. Give the surviving authorization defects explicit owners and acceptance before claiming the affected production guarantees. Extend the inventory to the other unchecked findings rather than assuming that an archived remediation batch closed them all. Melt's ledger still has 852 pending rules out of 1,372; that is evidence of remaining scope, not 852 independent implementation tasks or a meaningful completion percentage.

### F9 — Medium: two open features directly retain superseded requirements

**Evidence:** `ci-merge-runs-select-by-symbol-graph.yaml:21` requires the nightly full run as its backstop. `docs/engineering-strategy.md:384` records the 25 October owner decision to remove that backstop. Its shadow comparisons and explicit owner activation gate remain useful and can operate without silently restoring a schedule.

`fastenv-ebpf-program.yaml:17` still makes a real guest eBPF program and project-VM isolation its criteria. Its own handoff records the contradiction and missing privileges/toolchain decision. FastEnv's PRD makes BPF an optional extension and prohibits it in core. Its VM unit is now an organization, not a project.

**Required amendment:** rewrite symbol-selection acceptance around the current approved validation policy. Keep eBPF out of core readiness; obtain a disposition for an optional `fastenv-ext-ebpf` scope or remove the obsolete obligation through the plan. Do not manufacture either owner answer during implementation.

### F10 — Medium: the scheduler and benchmark do not yet close the whole background-compute requirement

**Evidence:** the runtime premise requires scheduled and event-driven specialized work. The open `melt-scheduler` criteria cover queue-driven capacity, fencing, drain, and restart. Its prerequisite worker API still lacks the transport noted in F3. `docs/technical/runtime-architecture/06-scheduler.md:5` names cron/webhook/database-event adapters, but the open plan assigns no explicit adapter implementation. Queue scaling is not itself production of scheduled tasks.

`runtime-efficiency-bench` is a substantial improvement: it measures full useful-work latency and idle/shared costs. However, it does not depend on credential orchestration even though its defeat case delays credentials, and it specifies attempts where the testing chapter asks for 1,000 successful samples plus failures. A finite benchmark cannot establish a useful p99 if almost all attempts fail.

**Required amendment:** either scope the first release explicitly to already-enqueued jobs or assign durable scheduled/event admission, including restart/catch-up, duplicate notification, and timezone semantics where applicable. Specify which benchmark conditions require credentials, give them real prerequisites, and require sufficient successful samples while reporting every failed/censored attempt. Keep power savings unproven until measured, as the current plan already says.

### F11 — Medium: the expert model is a research program compressed into one implementation feature

**Evidence:** `platform-expert-model.yaml:17` asks for distillation, architecture evaluation, tenant policy verification, and Dave migration. Its only concrete negative test excludes one finding without training rights. `blueprint/docs/research-program.md:70` already requires reviewed family-grouped held-out data, multiple baselines, retrieval ablations, calibrated false-allow/risk gates, and separate coding-agent evaluation. It also says numerical gates must be set before tuning. Producing some labelled audit findings does not establish any of these prerequisites.

`platform-blueprint-audit` has a reasonable deterministic starting point, but its criteria omit important complete-result fields from PRD P3: immutable Blueprint release in each stored result, evaluated versus unevaluated coverage, and durable execution provenance. “Model-assisted findings are reproducible” needs a definition of the pinned inputs/settings and tolerance; exact text equality is not a generally sufficient product definition.

**Required amendment:** keep deterministic audit integration as a bounded feature with truthful coverage, tenant authorization, tool/rule/source provenance, and durable results. Separate consented dataset preparation, reviewed evaluation/thresholds, baseline serving, any justified tuning, and the gated Dave switch. Reuse the existing research gates. A rule citation is not evidence that the recommendation is correct, and a rights boolean alone is not the full provenance of a training example.

## Feasibility and execution shape

The architecture has no demonstrated fundamental impossibility for a bounded single-host service. It does have several mechanisms that need early feasibility evidence: rootless TCP ingress/relays under the exact host grant; a real hard byte/inode bound that preserves control-plane headroom; actual database/mail/toolchain image startup under the restricted identity mapping; and containment with independently enforced inherited policy. QUIC compatibility must be tested on the actual chosen Platform topology; keeping the existing edge/worker in one container may avoid an inter-container datagram requirement. The scout is allowed to establish that result and should not be forced to implement unnecessary UDP infrastructure.

`fastenv-seam-services` currently absorbs protocol serving, authorization wiring, journals, process recovery, registry integration, streams, activation, controller operations, persistent storage, network integration, and end-to-end fault inventories. `melt-scheduler`, the VM lifecycle, the Platform executor, and the expert model are similarly multi-part efforts. They are feasible programs, but they are not reliably bounded single-turn handoffs. The existing code libraries reduce implementation effort without eliminating that integration work.

A practical dependency sequence is:

1. Reconcile containment and token authority contracts, assign the integration gaps, and put runnable FastEnv regressions in CI. Resolve operator prerequisites early enough to avoid a late release surprise.
2. Prove a credential-free, authenticated native service on a real grant host: authorized image, bounded resources, declared network path, durable operations/events, health, independent deadline enforcement, and crash recovery. Keep one organization per host.
3. Add the authenticated worker API, real queue-to-effect path, scheduler/drain, and actual helper-image compatibility. Run applicable protection and failure acceptance rather than counting refusals as supported profiles.
4. Integrate the real credential proxy, prepared-incarnation watcher/receipt, log monitor, expiry/denial, and compensation. Prove a monitored workload over the actual transport.
5. Connect Platform public service requests to execution, cancellation, artifacts, billing, quotas, and audit. Close Stage 4 against that path with protected receipts. Deterministic audit integration can proceed independently once its execution/result foundation is assigned.
6. Switch each consumer separately after its own evidence: explicit Melt provider, helpers, CI, and finally the optional agent switch after CI parity. Record actual installed ctl build requirements. Change the native default and remove the old launcher only after the full consumer matrix passes.
7. Establish the optional org-VM lifecycle and two-org acceptance before shared multi-org hosting. Continue the generated UI and model work under their own explicit product/research gates.

This is a dependency sequence, not a unilateral change to the owner's pick order. The speculative merge queue can proceed in parallel under its current priority; symbol selection, evidence reuse, and dynamic lanes remain conditional optimizations rather than substitutes for missing product behavior.

## Disposition of every open feature

“Retain” means its purpose and general scope are sound; it does not mean implemented, proven, or ready to release. References to F1–F11 identify necessary amendments above.

| Feature                                                    | Disposition                                                                                                                                                                                           |
| ---------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `blueprint-tooling-to-bun-typescript`                      | Retain as maintenance. Refresh the source/test inventory, including the newer evaluator and lexical baseline; preserve output and refusal behavior.                                                   |
| `ccsd-bind-session-to-container`                           | Retain; assign real protocol/receipt and watcher integration, not another fixture-only bind (F2–F3).                                                                                                  |
| `ccsd-container-log-adapter`                               | Retain; require the running monitor, durable incident/ack, and real proxy denial (F2–F3).                                                                                                             |
| `ccsd-github-app-wire-adapter`                             | Retain as a provider-specific feature, conditional on sandbox credentials. It is not a prerequisite for the separate static-key proxy path.                                                           |
| `ccsd-proxy-transport-and-monitor`                         | Essential. Add consumer dependency edges and inherited priority; make transport/source-registration decisions and acceptance concrete (F2).                                                           |
| `ci-flake-audit-and-recheck-log`                           | Retain; bound grading/recheck work and distinguish deterministic regressions from flaky outcomes. Its state machine is a multi-part effort.                                                           |
| `ci-infrastructure-failure-classes-and-per-check-outcomes` | Retain; enumerate the infrastructure classes and per-check schema. Do not let a workload-authored log marker become evidence of a successful run.                                                     |
| `ci-merge-runs-select-by-symbol-graph`                     | Amend the removed nightly requirement; preserve wider shadow comparisons, conservative fallback, and owner activation (F9).                                                                           |
| `ci-per-check-evidence-carry-forward`                      | Retain conditionally after the queue; closure/input uncertainty must force rerun. Reassess payoff using measured remaining stale-run cost.                                                            |
| `ci-run-records-oom-kill-as-infrastructure-failure`        | Retain. Resolve the criterion's owner-selected memory display metric and test real observed interruption as well as parser fixtures.                                                                  |
| `ctl-agent-sandbox-on-fastenv`                             | Retain late. Require actual vendor login/proxy compatibility, the explicit operator switch, real credential dependencies, and CI parity (F2, F5).                                                     |
| `ctl-ci-fastenv-backend`                                   | Retain; split minimal usable CI from sibling-service parity so its own test requirements do not implicitly require its dependent nesting feature first.                                               |
| `ctl-nested-containers-via-fastenv`                        | Amend for the exact containment contract and independent enforcement; sibling grants alone do not close it (F4).                                                                                      |
| `fastenv-credential-activation`                            | Retain; prove the real barrier, receipt consumption, replay refusal, and crash outcomes after transport integration.                                                                                  |
| `fastenv-defeat-run-i5`                                    | Retain. Use actual grant-host positive controls and preserve the distinction between payload restrictions and trusted launcher setup.                                                                 |
| `fastenv-ebpf-program`                                     | Re-scope or disposition through the plan. Current core/project-VM criteria are obsolete and its handoff is already blocked (F9).                                                                      |
| `fastenv-ext-vm-design`                                    | Retain as a separate architecture/prototype effort; specify host prerequisites and authenticated host/guest custody before implementation.                                                            |
| `fastenv-ext-vm-per-org`                                   | Retain as a substantial optional program, after approved design and actual two-org isolation/recovery evidence.                                                                                       |
| `fastenv-launcher-from-melt`                               | Retain, split extraction from prepared-process and mapping integration; run actual images and grant-profile tests.                                                                                    |
| `fastenv-network-datagrams`                                | Retain as conditional on the scout. An evidenced supported topology can avoid the extension; do not invent a protocol need.                                                                           |
| `fastenv-network-protocol-compat`                          | Retain and execute early. Actual images, user mappings, vendor login, DNS and QUIC paths determine the migration boundary.                                                                            |
| `fastenv-network-relay`                                    | Retain; prototype under the real host grant early and prove ingress, revocation, health, and denied destinations.                                                                                     |
| `fastenv-runtime-log-pipeline`                             | Retain; connect capture, raw monitor, redacted output, acknowledgments, and full-spool failure as a running path.                                                                                     |
| `fastenv-runtime-storage-quota`                            | Essential feasibility gate. Select and prove the exact rootless/optional-extension mechanism before hostile-writer profiles.                                                                          |
| `fastenv-runtime-telemetry`                                | Retain; collector access is explicitly granted. Include attribution, bounded export, and shutdown under sink failure.                                                                                 |
| `fastenv-runtime-watchdog`                                 | Retain; independent death/recovery cases and pinned identities are necessary for the deadline promise.                                                                                                |
| `fastenv-seam-services`                                    | Retain as an integration milestone, but split its missing concrete implementations and feature-level proof obligations (F3–F6).                                                                       |
| `forgectl-dynamic-lanes-and-pending-batches`               | Keep deferred until queue/symbol shadow evidence establishes need. Current criteria describe a substantial scheduling program.                                                                        |
| `forgectl-speculative-merge-queue`                         | Retain. Its measured problem, tested-tree identity, CAS promotion, ejection, and crash cases form a coherent implementation target.                                                                   |
| `melt-deploy-compose-ramp`                                 | Retain; first assign completion of the required Docker subset. Converter round-trips alone cannot prove runnable equivalence (F3).                                                                    |
| `melt-runtime-credential-orchestration`                    | Retain; add the real proxy dependency and implement cross-process compensation/renewal (F2).                                                                                                          |
| `melt-runtime-delete-launcher`                             | Retain last. Verify every consumer and cleanup path migrated; keep optional Docker support.                                                                                                           |
| `melt-runtime-fastenv-provider`                            | Retain; implement actual backend/client streams and persistent desired-state recovery, not only the trait adapter (F3).                                                                               |
| `melt-runtime-native-default`                              | Retain as a strict cutover gate. Require complete real-consumer profiles, actual applicable evidence, and an explicit switch.                                                                         |
| `melt-runtime-testhelpers-native`                          | Retain; actual database/mail images and startup behavior are acceptance, not a substitute hello image.                                                                                                |
| `melt-scheduler`                                           | Retain but split worker API/wakes, controller/capacity, scaling/drain, and recovery. Assign scheduled/event input scope (F3, F10).                                                                    |
| `platform-blueprint-audit`                                 | Retain the deterministic slice; add result provenance/coverage, execution lifecycle, tenant denial, and bounded model scope (F1, F11).                                                                |
| `platform-expert-model`                                    | Reframe as staged research and integration with measurable promotion gates (F11).                                                                                                                     |
| `platform-org-vm-acceptance`                               | Retain as the multi-org release gate; prove real workloads, credentials, volumes and recovery, not only VM boot.                                                                                      |
| `platform-runtime-vision-acceptance`                       | Retain; require public request-to-result behavior as well as direct runtime tests, and the real proxy dependency (F1–F2).                                                                             |
| `platform-tasks-ci-acceptance`                             | Rewrite prerequisites and handoff around actual Stage 4 product execution and protected profiles (F1–F2).                                                                                             |
| `runtime-efficiency-bench`                                 | Retain; distinguish conditions, dependencies, successful sample count, failures, and unproven power claims (F10).                                                                                     |
| `runtime-grant-profile-release-evidence`                   | Retain; separate early runner provisioning from later evidence execution and state the exact foundational profile. It cannot replace continuous CI regression coverage (F6).                          |
| `runtime-sibling-placement-decision`                       | Retain as canonical reconciliation/decision work. Present the existing mandatory recursive contract and conflicting open-choice wording; do not restart the decision from an incomplete summary (F4). |

## Review limits

The current source was inspected at the paths supporting these findings; this was not a fresh line-by-line audit of every product crate. Historical checkmarks and CI records were read as recorded evidence, not independently rerun. The actual protected runner configuration, production host, signing-key distribution, payment-provider launch choice, and external model quality were not established. The documented mock payment provider and unpublished CLI release remain launch prerequisites, rather than reasons to invalidate the approved development sequence. Any production-readiness statement needs its own deployment and operational acceptance beyond this planning review.
