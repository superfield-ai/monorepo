# Hero Pass coverage map

Planner snapshot: 27 October 2026, read with installed forgectl (`show-plan --json`, `show-feature`) at main `61233b6b`. All 67 non-done features are listed, including dependency-blocked ones. This is a review artifact, not a tracker, acceptance result or plan mutation. The live plan stays authoritative.

Every seam location below is a `Plan:` breadcrumb line verified by search of the diff against `origin/main`. A feature marked "no code seam" has no breadcrumb. All proposal types hold unverified data. Matching fields are never authority, and no type here executes, authorizes, bills, issues credentials, or reports a success.

Application synthesis: `platform/examples/customer_work_review.rs` (compile-only, exits unsupported). Tooling synthesis: `forge_ci::selection::CiReviewPlan`. They share no code and are not connected to each other. Blueprint's `tooling/port.ts` is separate.


## blueprint-tooling-to-bun-typescript

- Status: specced; ready now: true; depends on: blueprint-import-retire-old-repo.
- Planner touchpoints: blueprint/*.py, blueprint/web/serve.py, blueprint/ci/report.py, blueprint/ci/gates.sh, blueprint/tests/, ci/Dockerfile.
- Seam: Port, Invocation, ObservedOutput, ParityObligation, `unported`. Breadcrumbs: `blueprint/tooling/port.ts:2`.
- Connection and limits: The only exported adapter throws unsupported and nothing imports it. Byte/exit parity against the legacy CLIs is the future migration contract. Checked with `bun build` only (no tsc).

## ccsd-bind-session-to-container

- Status: specced; ready now: false; depends on: ccsd-lease-for-workload, fastenv-seam-services, ccsd-proxy-transport-and-monitor, fastenv-wire-event-log-streams.
- Planner touchpoints: ccsd/crates/protocol/src/lib.rs, ccsd/crates/core/src, crates/fastenv/docs/service-seam.md, ccsd/docs/architecture.md.
- Seam: BindingIntent, LifecycleWatcher, ActivationIssuer. Breadcrumbs: `ccsd/crates/protocol/src/binding.rs:5`, `crates/fastenv/src/lifecycle.rs:29`, `melt/crates/melt-cred/src/lib.rs:16`, `platform/examples/customer_work_review.rs:68`.
- Connection and limits: The example compares binding nonce, deployment, service, generation and incarnation to the prepared identity. Watcher enrollment, signatures, freshness, image evidence and durable receipts are absent.

## ccsd-container-log-adapter

- Status: specced; ready now: false; depends on: ccsd-lease-for-workload, fastenv-runtime-log-pipeline, ccsd-proxy-transport-and-monitor, fastenv-wire-event-log-streams.
- Planner touchpoints: ccsd/crates/core/src, ccsd/docs/adr/0006-monitoring.md, ccsd/docs/adr/0010-denial-durability-and-fencing.md, crates/fastenv/src/telemetry.rs.
- Seam: MonitorSource, MonitorHealth, ProviderRevocation, DurableMonitor. Breadcrumbs: `ccsd/crates/protocol/src/log_monitor.rs:5`, `melt/crates/melt-cred/src/lib.rs:16`.
- Connection and limits: The example compares monitor source incarnation, epoch and position to the raw cursor. Protected capture, secret detection, incident persistence and deny-before-acknowledge are unsupported.

## ci-flake-audit-and-recheck-log

- Status: specced; ready now: false; depends on: ci-infrastructure-failure-classes-and-per-check-outcomes.
- Planner touchpoints: ctl/crates/core/src/plan,  ctl/forgectl,  ci/skips.sh,  ci/skips.tsv,  ci/write-test-report.py,  scripts/ci-gates.sh.
- Seam: FlakeGrade, FlakeAuditIntent. Breadcrumbs: `ctl/crates/ci/src/flake_audit.rs:7`.
- Connection and limits: CiReviewPlan checks that fixed-tree attempts belong to the candidate. Trunk equivalence, grading authority, expiry, persistence and rechecks are absent. No skip is enabled.

## ci-infrastructure-failure-classes-and-per-check-outcomes

- Status: specced; ready now: true; depends on: ci-run-records-oom-kill-as-infrastructure-failure.
- Planner touchpoints: ctl/crates/ci/src/lib.rs,  ctl/crates/ci/src/watch.rs,  ci/write-test-report.py,  scripts/ci-gates.sh.
- Seam: InfrastructureClass, CheckOutcome, CheckRecord, MemoryObservation. Breadcrumbs: `ctl/crates/ci/src/check_evidence.rs:4`.
- Connection and limits: CiReviewPlan checks that each record names the exact candidate. MemoryObservation mirrors fields `watch.rs` already measures. No classifier, rerun or report parser uses these types.

## ci-merge-runs-select-by-symbol-graph

- Status: specced; ready now: true; depends on: ci-merge-runs-select-by-package-graph.
- Planner touchpoints: ci/affected-packages.py, crates/sharp, ctl/crates/workflow/src/scope.rs, docs/engineering-strategy.md.
- Seam: Unplaceable, SymbolSelectionIntent. Breadcrumbs: `ctl/crates/ci/src/selection.rs:9`.
- Connection and limits: CiReviewPlan binds shadow selection to the candidate and keeps the package baseline and unplaceable fallbacks. No graph analysis runs and no selection changes.

## ci-per-check-evidence-carry-forward

- Status: specced; ready now: false; depends on: ci-infrastructure-failure-classes-and-per-check-outcomes, forgectl-speculative-merge-queue.
- Planner touchpoints: ctl/forgectl (check-merge-ready,  run-ci,  merge-feature),  ctl/crates/core,  ci/affected-packages.py.
- Seam: InputFingerprint, FingerprintState, EvidenceMode, CarryForwardIntent. Breadcrumbs: `ctl/crates/ci/src/check_evidence.rs:4`, `ctl/crates/core/src/evidence.rs:7`.
- Connection and limits: CiReviewPlan checks the carry destination is the job candidate. Closure, read-set and environment fingerprints are unverified. No evidence is reused or relabeled.

## ctl-agent-sandbox-on-fastenv

- Status: specced; ready now: false; depends on: ctl-ci-fastenv-backend, ctl-nested-containers-via-fastenv, ctl-agent-runtime-decision, melt-runtime-credential-orchestration, ccsd-proxy-transport-and-monitor, fastenv-network-protocol-compat.
- Planner touchpoints: ctl/crates/agent/src, ctl/workctl, ctl/crates/sandbox/src, ctl/docs/architecture.md.
- Seam: NativeProfile::VendorAgent, NativeEvidence, NativeExecutionAdapter. Breadcrumbs: `ctl/crates/sandbox/src/native_execution.rs:4`.
- Connection and limits: Vendor login parity, monitored credentials and the operator switch are required evidence, never supplied. Docker remains the only sandbox.

## ctl-ci-fastenv-backend

- Status: specced; ready now: false; depends on: fastenv-seam-services, fastenv-runtime-storage-quota, runtime-grant-profile-release-evidence, fastenv-network-protocol-compat.
- Planner touchpoints: ctl/crates/sandbox/src/backend.rs, ctl/crates/ci/src/ci_sandbox.rs, ctl/crates/ci/src/job_evidence_writer.rs, ctl/docs/technical/ci-sandbox-backends.md.
- Seam: NativeJobIntent, NativeExecutionAdapter, ExecutionObservation. Breadcrumbs: `ctl/crates/sandbox/src/native_execution.rs:4`.
- Connection and limits: CiReviewPlan ties the job to the protected runner and candidate. No native launch, receipt verification or backend selection exists. `ExecutionObservation::ObservedExit` is a vocabulary entry, not a producer.

## ctl-nested-containers-via-fastenv

- Status: specced; ready now: false; depends on: ctl-ci-fastenv-backend, fastenv-policy-tightening-transaction, fastenv-recursive-containment, melt-runtime-testhelpers-native.
- Planner touchpoints: ctl/crates/sandbox/src/backend.rs, ctl/crates/ci/src/exec.rs, ctl/crates/flowd/src, crates/fastenv/src/service.rs.
- Seam: NativeProfile::RecursiveServiceFixtures, NativeEvidence, DescendantIntent. Breadcrumbs: `ctl/crates/sandbox/src/native_execution.rs:4`.
- Connection and limits: Independent parent authority and cleanup are required evidence. No recursive launch adapter or passed profile exists.

## fastenv-ci-regression-coverage

- Status: qa; ready now: true; depends on: none.
- Planner touchpoints: ci/select-packages.sh, scripts/ci-gates.sh, ci/skips.tsv, ci/not-run-in-ci.tsv, crates/fastenv/tests.
- Seam: none. No breadcrumb.
- Connection and limits: Executed regression and selector coverage; tests may not be created or run in a Hero Pass. No code seam.

## fastenv-controller-reservations

- Status: specced; ready now: false; depends on: fastenv-wire-lifecycle-server.
- Planner touchpoints: crates/fastenv/src/service.rs, crates/fastenv/src/journal.rs, crates/fastenv/src, crates/fastenv/tests.
- Seam: ReservationIntent, CapacityState. Breadcrumbs: `crates/fastenv/src/reservations.rs:5`.
- Connection and limits: The example compares reservation scope and generation to the execution. `CapacityState::Unknown` is never free capacity. No reservation store, epoch or recovery exists.

## fastenv-credential-activation

- Status: specced; ready now: false; depends on: ccsd-bind-session-to-container, fastenv-seam-services.
- Planner touchpoints: crates/fastenv/src/service.rs, crates/fastenv/src/ns/mod.rs, crates/fastenv/src/deployment.rs, crates/fastenv/docs/service-seam.md.
- Seam: PreparedIdentity (activation_nonce), StartRecipe ordering. Breadcrumbs: `crates/fastenv/src/lifecycle.rs:16`, `crates/fastenv/src/lifecycle.rs:29`, `platform/examples/customer_work_review.rs:68`.
- Connection and limits: StartRecipe orders consume-before-release and the example compares the binding nonce to the prepared nonce. No durable single-use consumption or entry barrier exists.

## fastenv-defeat-run-i5

- Status: specced; ready now: false; depends on: fastenv-launcher-from-melt, fastenv-ci-regression-coverage.
- Planner touchpoints: crates/fastenv/src/ns/seccomp.rs, crates/fastenv/src/security_regression.rs, crates/fastenv/docs/redesign-architecture.md, ci/not-run-in-ci.tsv.
- Seam: none. No breadcrumb.
- Connection and limits: Adversarial isolation execution (a defeat run). No code seam, no probe, no claim of I5 proof.

## fastenv-docker-app-profile-completion

- Status: coded; ready now: true; depends on: fastenv-docker-backend, ctl-registry-descriptor-transport.
- Planner touchpoints: crates/fastenv/src/docker, crates/fastenv/src/conformance/docker.rs, melt/crates/melt-runtime/tests/docker_conformance.rs.
- Seam: PlacementIntent::DockerLocalApp. Breadcrumbs: `crates/fastenv/src/placement.rs:3`.
- Connection and limits: Intent vocabulary only. The optional Docker backend is untouched. Docker resource, network and log adapters and conformance remain with the feature.

## fastenv-ext-vm-design

- Status: specced; ready now: false; depends on: fastenv-general-runtime-design, fastenv-network-protocol-compat.
- Planner touchpoints: crates/fastenv/src/guest_harness.rs, crates/fastenv/src/host_control_plane.rs, crates/fastenv/docs/migration-note.md, crates/fastenv/docs/architecture.md.
- Seam: none. No breadcrumb.
- Connection and limits: Architectural comparison and design decisions. No code seam. PlacementIntent::OrgVm only names fields a design may need.

## fastenv-ext-vm-per-org

- Status: specced; ready now: false; depends on: fastenv-ext-vm-design, fastenv-seam-services.
- Planner touchpoints: crates/fastenv/src/host_control_plane.rs, crates/fastenv/src/guest_harness.rs, crates/fastenv/src/deployment.rs, crates/fastenv/docs/migration-note.md.
- Seam: PlacementIntent::OrgVm. Breadcrumbs: `crates/fastenv/src/placement.rs:3`.
- Connection and limits: Guest attestation, VM lifecycle, trusted ancestry and tenant isolation are unavailable.

## fastenv-launcher-from-melt

- Status: specced; ready now: false; depends on: fastenv-runtime-journal-recovery, fastenv-runtime-admission-storage, fastenv-socket-sender-binding, fastenv-ci-regression-coverage.
- Planner touchpoints: melt/crates/melt-runtime/src/launch.rs, melt/crates/melt-runtime/src/rootless.rs, melt/crates/melt-runtime/src/seccomp.rs, melt/crates/melt-runtime/src/usage.rs, crates/fastenv/src/ns/mod.rs.
- Seam: WorkloadIntent, PreparedIdentity, SenderAndImageAuthority. Breadcrumbs: `crates/fastenv/src/lifecycle.rs:5`, `crates/fastenv/src/sender_binding.rs:6`.
- Connection and limits: StartRecipe targets a trusted native prepare shape. The working launcher is not moved or removed.

## fastenv-native-containment-prototype

- Status: specced; ready now: false; depends on: runtime-sibling-placement-decision, fastenv-wire-lifecycle-server.
- Planner touchpoints: crates/fastenv/src/ns, crates/fastenv/src/service.rs, crates/fastenv/tests.
- Seam: DescendantIntent, DescendantBoundary, TighteningPhase. Breadcrumbs: `crates/fastenv/src/containment.rs:5`.
- Connection and limits: The example checks descendant parent incarnation. No namespace, cgroup or payload is created.

## fastenv-native-foundation-conformance

- Status: specced; ready now: false; depends on: fastenv-wire-event-log-streams, fastenv-controller-reservations, fastenv-network-relay, fastenv-runtime-watchdog, fastenv-runtime-storage-quota, fastenv-defeat-run-i5, fastenv-ci-regression-coverage.
- Planner touchpoints: crates/fastenv/src/conformance, crates/fastenv/tests, melt/crates/melt-runtime/tests/provider_conformance.rs.
- Seam: none. No breadcrumb.
- Connection and limits: Executed real-runtime conformance. No code seam, no suite added or run.

## fastenv-network-datagrams

- Status: specced; ready now: false; depends on: fastenv-network-protocol-compat, fastenv-socket-sender-binding.
- Planner touchpoints: crates/fastenv/src/ns/mod.rs, crates/fastenv/src/service.rs, melt/crates/melt-quic, platform/tests.
- Seam: EndpointIntent::Datagram, NetworkIntent. Breadcrumbs: `crates/fastenv/src/network.rs:5`.
- Connection and limits: Endpoint vocabulary only. Bounded named datagrams, leases and any UDP/QUIC route are absent.

## fastenv-network-protocol-compat

- Status: specced; ready now: false; depends on: fastenv-network-relay.
- Planner touchpoints: platform/src, platform/tests/git_roundtrip.sh, melt/crates/melt-quic, crates/fastenv/docs/service-seam.md.
- Seam: EndpointIntent (vocabulary only). Breadcrumbs: `crates/fastenv/src/network.rs:5`.
- Connection and limits: Compatibility probes against real workloads are executed evidence and are omitted. The endpoint classes only name the gap.

## fastenv-network-relay

- Status: specced; ready now: false; depends on: fastenv-runtime-admission-storage, fastenv-wire-lifecycle-server, fastenv-socket-sender-binding.
- Planner touchpoints: crates/fastenv/src/ns/mod.rs, crates/fastenv/src/service.rs, melt/crates/melt-runtime/src/net.rs, crates/fastenv/docs/redesign-architecture.md.
- Seam: NetworkIntent, EndpointIntent::Tcp/Http/Unix. Breadcrumbs: `crates/fastenv/src/network.rs:5`.
- Connection and limits: The example checks the grant targets the execution incarnation and generation. Grant resolution, relay ownership and revocation are absent. No ambient network is enabled.

## fastenv-policy-tightening-transaction

- Status: specced; ready now: false; depends on: fastenv-recursive-containment, fastenv-socket-sender-binding.
- Planner touchpoints: crates/fastenv/src/socket_grant.rs, crates/fastenv/src/journal.rs, crates/fastenv/src/service.rs, crates/fastenv/tests.
- Seam: TighteningPhase, DescendantIntent. Breadcrumbs: `crates/fastenv/src/containment.rs:5`.
- Connection and limits: Phase vocabulary only. No transaction, crash recovery or attenuation exists.

## fastenv-recursive-containment

- Status: specced; ready now: false; depends on: fastenv-native-containment-prototype, fastenv-seam-services.
- Planner touchpoints: crates/fastenv/src/ns, crates/fastenv/src/service.rs, crates/fastenv/src/job, crates/fastenv/tests.
- Seam: DescendantIntent, DescendantBoundary. Breadcrumbs: `crates/fastenv/src/containment.rs:5`.
- Connection and limits: Parent linkage is a structural comparison. Ancestry ceilings and independent child isolation need a real backend.

## fastenv-registry-live-source

- Status: specced; ready now: false; depends on: ctl-registry-descriptor-transport, fastenv-registry-authorized-cache, fastenv-socket-sender-binding.
- Planner touchpoints: crates/fastenv/src/layer_cache.rs, crates/fastenv/src/backend.rs, crates/fastenv/tests.
- Seam: SenderAndImageAuthority::authorize_image. Breadcrumbs: `crates/fastenv/src/sender_binding.rs:6`.
- Connection and limits: Image authorization takes a verified sender, including for cache hits. The registry fetch and current-source adapter are absent.

## fastenv-runtime-log-pipeline

- Status: specced; ready now: false; depends on: fastenv-runtime-admission-storage, fastenv-wire-lifecycle-server.
- Planner touchpoints: crates/fastenv/src/service.rs, crates/fastenv/src/telemetry.rs, crates/anomaly, ccsd/docs/adr/0006-monitoring.md.
- Seam: RawMonitorCursor, PublicLogCursor, StreamIntent. Breadcrumbs: `crates/fastenv/src/log_pipeline.rs:6`.
- Connection and limits: The two cursor types over `backend::LogCursor` cannot be mixed. The example checks incarnation of both. Capture, redaction, spooling and loss policy are absent.

## fastenv-runtime-telemetry

- Status: specced; ready now: false; depends on: fastenv-network-relay, runtime-collector-egress-decision, fastenv-wire-lifecycle-server.
- Planner touchpoints: crates/fastenv/src/telemetry.rs, melt/crates/melt-runtime/src/usage.rs, crates/anomaly, melt/docs/design/telemetry-conventions.md.
- Seam: TelemetryIntent. Breadcrumbs: `crates/fastenv/src/log_pipeline.rs:31`.
- Connection and limits: The example checks scope and incarnation against the execution. No collector, export or attribution store exists.

## fastenv-runtime-watchdog

- Status: specced; ready now: false; depends on: fastenv-wire-lifecycle-server.
- Planner touchpoints: crates/fastenv/src/service.rs, crates/fastenv/src/run_cgroup.rs, crates/fastenv/src/deployment.rs.
- Seam: DeadlineIntent. Breadcrumbs: `crates/fastenv/src/containment.rs:5`.
- Connection and limits: Names the incarnation and deadline only. The independent watchdog, durable enrollment and kill enforcement are absent, so no deadline guarantee is implied.

## fastenv-seam-services

- Status: specced; ready now: false; depends on: fastenv-runtime-telemetry, runtime-sibling-placement-decision, fastenv-native-foundation-conformance, fastenv-network-protocol-compat.
- Planner touchpoints: crates/fastenv/src/service.rs, crates/fastenv/src/main.rs, crates/fastenv/src/deployment.rs, crates/fastenv/docs/service-seam.md.
- Seam: WorkloadIntent, ExecutionIdentity, PlacementIntent, Obligation. Breadcrumbs: `crates/fastenv/src/lifecycle.rs:5`, `crates/fastenv/src/placement.rs:3`.
- Connection and limits: Existing wire identities are reused. No lifecycle service starts and no profile is registered.

## fastenv-socket-sender-binding

- Status: specced; ready now: true; depends on: fastenv-socket-grant, fastenv-runtime-journal-recovery.
- Planner touchpoints: crates/fastenv/src/socket_grant.rs, crates/fastenv/src/service.rs, crates/fastenv/tests/socket_grant.rs.
- Seam: SenderObservation, SenderAndImageAuthority, ExecutionIdentity. Breadcrumbs: `crates/fastenv/src/lifecycle.rs:16`, `crates/fastenv/src/sender_binding.rs:6`.
- Connection and limits: The example compares the sender's full execution identity to the prepared one. Per-message provenance and pid/boot reuse verification are absent. Equality is not authorization.

## fastenv-wire-event-log-streams

- Status: specced; ready now: false; depends on: fastenv-wire-lifecycle-server, fastenv-runtime-log-pipeline.
- Planner touchpoints: crates/fastenv/src/backend.rs, crates/fastenv/src/service.rs, crates/fastenv/tests.
- Seam: StreamIntent<C>, RawMonitorCursor, PublicLogCursor. Breadcrumbs: `crates/fastenv/src/log_pipeline.rs:6`.
- Connection and limits: Typed cursors only. No opcode, stream transport, reconnect snapshot or backpressure exists.

## fastenv-wire-lifecycle-server

- Status: specced; ready now: false; depends on: fastenv-launcher-from-melt, fastenv-socket-sender-binding, fastenv-registry-live-source, fastenv-runtime-admission-storage.
- Planner touchpoints: crates/fastenv/src/service.rs, crates/fastenv/src/backend.rs, crates/fastenv/src/journal.rs, crates/fastenv/tests.
- Seam: WorkloadIntent, PreparedIdentity, SenderAndImageAuthority. Breadcrumbs: `crates/fastenv/src/lifecycle.rs:5`, `crates/fastenv/src/sender_binding.rs:6`.
- Connection and limits: Reuses wire scope, request and generation. Journal-backed operations, watch and recovery are unsupported.

## forgectl-dynamic-lanes-and-pending-batches

- Status: specced; ready now: false; depends on: forgectl-speculative-merge-queue, ci-merge-runs-select-by-symbol-graph, ci-loop-measures-queue-wait-cpu-and-token-cost.
- Planner touchpoints: ctl/forgectl,  ctl/crates/core,  crates/sharp.
- Seam: InterferenceEdge, PendingBatchIntent, PendingBatchComposer. Breadcrumbs: `ctl/crates/core/src/batches.rs:5`.
- Connection and limits: CiReviewPlan checks batch trunk and membership. Interference extraction, composition and admission are absent. The singleton queue stays authoritative.

## melt-agent-flow-runtime

- Status: specced; ready now: false; depends on: melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, melt-runbook-operator-authentication.
- Planner touchpoints: melt/crates/melt-flow, melt/examples/agent-graph, melt/docs/architecture.md.
- Seam: GraphIntent, NodeIntent, ActionIntent, GraphAuthority. Breadcrumbs: `melt/crates/melt-flow/src/graph.rs:3`, `melt/crates/melt-flow/src/lib.rs:5`.
- Connection and limits: The example checks edges exist and workload deployment scope. Cycles, durable effects, approvals and cancellation are not executed or verified.

## melt-deploy-compose-ramp

- Status: specced; ready now: false; depends on: melt-runtime-fastenv-provider, fastenv-docker-app-profile-completion.
- Planner touchpoints: melt/crates/melt-cli/src, melt/docs/design/deploy.md, melt/crates/melt-runtime/tests.
- Seam: ComposeReview, ConversionIssue. Breadcrumbs: `melt/crates/melt-runtime/src/compose_plan.rs:5`.
- Connection and limits: The example checks provenance for the same service. No Compose parser, exporter or runnable output exists.

## melt-runtime-credential-orchestration

- Status: specced; ready now: false; depends on: fastenv-credential-activation, ccsd-container-log-adapter, ccsd-proxy-transport-and-monitor.
- Planner touchpoints: melt/crates/melt-runtime/src/lib.rs, melt/crates/melt-cred/src, melt/docs/design/runtime.md, melt/docs/design/deploy.md.
- Seam: StartRecipe, StartStep, CredentialMode, Compensation. Breadcrumbs: `melt/crates/melt-cred/src/lib.rs:16`, `melt/crates/melt-runtime/src/credential_start.rs:5`, `platform/examples/customer_work_review.rs:68`.
- Connection and limits: `StartRecipe::describe` returns an ordered review artifact only. No store mutation, proxy issue, rollback or reconcile executor exists.

## melt-runtime-delete-launcher

- Status: specced; ready now: false; depends on: melt-runtime-native-default.
- Planner touchpoints: melt/crates/melt-runtime/src, melt/crates/melt-runtime/Cargo.toml, scripts/product-deps.toml, melt/docs/architecture.md.
- Seam: ProviderIntent::ExistingLocal. Breadcrumbs: `melt/crates/melt-runtime/src/provider_migration.rs:6`.
- Connection and limits: ExistingLocal is retained as a transition vocabulary entry. No launcher or dependency is removed.

## melt-runtime-fastenv-provider

- Status: specced; ready now: false; depends on: fastenv-seam-services, fastenv-backend-trait, fastenv-wire-event-log-streams.
- Planner touchpoints: melt/crates/melt-runtime/src/lib.rs, melt/crates/melt-cli/src, melt/docs/design/deploy.md, melt/docs/design/runtime.md.
- Seam: ProviderIntent, DeploymentIntent, Observed<T>. Breadcrumbs: `melt/crates/melt-runtime/src/provider_migration.rs:6`, `platform/examples/customer_work_review.rs:68`.
- Connection and limits: The example checks desired and prepared scope, generation and provenance. No provider is registered with Runtime.

## melt-runtime-native-default

- Status: specced; ready now: false; depends on: melt-runtime-testhelpers-native, platform-runtime-vision-acceptance, runtime-efficiency-bench, runtime-grant-profile-release-evidence.
- Planner touchpoints: melt/crates/melt-runtime/src/lib.rs, melt/crates/melt-cli/src, melt/docs/design/runtime.md, melt/README.md.
- Seam: ProviderIntent::Native. Breadcrumbs: `melt/crates/melt-runtime/src/provider_migration.rs:6`.
- Connection and limits: Defaults are unchanged. Cutover needs real profile and consumer acceptance.

## melt-runtime-testhelpers-native

- Status: specced; ready now: false; depends on: melt-runtime-fastenv-provider, fastenv-runtime-storage-quota, fastenv-network-protocol-compat.
- Planner touchpoints: melt/crates/melt-runtime/src/testpg.rs, melt/crates/melt-runtime/src/testmail.rs, melt/crates/melt-runtime/src/testrt.rs, melt/crates/melt-runtime/tests.
- Seam: ProviderIntent, Observed<T>. Breadcrumbs: `melt/crates/melt-runtime/src/provider_migration.rs:6`.
- Connection and limits: No test helper or fixture is changed. Existing helpers remain.

## melt-scheduler

- Status: specced; ready now: false; depends on: fastenv-seam-services, melt-task-effect-idempotency, fastenv-controller-reservations, melt-worker-api-transport.
- Planner touchpoints: melt/crates/melt-runtime/src/lib.rs, melt/crates/melt-queue/src/lib.rs, melt/crates/melt-worker/src/worker.rs, melt/docs/design/scheduler.md.
- Seam: SchedulerIntent, WorkerActivity, SchedulerAuthority, ReservationIntent. Breadcrumbs: `melt/crates/melt-runtime/src/scheduler.rs:7`.
- Connection and limits: The example checks reservation scope and generation against the execution. Activity is an observation, not authority. No scaling, drain or backoff process runs.

## melt-scheduler-event-sources

- Status: specced; ready now: false; depends on: melt-worker-api-transport, melt-scheduler.
- Planner touchpoints: melt/crates/melt-runtime, melt/crates/melt-queue, melt/docs/design/scheduler.md, melt/docs/design/deploy.md.
- Seam: TriggerIntent, MissedRuns. Breadcrumbs: `melt/crates/melt-runtime/src/scheduler.rs:7`.
- Connection and limits: Source authentication, durable deduplication and cursors need focused adapters; none exists.

## melt-scheduler-recovery-acceptance

- Status: specced; ready now: false; depends on: melt-scheduler, melt-worker-api-transport, melt-runtime-fastenv-provider.
- Planner touchpoints: melt/crates/melt-runtime/tests, melt/crates/melt-worker/tests, melt/crates/melt-queue/tests.
- Seam: none. No breadcrumb.
- Connection and limits: Executed crash-recovery acceptance. No code seam.

## platform-architecture-evaluation-baselines

- Status: specced; ready now: false; depends on: platform-consented-audit-dataset.
- Planner touchpoints: platform, blueprint/docs/research-program.md, blueprint/tests.
- Seam: none. No breadcrumb.
- Connection and limits: Independent baseline research and measurements. No code seam. EnginePromotionIntent requires external digests only.

## platform-authorized-api-catalog

- Status: specced; ready now: false; depends on: platform-projects-service-enablement, platform-owner-agent-enrollment, platform-customer-deploy-executor.
- Planner touchpoints: platform/src, platform/tests, platform/docs/ui-scheme.md.
- Seam: CatalogIntent. Breadcrumbs: `platform/src/telemetry_catalog.rs:8`.
- Connection and limits: The example checks tenant, audience and policy against work admission. No versioned catalog or endpoint authorization exists.

## platform-blueprint-audit

- Status: specced; ready now: false; depends on: blueprint-deterministic-evaluator, platform-service-request-dispatch, platform-eula-training-provenance.
- Planner touchpoints: platform.
- Seam: AuditIntent, ExecutorIntent::Audit. Breadcrumbs: `platform/src/blueprint_audit.rs:6`, `platform/src/data_rights.rs:5`.
- Connection and limits: The example checks audit rights lineage. No rule evaluation, report or finding is produced.

## platform-blueprint-engine-baseline

- Status: specced; ready now: false; depends on: platform-architecture-evaluation-baselines.
- Planner touchpoints: platform/src/dave.rs, platform/tests, blueprint.
- Seam: EnginePromotionIntent. Breadcrumbs: `platform/src/blueprint_audit.rs:6`.
- Connection and limits: Requirement digests only; no engine is evaluated or served.

## platform-ci-request-executor

- Status: specced; ready now: false; depends on: platform-request-cancel-reconcile, runtime-grant-runner-provisioning, forgectl-run-ci-uses-v2-execution-attempts.
- Planner touchpoints: platform/src, platform/tests, ctl/docs/architecture.md.
- Seam: ExecutorIntent::Ci, ProtectedRunnerIntent. Breadcrumbs: `ctl/crates/sandbox/src/protected_runner.rs:6`, `platform/src/customer_work.rs:68`.
- Connection and limits: Protected flowd transport and receipt verification stay external. The application never links ctl.

## platform-consented-audit-dataset

- Status: specced; ready now: false; depends on: platform-blueprint-audit, platform-eula-training-provenance, platform-hosting-ui-product-acceptance.
- Planner touchpoints: platform, blueprint/docs/research-program.md, blueprint/tests.
- Seam: DatasetIntent, CurrentRights. Breadcrumbs: `platform/src/data_rights.rs:5`.
- Connection and limits: The example checks dataset rights lineage. Labels, families and current consent are unverified. No dataset admission occurs.

## platform-customer-deploy-executor

- Status: specced; ready now: false; depends on: platform-request-cancel-reconcile, melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, platform-customer-telemetry, runtime-grant-profile-release-evidence, platform-ci-request-executor, melt-runbook-operator-authentication.
- Planner touchpoints: platform/src, platform/tests, platform/docs/architecture.md.
- Seam: ExecutorIntent::Deployment. Breadcrumbs: `platform/src/customer_work.rs:68`.
- Connection and limits: The example checks build provenance against the runtime source artifact. Artifact verification, approval, fencing, readiness and rollback are absent.

## platform-customer-telemetry

- Status: specced; ready now: false; depends on: platform-projects-service-enablement, fastenv-runtime-telemetry, melt-runtime-fastenv-provider.
- Planner touchpoints: platform/src, platform/tests/stage5_hosting.rs, melt/crates/melt-cli, melt/crates/melt-telemetry.
- Seam: TelemetryQueryIntent. Breadcrumbs: `platform/src/telemetry_catalog.rs:8`.
- Connection and limits: The example checks tenant, project and incarnation. No collector, query or retention exists.

## platform-expert-model

- Status: specced; ready now: false; depends on: platform-blueprint-engine-baseline, platform-hosting-ui-product-acceptance, platform-consented-audit-dataset.
- Planner touchpoints: platform.
- Seam: EnginePromotionIntent. Breadcrumbs: `platform/src/blueprint_audit.rs:6`, `platform/src/data_rights.rs:5`.
- Connection and limits: Independent held-out, compatibility and rollback digests only. No training or serving.

## platform-hosting-ui-product-acceptance

- Status: specced; ready now: false; depends on: platform-customer-deploy-executor, platform-customer-telemetry, platform-surface-publication, platform-key-loss-recovery.
- Planner touchpoints: platform/tests, platform/docs/prd.md, platform/docs/architecture.md.
- Seam: none. No breadcrumb.
- Connection and limits: Executed hosting/browser/role journeys. No code seam.

## platform-key-loss-recovery

- Status: specced; ready now: false; depends on: platform-owner-agent-enrollment.
- Planner touchpoints: platform/src, platform/src/bin/sf, platform/tests/onboarding_acceptance.rs, platform/docs/onboarding.md.
- Seam: OwnerProofIntent, OwnerAction::RecoverLostAgentKeys, RecoveryOwnerAuthority. Breadcrumbs: `platform/src/owner_recovery.rs:6`.
- Connection and limits: The example checks owner action tenant only. Possession, challenge consumption and invalidation are unsupported.

## platform-org-vm-acceptance

- Status: specced; ready now: false; depends on: fastenv-ext-vm-per-org, platform-runtime-vision-acceptance, platform-customer-deploy-executor.
- Planner touchpoints: platform/tests, platform/docs/architecture.md, platform/docs/prd.md, crates/fastenv/docs/migration-note.md.
- Seam: none. No breadcrumb.
- Connection and limits: Executed cross-organization VM acceptance. No code seam.

## platform-owner-agent-enrollment

- Status: specced; ready now: true; depends on: platform-recovery-key-provisioning, platform-projects-service-enablement.
- Planner touchpoints: platform/src, platform/src/bin/sf, platform/tests, platform/docs/architecture.md.
- Seam: OwnerProofIntent, OwnerAction::EnrollAgent. Breadcrumbs: `platform/src/owner_recovery.rs:6`.
- Connection and limits: Tenant match is not possession proof. No enrollment path exists.

## platform-request-cancel-reconcile

- Status: specced; ready now: false; depends on: platform-service-request-dispatch.
- Planner touchpoints: platform/src/requests.rs, platform/src/worker.rs, platform/tests.
- Seam: OperationIdentity, DispatchState, DurableDispatch::cancel. Breadcrumbs: `platform/src/customer_work.rs:48`.
- Connection and limits: The example transfers the cancellation id. Unknown, cancel-pending and cleanup states are explicit. Nothing is persisted.

## platform-runtime-vision-acceptance

- Status: specced; ready now: false; depends on: melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, fastenv-network-datagrams, runtime-grant-profile-release-evidence, platform-task-request-executor, melt-scheduler-recovery-acceptance.
- Planner touchpoints: platform/tests/git_roundtrip.sh, platform/tests, platform/docs/architecture.md, platform/docs/prd.md.
- Seam: none. No breadcrumb.
- Connection and limits: End-to-end executed acceptance. No code seam.

## platform-service-request-dispatch

- Status: specced; ready now: false; depends on: platform-source-snapshot-pinning, platform-artifact-access-retention, platform-billable-service-admission, platform-eula-training-provenance, platform-recovery-key-provisioning.
- Planner touchpoints: platform/src/requests.rs, platform/src/worker.rs, platform/tests/service_requests.rs.
- Seam: CustomerWorkIntent, AdmissionIntent, ServiceAdmission, DurableDispatch. Breadcrumbs: `platform/examples/customer_work_review.rs:68`, `platform/src/customer_work.rs:29`, `platform/src/customer_work.rs:48`.
- Connection and limits: The example checks request and operation ids and the service kind versus executor kind. Admission, durable ownership and submit/query are unsupported.

## platform-source-snapshot-pinning

- Status: qa; ready now: true; depends on: platform-projects-service-enablement.
- Planner touchpoints: platform/src/requests.rs, platform/src, platform/tests/service_requests.rs.
- Seam: SourceIntent, SnapshotAuthority. Breadcrumbs: `platform/src/customer_work.rs:11`.
- Connection and limits: The example checks manifest lineage against rights. No source is read, retained or authorized.

## platform-surface-publication

- Status: specced; ready now: false; depends on: platform-authorized-api-catalog, studio-vamp-checks, melt-wham-demo-adapter.
- Planner touchpoints: platform/src, platform/tests, platform/docs/ui-scheme.md, melt/examples/wham-demo.
- Seam: SurfaceIntent, PublicationAuthority. Breadcrumbs: `platform/src/telemetry_catalog.rs:8`.
- Connection and limits: Executed-evidence digests are unverified inputs. No preview, journey, accessibility check or publication exists.

## platform-task-request-executor

- Status: specced; ready now: false; depends on: platform-request-cancel-reconcile, melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, runtime-grant-profile-release-evidence.
- Planner touchpoints: platform/src, platform/tests, platform/docs/architecture.md.
- Seam: ExecutorIntent::Task. Breadcrumbs: `platform/examples/customer_work_review.rs:68`, `platform/src/customer_work.rs:68`.
- Connection and limits: Image, profile and deadline acceptance, bounded execution and receipts are unsupported.

## platform-tasks-ci-acceptance

- Status: specced; ready now: false; depends on: platform-task-request-executor, platform-ci-request-executor, platform-runtime-vision-acceptance, platform-artifact-access-retention, runtime-grant-runner-provisioning.
- Planner touchpoints: platform.
- Seam: none. No breadcrumb.
- Connection and limits: Executed task and protected-CI acceptance. No code seam.

## runtime-efficiency-bench

- Status: specced; ready now: false; depends on: fastenv-seam-services, melt-scheduler-recovery-acceptance, melt-runtime-credential-orchestration.
- Planner touchpoints: crates/fastenv/benches, crates/fastenv/src/bench.rs, melt/crates/melt-worker/src/worker.rs, docs/technical/runtime-architecture/11-testing.md.
- Seam: none. No breadcrumb.
- Connection and limits: Benchmarks are forbidden in this pass. No code seam, no numbers.

## runtime-grant-profile-release-evidence

- Status: specced; ready now: false; depends on: fastenv-seam-services, fastenv-runtime-storage-quota, fastenv-defeat-run-i5, runtime-grant-runner-provisioning, fastenv-native-foundation-conformance.
- Planner touchpoints: ci, scripts/ci-gates.sh, docs/engineering-strategy.md, ctl/docs/technical/ci-sandbox-backends.md.
- Seam: ProtectedRunnerIntent. Breadcrumbs: `ctl/crates/sandbox/src/protected_runner.rs:6`.
- Connection and limits: Exact-candidate runner requirement only. No protected execution, receipt or release tag.

## runtime-sibling-placement-decision

- Status: qa; ready now: true; depends on: runtime-design-merge.
- Planner touchpoints: melt/docs/decisions.md, crates/fastenv/docs/prd.md.
- Seam: none. No breadcrumb.
- Connection and limits: Owner decision. No code seam. PlacementIntent deliberately has no native variant until it is recorded.

## Totals

55 features have at least one code breadcrumb. 12 have none because their outcome is executed evidence, a decision, or research. Having a breadcrumb means only that a proposal type or comment exists. No feature is delivered.
