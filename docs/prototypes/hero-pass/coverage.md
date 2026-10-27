# Hero Pass coverage snapshot

Read-only planner snapshot: 2026-10-27 12:54 UTC. All 72 active/open records were inspected with installed forgectl, including dependency-blocked records. This is a review artifact, not a second tracker, acceptance result or plan mutation.

Every code location below contains the named live feature ID as a nearby Plan breadcrumb. A dash means no new code comment/seam, with the specific safe omission explained. All connected values remain unverified proposals. Effects, authorization, execution and protected evidence remain unavailable even when structural references agree.

The application synthesis is platform/examples/customer_work_review.rs; the isolated tooling composition is ctl/crates/ci/src/selection.rs::CiReviewPlan. They deliberately communicate only through future installed protocol adapters; no application imports ctl implementation. Blueprint remains a separate explicit unsupported TypeScript port.

## blueprint-tooling-to-bun-typescript

- Snapshot status: specced; dependency-ready: true. Group(s): repo.
- Dependencies: blueprint-import-retire-old-repo. Group dependencies: none.
- Planner touchpoints: blueprint/*.py; blueprint/web/serve.py; blueprint/ci/report.py; blueprint/ci/gates.sh; blueprint/tests/; ci/Dockerfile.
- Proposed seam: Port, Invocation, ParityObligation. Breadcrumb: blueprint/tooling/hero-pass.ts:2.
- Connection / limitation / follow-up: External port explicitly throws unsupported; no current CLI invokes it. Exact argv/stdin/stdout/stderr/exit parity is the future migration contract.

## ccsd-bind-session-to-container

- Snapshot status: specced; dependency-ready: false. Group(s): ccsd.
- Dependencies: ccsd-lease-for-workload, fastenv-seam-services, ccsd-proxy-transport-and-monitor, fastenv-wire-event-log-streams. Group dependencies: none.
- Planner touchpoints: ccsd/crates/protocol/src/lib.rs; ccsd/crates/core/src; crates/fastenv/docs/service-seam.md; ccsd/docs/architecture.md.
- Proposed seam: BindingIntent, LifecycleWatcher, ActivationIssuer. Breadcrumb: ccsd/crates/protocol/src/binding.rs or log_monitor.rs:5.
- Connection / limitation / follow-up: Example relates nonce, scope, generation and incarnation to prepared observation; watcher enrollment, signature, freshness, image evidence and durable receipt are absent.

## ccsd-container-log-adapter

- Snapshot status: specced; dependency-ready: false. Group(s): ccsd.
- Dependencies: ccsd-lease-for-workload, fastenv-runtime-log-pipeline, ccsd-proxy-transport-and-monitor, fastenv-wire-event-log-streams. Group dependencies: none.
- Planner touchpoints: ccsd/crates/core/src; ccsd/docs/adr/0006-monitoring.md; ccsd/docs/adr/0010-denial-durability-and-fencing.md; crates/fastenv/src/telemetry.rs.
- Proposed seam: MonitorSource, DurableMonitor. Breadcrumb: ccsd/crates/protocol/src/binding.rs or log_monitor.rs:36.
- Connection / limitation / follow-up: Example relates raw cursor, epoch and incarnation only; protected capture, secret detection, incident persistence and deny-before-ack are unsupported.

## ci-flake-audit-and-recheck-log

- Snapshot status: specced; dependency-ready: false. Group(s): ci-first.
- Dependencies: ci-infrastructure-failure-classes-and-per-check-outcomes. Group dependencies: none.
- Planner touchpoints: ctl/crates/core/src/plan;  ctl/forgectl;  ci/skips.sh;  ci/skips.tsv;  ci/write-test-report.py;  scripts/ci-gates.sh.
- Proposed seam: FlakeAuditIntent. Breadcrumb: ctl/crates/ci/src/check_evidence.rs / flake_audit.rs / selection.rs:17.
- Connection / limitation / follow-up: CiReviewPlan relates fixed candidate attempts; trunk equivalence, grading authority, expiry, persistence and scheduled rechecks remain absent. No skips enabled.

## ci-infrastructure-failure-classes-and-per-check-outcomes

- Snapshot status: specced; dependency-ready: false. Group(s): ci-first.
- Dependencies: ci-run-records-oom-kill-as-infrastructure-failure. Group dependencies: none.
- Planner touchpoints: ctl/crates/ci/src/lib.rs;  ctl/crates/ci/src/watch.rs;  ci/write-test-report.py;  scripts/ci-gates.sh.
- Proposed seam: InfrastructureClass, CheckRecord. Breadcrumb: ctl/crates/ci/src/check_evidence.rs / flake_audit.rs / selection.rs:5.
- Connection / limitation / follow-up: CiReviewPlan binds each proposed per-check record to exact candidate; actual measured causes, report completeness and rerun classification are absent.

## ci-merge-runs-select-by-symbol-graph

- Snapshot status: specced; dependency-ready: true. Group(s): ci-test-selection.
- Dependencies: ci-merge-runs-select-by-package-graph. Group dependencies: none.
- Planner touchpoints: ci/affected-packages.py; crates/sharp; ctl/crates/workflow/src/scope.rs; docs/engineering-strategy.md.
- Proposed seam: SymbolSelectionIntent. Breadcrumb: ctl/crates/ci/src/check_evidence.rs / flake_audit.rs / selection.rs:28.
- Connection / limitation / follow-up: CiReviewPlan binds shadow selection to candidate and retains package baseline/unknown fallbacks; no graph analysis or selection activation.

## ci-per-check-evidence-carry-forward

- Snapshot status: specced; dependency-ready: false. Group(s): ci-test-selection.
- Dependencies: ci-infrastructure-failure-classes-and-per-check-outcomes, forgectl-speculative-merge-queue. Group dependencies: none.
- Planner touchpoints: ctl/forgectl (check-merge-ready;  run-ci;  merge-feature);  ctl/crates/core;  ci/affected-packages.py.
- Proposed seam: CarryForwardIntent. Breadcrumb: ctl/crates/core/src/evidence.rs / batches.rs:7.
- Connection / limitation / follow-up: CiReviewPlan relates carry destination; read-set/closure/environment evidence is not verified and no evidence is reused or relabeled.

## ci-run-records-oom-kill-as-infrastructure-failure

- Snapshot status: coded; dependency-ready: true. Group(s): consumer-findings.
- Dependencies: none. Group dependencies: none.
- Planner touchpoints: ctl/crates/ci/src/watch.rs; ctl/crates/ci/src/lib.rs.
- Proposed seam: MemoryObservation, CheckRecord. Breadcrumb: ctl/crates/ci/src/check_evidence.rs / flake_audit.rs / selection.rs:4.
- Connection / limitation / follow-up: Candidate linkage preserves optional peak versus working-set/OOM observations; no collector/classifier is implemented and absent metrics remain absent.

## ctl-agent-sandbox-on-fastenv

- Snapshot status: specced; dependency-ready: false. Group(s): stage-4-ci-tasks.
- Dependencies: ctl-ci-fastenv-backend, ctl-nested-containers-via-fastenv, ctl-agent-runtime-decision, melt-runtime-credential-orchestration, ccsd-proxy-transport-and-monitor, fastenv-network-protocol-compat. Group dependencies: none.
- Planner touchpoints: ctl/crates/agent/src; ctl/workctl; ctl/crates/sandbox/src; ctl/docs/architecture.md.
- Proposed seam: NativeJobIntent, NativeProfile, NativeExecutionAdapter. Breadcrumb: ctl/crates/sandbox/src/native_execution.rs / protected_runner.rs:5.
- Connection / limitation / follow-up: CiReviewPlan includes VendorAgent requirements; installed binary parity, vendor login, monitored credentials and approved switch are unsupported. Docker stays current.

## ctl-ci-fastenv-backend

- Snapshot status: specced; dependency-ready: false. Group(s): stage-4-ci-tasks.
- Dependencies: fastenv-seam-services, fastenv-runtime-storage-quota, runtime-grant-profile-release-evidence, fastenv-network-protocol-compat. Group dependencies: none.
- Planner touchpoints: ctl/crates/sandbox/src/backend.rs; ctl/crates/ci/src/ci_sandbox.rs; ctl/crates/ci/src/job_evidence_writer.rs; ctl/docs/technical/ci-sandbox-backends.md.
- Proposed seam: NativeJobIntent, NativeExecutionAdapter. Breadcrumb: ctl/crates/sandbox/src/native_execution.rs / protected_runner.rs:4.
- Connection / limitation / follow-up: CiReviewPlan ties basic job to protected runner/candidate; native launching, exact receipt verification and backend selection remain unsupported.

## ctl-nested-containers-via-fastenv

- Snapshot status: specced; dependency-ready: false. Group(s): stage-4-ci-tasks.
- Dependencies: ctl-ci-fastenv-backend, fastenv-policy-tightening-transaction, fastenv-recursive-containment, melt-runtime-testhelpers-native. Group dependencies: none.
- Planner touchpoints: ctl/crates/sandbox/src/backend.rs; ctl/crates/ci/src/exec.rs; ctl/crates/flowd/src; crates/fastenv/src/service.rs.
- Proposed seam: NativeProfile, NativeEvidence. Breadcrumb: ctl/crates/sandbox/src/native_execution.rs / protected_runner.rs:4.
- Connection / limitation / follow-up: RecursiveServiceFixtures has independent parent authority/cleanup requirements in the proposal; no recursive launch adapter or passed profile is published.

## fastenv-ci-regression-coverage

- Snapshot status: specced; dependency-ready: true. Group(s): repo.
- Dependencies: none. Group dependencies: none.
- Planner touchpoints: ci/select-packages.sh; scripts/ci-gates.sh; ci/skips.tsv; ci/not-run-in-ci.tsv; crates/fastenv/tests.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: Outcome is executed regression/selector coverage. Regression test changes and execution are omitted under the Hero Pass prohibition on creating or running tests; the native proposal is its future subject, not evidence.

## fastenv-controller-reservations

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-wire-lifecycle-server. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/service.rs; crates/fastenv/src/journal.rs; crates/fastenv/src; crates/fastenv/tests.
- Proposed seam: ReservationIntent, CapacityState. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:54.
- Connection / limitation / follow-up: Example relates controller reservation scope/generation to execution; capacity retention vocabulary is inert. Atomic reservation store, epochs and recovery remain absent.

## fastenv-credential-activation

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: ccsd-bind-session-to-container, fastenv-seam-services. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/service.rs; crates/fastenv/src/ns/mod.rs; crates/fastenv/src/deployment.rs; crates/fastenv/docs/service-seam.md.
- Proposed seam: ActivationBarrier, PreparedIdentity. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:137.
- Connection / limitation / follow-up: StartRecipe orders consume-before-release and example relates prepared/binding nonce; no durable single-use verification or entry barrier is implemented.

## fastenv-defeat-run-i5

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-launcher-from-melt, fastenv-ci-regression-coverage. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/ns/seccomp.rs; crates/fastenv/src/security_regression.rs; crates/fastenv/docs/redesign-architecture.md; ci/not-run-in-ci.tsv.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: Required adversarial isolation execution cannot be supplied by an inert interface. No security test, namespace probe or claim of I5 proof is added.

## fastenv-docker-app-profile-completion

- Snapshot status: in-progress; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-docker-backend, ctl-registry-descriptor-transport. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/docker; crates/fastenv/src/conformance/docker.rs; melt/crates/melt-runtime/tests/docker_conformance.rs.
- Proposed seam: PlacementIntent::DockerLocalApp. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:151.
- Connection / limitation / follow-up: Example retains explicit local-app files/volume intent; actual Docker resource/network/log adapters and conformance are absent. Current optional backend is untouched.

## fastenv-ext-vm-design

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-general-runtime-design, fastenv-network-protocol-compat. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/guest_harness.rs; crates/fastenv/src/host_control_plane.rs; crates/fastenv/docs/migration-note.md; crates/fastenv/docs/architecture.md.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: This feature owns architectural comparison and VM design decisions. Related OrgVm placement proposal exposes trust/kernel digest needs but makes no design decision or host capability claim.

## fastenv-ext-vm-per-org

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-ext-vm-design, fastenv-seam-services. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/host_control_plane.rs; crates/fastenv/src/guest_harness.rs; crates/fastenv/src/deployment.rs; crates/fastenv/docs/migration-note.md.
- Proposed seam: PlacementIntent::OrgVm. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:151.
- Connection / limitation / follow-up: Example relates proposed org domain to credential domain; guest attestation, VM lifecycle, trusted ancestry and tenant isolation are unavailable.

## fastenv-launcher-from-melt

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-runtime-journal-recovery, fastenv-runtime-admission-storage, fastenv-socket-sender-binding, fastenv-ci-regression-coverage. Group dependencies: none.
- Planner touchpoints: melt/crates/melt-runtime/src/launch.rs; melt/crates/melt-runtime/src/rootless.rs; melt/crates/melt-runtime/src/seccomp.rs; melt/crates/melt-runtime/src/usage.rs; crates/fastenv/src/ns/mod.rs.
- Proposed seam: WorkloadIntent, PreparedIdentity. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:6.
- Connection / limitation / follow-up: StartRecipe targets trusted native prepare shape; existing launcher code is deliberately not moved until resource/network/credential acceptance is available.

## fastenv-native-containment-prototype

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: runtime-sibling-placement-decision, fastenv-wire-lifecycle-server. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/ns; crates/fastenv/src/service.rs; crates/fastenv/tests.
- Proposed seam: DescendantIntent, DescendantBoundary. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:89.
- Connection / limitation / follow-up: Example relates descendant parent to execution; boundary trait distinguishes fencing from independently enforced containment. No namespace or hostile payload is launched.

## fastenv-native-foundation-conformance

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-wire-event-log-streams, fastenv-controller-reservations, fastenv-network-relay, fastenv-runtime-watchdog, fastenv-runtime-storage-quota, fastenv-defeat-run-i5, fastenv-ci-regression-coverage. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/conformance; crates/fastenv/tests; melt/crates/melt-runtime/tests/provider_conformance.rs.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: Conformance is an executed real-runtime proof obligation, not a capability type. Proposal connections remain unverified and no conformance suite is added/run.

## fastenv-network-datagrams

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-network-protocol-compat, fastenv-socket-sender-binding. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/ns/mod.rs; crates/fastenv/src/service.rs; melt/crates/melt-quic; platform/tests.
- Proposed seam: NetworkIntent, EndpointIntent::Datagram. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:73.
- Connection / limitation / follow-up: Example relates endpoints to target incarnation/generation; packet/lease bounds are proposed data only. No UDP/QUIC route or feasibility result.

## fastenv-network-protocol-compat

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-network-relay. Group dependencies: none.
- Planner touchpoints: platform/src; platform/tests/git_roundtrip.sh; melt/crates/melt-quic; crates/fastenv/docs/service-seam.md.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: Compatibility scout requires actual application/image/protocol observations. Related TCP/datagram intents expose the gap; no canned compatibility matrix or probe is created.

## fastenv-network-relay

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-runtime-admission-storage, fastenv-wire-lifecycle-server, fastenv-socket-sender-binding. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/ns/mod.rs; crates/fastenv/src/service.rs; melt/crates/melt-runtime/src/net.rs; crates/fastenv/docs/redesign-architecture.md.
- Proposed seam: NetworkIntent, EndpointIntent::Tcp. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:73.
- Connection / limitation / follow-up: Example relates endpoint target; approved grant resolution, relay ownership, revoke and port forwarding remain unavailable. No ambient network is enabled.

## fastenv-policy-tightening-transaction

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-recursive-containment, fastenv-socket-sender-binding. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/socket_grant.rs; crates/fastenv/src/journal.rs; crates/fastenv/src/service.rs; crates/fastenv/tests.
- Proposed seam: TighteningPhase, DescendantBoundary. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:90.
- Connection / limitation / follow-up: Example associates child/parent intent; persistent fence/enforce/commit are separate associated types. No transaction, crash recovery or authority attenuation is performed.

## fastenv-recursive-containment

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-native-containment-prototype, fastenv-seam-services. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/ns; crates/fastenv/src/service.rs; crates/fastenv/src/job; crates/fastenv/tests.
- Proposed seam: DescendantIntent, DescendantBoundary. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:89.
- Connection / limitation / follow-up: Parent incarnation linkage is review-only; ancestry ceilings and independent child isolation need a real backend. Same-parent labels do not stand in for containment.

## fastenv-registry-live-source

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: ctl-registry-descriptor-transport, fastenv-registry-authorized-cache, fastenv-socket-sender-binding. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/layer_cache.rs; crates/fastenv/src/backend.rs; crates/fastenv/tests.
- Proposed seam: SenderAndImageAuthority. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:35.
- Connection / limitation / follow-up: Prepared identity retains actual ImageRef; each authorization call takes separately verified sender, including cache hits. Registry fetch/current-source authorization adapter is absent.

## fastenv-runtime-log-pipeline

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-runtime-admission-storage, fastenv-wire-lifecycle-server. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/service.rs; crates/fastenv/src/telemetry.rs; crates/anomaly; ccsd/docs/adr/0006-monitoring.md.
- Proposed seam: StreamIntent, RawMonitorCursor, PublicLogCursor. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:113.
- Connection / limitation / follow-up: Example relates raw/public streams without converting either cursor type; capture/redaction/spooling and loss policy remain absent.

## fastenv-runtime-telemetry

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-network-relay, runtime-collector-egress-decision, fastenv-wire-lifecycle-server. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/telemetry.rs; melt/crates/melt-runtime/src/usage.rs; crates/anomaly; melt/docs/design/telemetry-conventions.md.
- Proposed seam: TelemetryIntent. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:114.
- Connection / limitation / follow-up: Example relates native/product telemetry to execution; no collector grant verification, authenticated export, aggregation or attribution store exists here.

## fastenv-runtime-watchdog

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-wire-lifecycle-server. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/service.rs; crates/fastenv/src/run_cgroup.rs; crates/fastenv/src/deployment.rs.
- Proposed seam: ReservationIntent. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:54.
- Connection / limitation / follow-up: Reservation records deadline and capacity identity; independent watchdog lease/acknowledgment and kill enforcement are absent, so no successful deadline guarantee.

## fastenv-seam-services

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-runtime-telemetry, runtime-sibling-placement-decision, fastenv-native-foundation-conformance, fastenv-network-protocol-compat. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/service.rs; crates/fastenv/src/main.rs; crates/fastenv/src/deployment.rs; crates/fastenv/docs/service-seam.md.
- Proposed seam: WorkloadIntent, ExecutionIdentity. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:6.
- Connection / limitation / follow-up: Example carries existing backend identities through runtime/proxy connections; no lifecycle service is started or capability/profile registered.

## fastenv-socket-sender-binding

- Snapshot status: specced; dependency-ready: true. Group(s): fastenv.
- Dependencies: fastenv-socket-grant, fastenv-runtime-journal-recovery. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/socket_grant.rs; crates/fastenv/src/service.rs; crates/fastenv/tests/socket_grant.rs.
- Proposed seam: SenderObservation, SenderAndImageAuthority. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:35.
- Connection / limitation / follow-up: Example compares complete observed identity; per-message provenance, boot/pid reuse verification and trust enrollment are absent. Equality is not sender authorization.

## fastenv-wire-event-log-streams

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-wire-lifecycle-server, fastenv-runtime-log-pipeline. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/backend.rs; crates/fastenv/src/service.rs; crates/fastenv/tests.
- Proposed seam: StreamIntent, Replay. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:113.
- Connection / limitation / follow-up: Example retains distinct bounded streams and raw cursor gap state; no opcode/stream transport, reconnect snapshot or backpressure handler is added.

## fastenv-wire-lifecycle-server

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-launcher-from-melt, fastenv-socket-sender-binding, fastenv-registry-live-source, fastenv-runtime-admission-storage. Group dependencies: none.
- Planner touchpoints: crates/fastenv/src/service.rs; crates/fastenv/src/backend.rs; crates/fastenv/src/journal.rs; crates/fastenv/tests.
- Proposed seam: WorkloadIntent, PreparedIdentity. Breadcrumb: crates/fastenv/src/lifecycle.rs / reservations.rs / network.rs / containment.rs / log_pipeline.rs / placement.rs / sender_binding.rs:6.
- Connection / limitation / follow-up: Runtime proposal reuses wire scope/request/generation; journal-backed operations, watch and recovery server are unsupported.

## forgectl-dynamic-lanes-and-pending-batches

- Snapshot status: specced; dependency-ready: false. Group(s): ci-test-selection.
- Dependencies: forgectl-speculative-merge-queue, ci-merge-runs-select-by-symbol-graph, ci-loop-measures-queue-wait-cpu-and-token-cost. Group dependencies: none.
- Planner touchpoints: ctl/forgectl;  ctl/crates/core;  crates/sharp.
- Proposed seam: PendingBatchIntent, PendingBatchComposer. Breadcrumb: ctl/crates/core/src/evidence.rs / batches.rs:23.
- Connection / limitation / follow-up: CiReviewPlan relates candidate membership and trunk to batch; interference extraction, deterministic composition/admission and CAS are absent. Singleton queue stays active.

## melt-agent-flow-runtime

- Snapshot status: specced; dependency-ready: false. Group(s): melt.
- Dependencies: melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, melt-runbook-operator-authentication. Group dependencies: none.
- Planner touchpoints: melt/crates/melt-flow; melt/examples/agent-graph; melt/docs/architecture.md.
- Proposed seam: GraphIntent, GraphAuthority. Breadcrumb: melt/crates/melt-flow/src/graph.rs:3.
- Connection / limitation / follow-up: Example relates graph workload deployment and edge existence and transfers cancellation ID; cycles, durable effects, human proof, execution and cancellation remain unsupported.

## melt-deploy-compose-ramp

- Snapshot status: specced; dependency-ready: false. Group(s): melt.
- Dependencies: melt-runtime-fastenv-provider, fastenv-docker-app-profile-completion. Group dependencies: none.
- Planner touchpoints: melt/crates/melt-cli/src; melt/docs/design/deploy.md; melt/crates/melt-runtime/tests.
- Proposed seam: ComposeReview, ConversionIssue. Breadcrumb: melt/crates/melt-runtime/src/provider_migration.rs / credential_start.rs / scheduler.rs / compose_plan.rs:89.
- Connection / limitation / follow-up: Example relates matching-service provenance and preserves field-specific refusals; no parser, semantic-loss acceptance, conversion or runnable deployment output.

## melt-runtime-credential-orchestration

- Snapshot status: specced; dependency-ready: false. Group(s): melt.
- Dependencies: fastenv-credential-activation, ccsd-container-log-adapter, ccsd-proxy-transport-and-monitor. Group dependencies: none.
- Planner touchpoints: melt/crates/melt-runtime/src/lib.rs; melt/crates/melt-cred/src; melt/docs/design/runtime.md; melt/docs/design/deploy.md.
- Proposed seam: StartRecipe, CredentialMode, Compensation. Breadcrumb: melt/crates/melt-runtime/src/provider_migration.rs / credential_start.rs / scheduler.rs / compose_plan.rs:24.
- Connection / limitation / follow-up: Example connects explicit modes, prepared/binding/monitor data and ordered review steps; no independent store mutation, proxy issue, rollback or reconciliation executor.

## melt-runtime-delete-launcher

- Snapshot status: specced; dependency-ready: false. Group(s): melt.
- Dependencies: melt-runtime-native-default. Group dependencies: none.
- Planner touchpoints: melt/crates/melt-runtime/src; melt/crates/melt-runtime/Cargo.toml; scripts/product-deps.toml; melt/docs/architecture.md.
- Proposed seam: ProviderIntent, DeploymentIntent. Breadcrumb: melt/crates/melt-runtime/src/provider_migration.rs / credential_start.rs / scheduler.rs / compose_plan.rs:7.
- Connection / limitation / follow-up: Provider transition explicitly retains ExistingLocal until focused native evidence permits removal. No working launcher or dependency is removed.

## melt-runtime-fastenv-provider

- Snapshot status: specced; dependency-ready: false. Group(s): melt.
- Dependencies: fastenv-seam-services, fastenv-backend-trait, fastenv-wire-event-log-streams. Group dependencies: none.
- Planner touchpoints: melt/crates/melt-runtime/src/lib.rs; melt/crates/melt-cli/src; melt/docs/design/deploy.md; melt/docs/design/runtime.md.
- Proposed seam: ProviderIntent, DeploymentIntent. Breadcrumb: melt/crates/melt-runtime/src/provider_migration.rs / credential_start.rs / scheduler.rs / compose_plan.rs:6.
- Connection / limitation / follow-up: Example ties desired scope/generation/provenance to prepared execution; native transport/provider implementation is not registered.

## melt-runtime-native-default

- Snapshot status: specced; dependency-ready: false. Group(s): melt.
- Dependencies: melt-runtime-testhelpers-native, platform-runtime-vision-acceptance, runtime-efficiency-bench, runtime-grant-profile-release-evidence. Group dependencies: none.
- Planner touchpoints: melt/crates/melt-runtime/src/lib.rs; melt/crates/melt-cli/src; melt/docs/design/runtime.md; melt/README.md.
- Proposed seam: ProviderIntent. Breadcrumb: melt/crates/melt-runtime/src/provider_migration.rs / credential_start.rs / scheduler.rs / compose_plan.rs:6.
- Connection / limitation / follow-up: Example carries explicitly selected provider/profile; current defaults remain. Real profile/consumer acceptance and explicit cutover are still required.

## melt-runtime-testhelpers-native

- Snapshot status: specced; dependency-ready: false. Group(s): melt.
- Dependencies: melt-runtime-fastenv-provider, fastenv-runtime-storage-quota, fastenv-network-protocol-compat. Group dependencies: none.
- Planner touchpoints: melt/crates/melt-runtime/src/testpg.rs; melt/crates/melt-runtime/src/testmail.rs; melt/crates/melt-runtime/src/testrt.rs; melt/crates/melt-runtime/tests.
- Proposed seam: ProviderIntent, Observed. Breadcrumb: melt/crates/melt-runtime/src/provider_migration.rs / credential_start.rs / scheduler.rs / compose_plan.rs:7.
- Connection / limitation / follow-up: Shared migration proposal exposes helper provider/refusal transition; no test helper or fixture is changed because Hero Pass forbids test substitutes. Existing helpers remain.

## melt-scheduler

- Snapshot status: specced; dependency-ready: false. Group(s): melt.
- Dependencies: fastenv-seam-services, melt-task-effect-idempotency, fastenv-controller-reservations, melt-worker-api-transport. Group dependencies: none.
- Planner touchpoints: melt/crates/melt-runtime/src/lib.rs; melt/crates/melt-queue/src/lib.rs; melt/crates/melt-worker/src/worker.rs; melt/docs/design/scheduler.md.
- Proposed seam: SchedulerIntent, SchedulerAuthority. Breadcrumb: melt/crates/melt-runtime/src/provider_migration.rs / credential_start.rs / scheduler.rs / compose_plan.rs:61.
- Connection / limitation / follow-up: Example relates service-owned reservation to prepared identity; queue hints/activity remain observations, not controller authority. No scaling/drain/backoff process runs.

## melt-scheduler-event-sources

- Snapshot status: specced; dependency-ready: false. Group(s): melt.
- Dependencies: melt-worker-api-transport, melt-scheduler. Group dependencies: none.
- Planner touchpoints: melt/crates/melt-runtime; melt/crates/melt-queue; melt/docs/design/scheduler.md; melt/docs/design/deploy.md.
- Proposed seam: TriggerIntent, MissedRuns. Breadcrumb: melt/crates/melt-runtime/src/provider_migration.rs / credential_start.rs / scheduler.rs / compose_plan.rs:61.
- Connection / limitation / follow-up: Inputs retain schedule/webhook/database proposals; explicitly disconnected source authentication, durable deduplication and cursor execution require focused adapters.

## melt-scheduler-recovery-acceptance

- Snapshot status: specced; dependency-ready: false. Group(s): melt.
- Dependencies: melt-scheduler, melt-worker-api-transport, melt-runtime-fastenv-provider. Group dependencies: none.
- Planner touchpoints: melt/crates/melt-runtime/tests; melt/crates/melt-worker/tests; melt/crates/melt-queue/tests.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: Real scheduler/worker/queue crash-recovery acceptance is prohibited evidence here. Scheduler shape is related, but no recovery fixture or successful scenario is invented.

## platform-architecture-evaluation-baselines

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-6-expert-model.
- Dependencies: platform-consented-audit-dataset. Group dependencies: none.
- Planner touchpoints: platform; blueprint/docs/research-program.md; blueprint/tests.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: Independent baseline research/measurements and frozen thresholds cannot be invented. EnginePromotionIntent requires external digests without claiming their existence or quality.

## platform-authorized-api-catalog

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-5-hosting-ui.
- Dependencies: platform-projects-service-enablement, platform-owner-agent-enrollment, platform-customer-deploy-executor. Group dependencies: none.
- Planner touchpoints: platform/src; platform/tests; platform/docs/ui-scheme.md.
- Proposed seam: CatalogIntent. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:138.
- Connection / limitation / follow-up: Example relates catalog tenant/audience/policy to work admission; current server-side endpoint authorization and versioned catalog transport remain unsupported.

## platform-billable-service-admission

- Snapshot status: in-progress; dependency-ready: false. Group(s): platform.
- Dependencies: platform-projects-service-enablement, platform-price-catalog-ledger, platform-payg-checkout. Group dependencies: none.
- Planner touchpoints: platform/src/requests.rs; platform/src/billing.rs; platform/src/payments.rs; platform/tests.
- Proposed seam: AdmissionIntent, ServiceAdmission. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:29.
- Connection / limitation / follow-up: Example relates service kind and catalog policy/caller; price/quota/402/idempotent charge and typed admission token issuance remain unsupported.

## platform-blueprint-audit

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-5-hosting-ui.
- Dependencies: blueprint-deterministic-evaluator, platform-service-request-dispatch, platform-eula-training-provenance. Group dependencies: none.
- Planner touchpoints: platform.
- Proposed seam: AuditIntent, ExecutorIntent::Audit. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:169.
- Connection / limitation / follow-up: Example relates audit source and rights and retains evaluated/unevaluated rule sets; no rule execution, reproducible report or customer finding is generated.

## platform-blueprint-engine-baseline

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-6-expert-model.
- Dependencies: platform-architecture-evaluation-baselines. Group dependencies: none.
- Planner touchpoints: platform/src/dave.rs; platform/tests; blueprint.
- Proposed seam: EnginePromotionIntent. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:169.
- Connection / limitation / follow-up: Example retains baseline/candidate/compatibility/rollback requirements, explicitly disconnected from evaluated behavior; no Dave replacement or model is served.

## platform-ci-request-executor

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-4-ci-tasks.
- Dependencies: platform-request-cancel-reconcile, runtime-grant-runner-provisioning, forgectl-run-ci-uses-v2-execution-attempts. Group dependencies: none.
- Planner touchpoints: platform/src; platform/tests; ctl/docs/architecture.md.
- Proposed seam: ExecutorIntent::Ci. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:68.
- Connection / limitation / follow-up: Customer source/admission/operation remain typed; installed protected flowd transport and receipt authority are explicitly external and unsupported, never a ctl application link.

## platform-consented-audit-dataset

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-6-expert-model.
- Dependencies: platform-blueprint-audit, platform-eula-training-provenance, platform-hosting-ui-product-acceptance. Group dependencies: none.
- Planner touchpoints: platform; blueprint/docs/research-program.md; blueprint/tests.
- Proposed seam: DatasetIntent, CurrentRights. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:112.
- Connection / limitation / follow-up: Example relates dataset source/tenant rights; reviewed labels, independent families and current effective consent are unverified. No dataset admission occurs.

## platform-customer-deploy-executor

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-5-hosting-ui.
- Dependencies: platform-request-cancel-reconcile, melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, platform-customer-telemetry, runtime-grant-profile-release-evidence, platform-ci-request-executor, melt-runbook-operator-authentication. Group dependencies: none.
- Planner touchpoints: platform/src; platform/tests; platform/docs/architecture.md.
- Proposed seam: ExecutorIntent::Deployment. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:69.
- Connection / limitation / follow-up: Example relates runtime build provenance; artifact verification, signed approval, retained-volume fencing, readiness/rollback and deployment execution remain unavailable.

## platform-customer-telemetry

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-5-hosting-ui.
- Dependencies: platform-projects-service-enablement, fastenv-runtime-telemetry, melt-runtime-fastenv-provider. Group dependencies: none.
- Planner touchpoints: platform/src; platform/tests/stage5_hosting.rs; melt/crates/melt-cli; melt/crates/melt-telemetry.
- Proposed seam: TelemetryQueryIntent. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:138.
- Connection / limitation / follow-up: Example relates tenant/project/incarnation and runtime telemetry; no real collector/query/retention or authorized response is provided.

## platform-eula-training-provenance

- Snapshot status: specced; dependency-ready: true. Group(s): platform.
- Dependencies: platform-owner-recovery-training-policy. Group dependencies: none.
- Planner touchpoints: platform/src; platform/tests; platform/docs/prd.md.
- Proposed seam: RightsIntent, CurrentRights. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:112.
- Connection / limitation / follow-up: Example relates source/tenant through rights/audit/dataset; versioned terms/effective rights recheck remains authority-owned. No permanent consent boolean or prior-model retirement is invented.

## platform-expert-model

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-6-expert-model.
- Dependencies: platform-blueprint-engine-baseline, platform-hosting-ui-product-acceptance, platform-consented-audit-dataset. Group dependencies: none.
- Planner touchpoints: platform.
- Proposed seam: EnginePromotionIntent. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:169.
- Connection / limitation / follow-up: Example retains independent held-out/compatibility/rollback requirements; training, serving, evaluated promotion and baseline thresholds explicitly disconnected.

## platform-hosting-ui-product-acceptance

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-5-hosting-ui.
- Dependencies: platform-customer-deploy-executor, platform-customer-telemetry, platform-surface-publication, platform-key-loss-recovery. Group dependencies: none.
- Planner touchpoints: platform/tests; platform/docs/prd.md; platform/docs/architecture.md.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: Executed hosting/browser/role/accessibility/responsive customer journeys are prohibited in this pass. Surface/telemetry/deployment proposals are related, never acceptance evidence.

## platform-key-loss-recovery

- Snapshot status: specced; dependency-ready: false. Group(s): platform.
- Dependencies: platform-owner-agent-enrollment. Group dependencies: none.
- Planner touchpoints: platform/src; platform/src/bin/sf; platform/tests/onboarding_acceptance.rs; platform/docs/onboarding.md.
- Proposed seam: OwnerProofIntent, RecoveryOwnerAuthority. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:91.
- Connection / limitation / follow-up: Example relates tenant only; recovery-key possession, scoped challenge consumption, recovery grants and old-agent invalidation are unsupported. Browser/support do not substitute.

## platform-org-vm-acceptance

- Snapshot status: specced; dependency-ready: false. Group(s): platform.
- Dependencies: fastenv-ext-vm-per-org, platform-runtime-vision-acceptance, platform-customer-deploy-executor. Group dependencies: none.
- Planner touchpoints: platform/tests; platform/docs/architecture.md; platform/docs/prd.md; crates/fastenv/docs/migration-note.md.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: Real cross-organization VM isolation and lifecycle acceptance cannot be represented by PlacementIntent. No host privilege, VM probe or fixture is requested.

## platform-owner-agent-enrollment

- Snapshot status: specced; dependency-ready: false. Group(s): platform.
- Dependencies: platform-recovery-key-provisioning, platform-projects-service-enablement. Group dependencies: none.
- Planner touchpoints: platform/src; platform/src/bin/sf; platform/tests; platform/docs/architecture.md.
- Proposed seam: OwnerProofIntent, OwnerAction::EnrollAgent. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:90.
- Connection / limitation / follow-up: Example relates tenant only; existing recovery-key holder proof must authorize new agent. No enrollment or browser credential path is enabled.

## platform-recovery-key-provisioning

- Snapshot status: specced; dependency-ready: true. Group(s): platform.
- Dependencies: platform-owner-recovery-training-policy. Group dependencies: none.
- Planner touchpoints: platform/src; platform/src/bin/sf; platform/tests; platform/docs/onboarding.md.
- Proposed seam: OwnerProofIntent, OwnerAction. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:90.
- Connection / limitation / follow-up: Example retains provision/rotate/revoke action and single-use challenge requirements; key generation, backup, custody and durable owner proof are absent.

## platform-request-cancel-reconcile

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-4-ci-tasks.
- Dependencies: platform-service-request-dispatch. Group dependencies: none.
- Planner touchpoints: platform/src/requests.rs; platform/src/worker.rs; platform/tests.
- Proposed seam: OperationIdentity, DispatchState, DurableDispatch. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:48.
- Connection / limitation / follow-up: Example transfers exact operation/cancellation IDs; unknown/cancel/cleanup stay explicit. No canceled success result or reconcile state is persisted.

## platform-runtime-vision-acceptance

- Snapshot status: specced; dependency-ready: false. Group(s): platform.
- Dependencies: melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, fastenv-network-datagrams, runtime-grant-profile-release-evidence, platform-task-request-executor, melt-scheduler-recovery-acceptance. Group dependencies: none.
- Planner touchpoints: platform/tests/git_roundtrip.sh; platform/tests; platform/docs/architecture.md; platform/docs/prd.md.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: End-to-end customer/credential/runtime proof needs actual native processes and independent defeat evidence. Compile-only connections cannot satisfy it; no probes or tests.

## platform-service-request-dispatch

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-4-ci-tasks.
- Dependencies: platform-source-snapshot-pinning, platform-artifact-access-retention, platform-billable-service-admission, platform-eula-training-provenance, platform-recovery-key-provisioning. Group dependencies: none.
- Planner touchpoints: platform/src/requests.rs; platform/src/worker.rs; platform/tests/service_requests.rs.
- Proposed seam: CustomerWorkIntent, DurableDispatch. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:48.
- Connection / limitation / follow-up: Example relates request/outbox IDs and transfers source/executor identity; durable ownership, submit/query, cancellation, artifact/usage reconciliation are unsupported.

## platform-source-snapshot-pinning

- Snapshot status: specced; dependency-ready: true. Group(s): platform.
- Dependencies: platform-projects-service-enablement. Group dependencies: none.
- Planner touchpoints: platform/src/requests.rs; platform/src; platform/tests/service_requests.rs.
- Proposed seam: SourceIntent, SnapshotAuthority. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:11.
- Connection / limitation / follow-up: Example transfers immutable manifest and relates rights lineage; no source retention, current permission check, content pin or storage operation is performed.

## platform-surface-publication

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-5-hosting-ui.
- Dependencies: platform-authorized-api-catalog, studio-vamp-checks, melt-wham-demo-adapter. Group dependencies: none.
- Planner touchpoints: platform/src; platform/tests; platform/docs/ui-scheme.md; melt/examples/wham-demo.
- Proposed seam: SurfaceIntent, PublicationAuthority. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:139.
- Connection / limitation / follow-up: Example relates catalog scope but retains executed evidence digests as unverified inputs; no preview, role journey, accessibility check or publication/revocation occurs.

## platform-task-request-executor

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-4-ci-tasks.
- Dependencies: platform-request-cancel-reconcile, melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, runtime-grant-profile-release-evidence. Group dependencies: none.
- Planner touchpoints: platform/src; platform/tests; platform/docs/architecture.md.
- Proposed seam: ExecutorIntent::Task. Breadcrumb: platform/src/customer_work.rs / owner_recovery.rs / data_rights.rs / telemetry_catalog.rs / blueprint_audit.rs:68.
- Connection / limitation / follow-up: Example composes service kind with runtime recipe and operation; task image/profile/deadline acceptance, bounded execution and output/artifact receipt remain unsupported.

## platform-tasks-ci-acceptance

- Snapshot status: specced; dependency-ready: false. Group(s): platform, stage-4-ci-tasks.
- Dependencies: platform-task-request-executor, platform-ci-request-executor, platform-runtime-vision-acceptance, platform-artifact-access-retention, runtime-grant-runner-provisioning. Group dependencies: none.
- Planner touchpoints: platform.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: Independent real task/protected-CI customer acceptance is a test outcome. Task/CI proposal paths remain explicitly unsupported, no fake execution or receipt.

## runtime-efficiency-bench

- Snapshot status: specced; dependency-ready: false. Group(s): fastenv.
- Dependencies: fastenv-seam-services, melt-scheduler-recovery-acceptance, melt-runtime-credential-orchestration. Group dependencies: none.
- Planner touchpoints: crates/fastenv/benches; crates/fastenv/src/bench.rs; melt/crates/melt-worker/src/worker.rs; docs/technical/runtime-architecture/11-testing.md.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: Performance outcome requires representative benchmarks and footprint measurements, forbidden here. No numbers or efficiency claims are fabricated.

## runtime-grant-profile-release-evidence

- Snapshot status: specced; dependency-ready: false. Group(s): repo.
- Dependencies: fastenv-seam-services, fastenv-runtime-storage-quota, fastenv-defeat-run-i5, runtime-grant-runner-provisioning, fastenv-native-foundation-conformance. Group dependencies: none.
- Planner touchpoints: ci; scripts/ci-gates.sh; docs/engineering-strategy.md; ctl/docs/technical/ci-sandbox-backends.md.
- Proposed seam: ProtectedRunnerIntent. Breadcrumb: ctl/crates/sandbox/src/native_execution.rs / protected_runner.rs:36.
- Connection / limitation / follow-up: CiReviewPlan relates exact candidate runner requirement; no protected execution/receipt or release tag is synthesized. Required operator evidence remains external.

## runtime-grant-runner-provisioning

- Snapshot status: qa; dependency-ready: true. Group(s): repo.
- Dependencies: none. Group dependencies: none.
- Planner touchpoints: docs/engineering-strategy.md; ctl/docs/technical/ci-sandbox-backends.md; ci; scripts.
- Proposed seam: ProtectedRunnerIntent. Breadcrumb: ctl/crates/sandbox/src/native_execution.rs / protected_runner.rs:36.
- Connection / limitation / follow-up: CiReviewPlan retains operator policy, image/kernel/storage/endpoints/issuer requirements; no grants, privileges, runner provisioning or environment mutation are performed.

## runtime-sibling-placement-decision

- Snapshot status: in-progress; dependency-ready: false. Group(s): repo.
- Dependencies: runtime-design-merge. Group dependencies: none.
- Planner touchpoints: melt/docs/decisions.md; crates/fastenv/docs/prd.md.
- Proposed seam: No code seam. Breadcrumb: No new code breadcrumb.
- Connection / limitation / follow-up: Owner/canon decision work, not implementation. Current canonical independent recursive containment guides DescendantBoundary; no stale sibling label is treated as isolation or new decision recorded.

## Snapshot reconciliation

Initial 02:49 snapshot contained 87 open features. After the session pause, these 15 closed records were excluded from active scope and their decisions and implementations incorporated by merging current main into the candidate. They are baseline dependencies, not Hero Pass delivery claims:

- fastenv-runtime-storage-quota (Merged)
- forgectl-speculative-merge-queue (Merged)
- ccsd-github-app-wire-adapter (Wontfix)
- fastenv-storage-bound-feasibility (Merged)
- platform-owner-recovery-training-policy (Merged)
- fastenv-ebpf-extension-disposition (Merged)
- ccsd-proxy-transport-and-monitor (Merged)
- platform-projects-service-enablement (Merged)
- melt-support-recovery-recipient-binding (Merged)
- melt-runbook-operator-authentication (Merged)
- platform-melt-open-plan-review (Merged)
- platform-artifact-access-retention (Merged)
- melt-requirements-review-disposition (Merged)
- ctl-registry-descriptor-transport (Merged)
- melt-worker-api-transport (Merged)

Coverage: 59 features mapped to additive code breadcrumbs; 13 explicit non-code/evidence omissions. Features with code still require their ordinary implementation, tests, review and acceptance; no feature is complete because of this candidate.
