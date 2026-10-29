# Hero Pass coverage map

Planner snapshot: 28 October 2026, after merging main `e61f9a0c`. Read from the 68 per-feature YAML files of the plan store, with status, readiness and dependencies from installed forgectl 0.14.5 (`show-plan --json`, read-only). platform-service-request-dispatch and platform-owner-agent-enrollment are done and no longer listed. platform-authorized-api-catalog is delivered on its feature branch (`platform/src/api_catalog.rs`) and its entry is removed; the entries that depend on it still name it until the plan drops the edge. platform-key-loss-recovery replaced its seam with the binary's implementation. This map is a review artifact, not a tracker, acceptance result or plan change. The live plan stays authoritative.

Each breadcrumb location is a `Plan:` comment line, found by searching the files this branch changes against main. "Own" means at least one breadcrumb names only that feature. "Shared" means every breadcrumb naming it also names another feature. Acceptance, defeat-run and decision features get a record seam: a contract that names the required cases and only ever returns reasons to refuse, or a decision record whose only state is `Unrecorded`. None of these records a pass or a decision. Every proposal type holds unverified data. Matching fields are never authority. No type here executes, authorizes, bills, issues credentials or reports success.

Application synthesis: `melt_runtime::runtime_review` (FastEnv-level checks, runtime acceptance contracts, nesting standing, org VM design and launcher blockers) feeds `platform/examples/customer_work_review.rs` (product and CCSD checks, product acceptance contracts; compile-only, exits 2). Platform reaches FastEnv only through Melt, as `scripts/product-deps.toml` requires. Tooling synthesis: `forge_ci::selection::CiReviewPlan`. The two share no code, and Platform never links ctl. Blueprint's `tooling/port.ts` seam was replaced by its implementation.

## blueprint-tooling-to-bun-typescript

- Plan: chore, group repo; depends on blueprint-import-retire-old-repo.
- Touchpoints: blueprint/*.py, blueprint/web/serve.py, blueprint/ci/report.py, blueprint/ci/gates.sh, blueprint/tests/, ci/Dockerfile.
- Coverage: implemented, no longer a seam. The proposal `blueprint/tooling/port.ts` is deleted. `blueprint/tooling/` now holds the shared library of the bun tools.
- Connection and limits: Every Python tool and test under blueprint/ is a TypeScript file run with bun. `blueprint/tests/parity.test.ts` checks byte, refusal and exit parity against output the Python tools wrote. Not connected to the Rust synthesis.

## ccsd-bind-session-to-container

- Plan: feature, group ccsd, status specced, ready false; depends on ccsd-lease-for-workload, fastenv-seam-services, ccsd-proxy-transport-and-monitor, fastenv-wire-event-log-streams.
- Touchpoints: ccsd/crates/protocol/src/lib.rs, ccsd/crates/core/src, crates/fastenv/docs/service-seam.md, ccsd/docs/architecture.md.
- Coverage: own. Seam: BindingIntent, LifecycleWatcher, ActivationIssuer (CCSD); fastenv ExecutionIdentity and PreparedIdentity are the workload side.
- Breadcrumbs: `ccsd/crates/protocol/src/binding.rs:5`, `crates/fastenv/src/lifecycle.rs:25`, `crates/fastenv/src/lifecycle.rs:38`, `melt/crates/melt-cred/src/lib.rs:16`, `platform/examples/customer_work_review.rs:57`.
- Connection and limits: The example compares binding nonce, deployment, service, generation and incarnation with the prepared identity. Watcher enrollment, signatures, freshness, image evidence and durable receipts are absent.

## ccsd-container-log-adapter

- Plan: feature, group ccsd, status specced, ready false; depends on ccsd-lease-for-workload, fastenv-runtime-log-pipeline, ccsd-proxy-transport-and-monitor, fastenv-wire-event-log-streams.
- Touchpoints: ccsd/crates/core/src, ccsd/docs/adr/0006-monitoring.md, ccsd/docs/adr/0010-denial-durability-and-fencing.md, crates/fastenv/src/telemetry.rs.
- Coverage: own. Seam: MonitorSource, MonitorHealth, ProviderRevocation, DurableMonitor.
- Breadcrumbs: `ccsd/crates/protocol/src/log_monitor.rs:5`, `melt/crates/melt-cred/src/lib.rs:16`.
- Connection and limits: The example compares monitor incarnation, epoch and position with the raw cursor. Protected capture, secret detection, incident persistence and deny-before-acknowledge are unsupported. FastEnv's side is `log_pipeline::ProtectedCapture`.

## ci-flake-audit-and-recheck-log

- Plan: feature, group ci-first, status specced, ready false; depends on ci-infrastructure-failure-classes-and-per-check-outcomes.
- Touchpoints: ctl/crates/core/src/plan, ctl/forgectl, ci/skips.sh, ci/skips.tsv, ci/write-test-report.py, scripts/ci-gates.sh.
- Coverage: own. Seam: FlakeGrade, FlakeAuditIntent.
- Breadcrumbs: `ctl/crates/ci/src/flake_audit.rs:7`.
- Connection and limits: CiReviewPlan checks that fixed-tree attempts belong to the candidate. Trunk grading, expiry, persistence, recheck logs and banners are absent. No skip is enabled.

## ci-infrastructure-failure-classes-and-per-check-outcomes

- Plan: feature, group ci-first, status in-progress, ready false; depends on ci-run-records-oom-kill-as-infrastructure-failure.
- Touchpoints: ctl/crates/ci/src/lib.rs, ctl/crates/ci/src/watch.rs, ci/write-test-report.py, scripts/ci-gates.sh.
- Coverage: own. Seam: InfrastructureClass, CheckOutcome, CheckRecord, MemoryObservation.
- Breadcrumbs: `ctl/crates/ci/src/check_evidence.rs:4`.
- Connection and limits: CiReviewPlan checks that each record names the exact candidate. MemoryObservation mirrors fields `watch.rs` already measures. No classifier, rerun or report parser uses these types.

## ci-merge-runs-select-by-symbol-graph

- Plan: feature, group ci-test-selection, status in-progress, ready false; depends on ci-merge-runs-select-by-package-graph.
- Touchpoints: ci/affected-packages.py, crates/sharp, ctl/crates/workflow/src/scope.rs, docs/engineering-strategy.md.
- Coverage: own. Seam: Unplaceable, SymbolSelectionIntent.
- Breadcrumbs: `ctl/crates/ci/src/selection.rs:10`.
- Connection and limits: CiReviewPlan binds shadow selection to the candidate and keeps the package baseline and unplaceable fallbacks. No graph analysis runs and no selection changes.

## ci-per-check-evidence-carry-forward

- Plan: feature, group ci-test-selection, status specced, ready false; depends on ci-infrastructure-failure-classes-and-per-check-outcomes, forgectl-speculative-merge-queue.
- Touchpoints: ctl/forgectl (check-merge-ready, run-ci, merge-feature), ctl/crates/core, ci/affected-packages.py.
- Coverage: own. Seam: InputFingerprint, FingerprintState, EvidenceMode, CarryForwardIntent (`forge_core::evidence`).
- Breadcrumbs: `ctl/crates/core/src/evidence.rs:7`.
- Connection and limits: CiReviewPlan checks the carry destination is the job candidate. Delivered in shadow mode by `forge_core::evidence_reuse` and `forge_workflow::evidence_reuse` (`docs/engineering-strategy.md`, "Per-check evidence carry-forward"). No evidence is reused or relabeled, and nothing gates on a record.

## ctl-agent-sandbox-on-fastenv

- Plan: feature, group stage-4-ci-tasks, status specced, ready false; depends on ctl-ci-fastenv-backend, ctl-nested-containers-via-fastenv, ctl-agent-runtime-decision, melt-runtime-credential-orchestration, ccsd-proxy-transport-and-monitor, fastenv-network-protocol-compat.
- Touchpoints: ctl/crates/agent/src, ctl/workctl, ctl/crates/sandbox/src, ctl/docs/architecture.md.
- Coverage: own. Seam: AgentSandboxIntent, AgentCredentialDelivery (own); NativeProfile::VendorAgent, NativeEvidence (shared).
- Breadcrumbs: `ctl/crates/sandbox/src/native_execution.rs:6`, `ctl/crates/sandbox/src/native_execution.rs:64`.
- Connection and limits: Docker stays default while `operator_switch_record` is empty. Vendor login parity and monitored credentials are required evidence, never supplied. workctl is unchanged.

## ctl-ci-fastenv-backend

- Plan: feature, group stage-4-ci-tasks, status specced, ready false; depends on fastenv-seam-services, fastenv-runtime-storage-quota, runtime-grant-profile-release-evidence, fastenv-network-protocol-compat.
- Touchpoints: ctl/crates/sandbox/src/backend.rs, ctl/crates/ci/src/ci_sandbox.rs, ctl/crates/ci/src/job_evidence_writer.rs, ctl/docs/technical/ci-sandbox-backends.md.
- Coverage: own. Seam: NativeJobIntent, NativeExecutionAdapter, ExecutionObservation.
- Breadcrumbs: `ctl/crates/sandbox/src/native_execution.rs:6`, `ctl/crates/sandbox/src/native_execution.rs:19`.
- Connection and limits: CiReviewPlan ties the job to the protected runner and candidate. `backend::backend_available(CiBackend::Fastenv)` still answers false, so nothing is reachable. `ObservedExit` is vocabulary, not a producer.

## ctl-nested-containers-via-fastenv

- Plan: feature, group stage-4-ci-tasks, status specced, ready false; depends on ctl-ci-fastenv-backend, fastenv-policy-tightening-transaction, fastenv-recursive-containment, melt-runtime-testhelpers-native.
- Touchpoints: ctl/crates/sandbox/src/backend.rs, ctl/crates/ci/src/exec.rs, ctl/crates/flowd/src, crates/fastenv/src/service.rs.
- Coverage: own. Seam: ChildServiceIntent, ChildDelegation::None (own); NativeProfile::RecursiveServiceFixtures (shared).
- Breadcrumbs: `ctl/crates/sandbox/src/native_execution.rs:6`, `ctl/crates/sandbox/src/native_execution.rs:47`.
- Connection and limits: No child launch adapter or passed profile exists. Independent parent authority and subtree cleanup stay required evidence.

## ctl-sandbox-build-prunes-live-run-tags

- Plan: feature, group consumer-findings, status in-progress, ready false; depends on none.
- Touchpoints: ctl/crates/sandbox/src/lib.rs, ctl/crates/sandbox/src/images.rs, ctl/src/fragments/ci_capacity_cli.rs.
- Coverage: own. Seam: TagHolds, HeldTags, `keep_with_holds`, MissingImageTag (`forge_sandbox::image_holds`).
- Breadcrumbs: `ctl/crates/sandbox/src/image_holds.rs:6`, `ctl/crates/sandbox/src/lib.rs:510`.
- Connection and limits: Implemented by the feature itself in `forge_sandbox::images` (`ImageHolds`, `Retention`, `resolve_image_held`) and `forge_ci::missing_sandbox_image`. The `image_holds` seam is superseded and unused. The handoff's workaround applies until a ctl build with the fix is on `PATH`. See "Holds on a live run's tag" in `ctl/docs/technical/universal-isolation.md`.

## fastenv-ci-regression-coverage

- Plan: feature, group repo, status qa, ready true; depends on none.
- Touchpoints: ci/select-packages.sh, scripts/ci-gates.sh, ci/skips.tsv, ci/not-run-in-ci.tsv, crates/fastenv/tests.
- Coverage: own. Seam: PackageCoverageRequirement, GrantHostCase, CoverageShortfall, FASTENV_COVERAGE; `CiReviewPlan::fastenv_coverage_shortfalls` (`forge_ci::selection`).
- Breadcrumbs: `ctl/crates/ci/src/selection.rs:71`.
- Connection and limits: Reads the existing `forge_core::package_selection::PackageSelection`. Delivered: `list_ci_packages` in ci/select-packages.sh now lists fastenv, so a FastEnv change selects it and a full run includes it. An `all` record without a fastenv entry, an empty successful report and a skipped grant-host case are shortfalls, never coverage. Review-only: it grants no merge authority.

## fastenv-controller-reservations

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-wire-lifecycle-server.
- Touchpoints: crates/fastenv/src/service.rs, crates/fastenv/src/journal.rs, crates/fastenv/src, crates/fastenv/tests.
- Coverage: own. Seam: ReservationIntent, CapacityState, ControllerReservations.
- Breadcrumbs: `crates/fastenv/src/reservations.rs`, `crates/fastenv/tests/controller_reservations.rs`.
- Connection and limits: implemented. `reservations.rs` is the durable capacity authority and the version 1 server serves its five operations: leases per `(principal, deployment)`, monotonically fenced epochs from a durable high-water mark, atomic worker-type and ancestry-budget reservations through `quota::admission`, a restart that expires leases and preserves reservations, and release only after cleanup is reconciled against the journal. `CapacityState::Unknown` is never free capacity. `melt_runtime::runtime_review` compares the scheduler's reservation scope and generation with the execution. The scheduler loop, the queue drain gate and handing a replica reservation over to `prepare`'s workload reservation are `melt-scheduler`'s. See `crates/fastenv/docs/service-seam.md`, "The controller and replica reservations, as implemented".

## fastenv-credential-activation

- Plan: feature, group fastenv, status specced, ready false; depends on ccsd-bind-session-to-container, fastenv-seam-services.
- Touchpoints: crates/fastenv/src/service.rs, crates/fastenv/src/ns/mod.rs, crates/fastenv/src/deployment.rs, crates/fastenv/docs/service-seam.md.
- Coverage: own. Seam: ActivationGate (own); PreparedIdentity, ReleaseAuthority (shared with the launcher seam).
- Breadcrumbs: `crates/fastenv/src/lifecycle.rs:25`, `crates/fastenv/src/lifecycle.rs:38`, `crates/fastenv/src/lifecycle.rs:75`, `melt/crates/melt-runtime/src/runtime_review.rs:63`.
- Connection and limits: A barrier release needs a consumed activation unless the mode is credential-free. The example compares the binding nonce with the prepared nonce. No receipt format, verifier or durable consumption exists.

## fastenv-defeat-run-i5

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-launcher-from-melt, fastenv-ci-regression-coverage.
- Touchpoints: crates/fastenv/src/ns/seccomp.rs, crates/fastenv/src/security_regression.rs, crates/fastenv/docs/redesign-architecture.md, ci/not-run-in-ci.tsv.
- Coverage: own. Seam: `conformance::acceptance::I5_DEFEAT_RUN` on the shared AcceptanceContract, RecordedRun, AcceptanceRefusal (reusing Subject, EvidenceTier, CaseResult, Outcome).
- Breadcrumbs: `crates/fastenv/src/conformance/acceptance.rs:15`, `crates/fastenv/src/conformance/acceptance.rs:164`, `crates/fastenv/src/conformance/cases.rs:99`, `crates/fastenv/src/ns/seccomp.rs:18`, `melt/crates/melt-runtime/src/runtime_review.rs:124`.
- Connection and limits: Names the grant-host positive control, runs 5 and 5a, the foreign-architecture kill, ordinary syscalls and the dropped-restriction defeat run. Requires grant tier, a protected runner and a grant host, so a fixture, Docker or local-launcher run always refuses, and a tier above the provider's ceiling is refused as relabelled. `melt_runtime::runtime_review` reports its refusals. The `grant-isolation` gap row, ns/seccomp.rs and grant_host.rs are unchanged. No probe ran and no I-5 proof is claimed.

## fastenv-docker-app-profile-completion

- Plan: feature, group fastenv, status coded, ready true; depends on fastenv-docker-backend, ctl-registry-descriptor-transport.
- Touchpoints: crates/fastenv/src/docker, crates/fastenv/src/conformance/docker.rs, melt/crates/melt-runtime/tests/docker_conformance.rs.
- Coverage: own. Seam: LocalAppRequirement (own); PlacementIntent::DockerLocalApp (shared).
- Breadcrumbs: `crates/fastenv/src/placement.rs:6`, `crates/fastenv/src/placement.rs:41`.
- Connection and limits: Vocabulary only. The Docker backend's local-app code and conformance cases are delivered on the feature's branch in `crates/fastenv/src/docker` and `crates/fastenv/src/conformance/cases.rs`. The enum is not read by any admission path.

## fastenv-ext-vm-design

- Plan: dev-scout, group fastenv, delivered by its own branch; depends on fastenv-general-runtime-design, fastenv-network-protocol-compat.
- Touchpoints: crates/fastenv/src/guest_harness.rs, crates/fastenv/src/host_control_plane.rs, crates/fastenv/docs/migration-note.md, crates/fastenv/docs/architecture.md.
- Coverage: own. Delivered: the design record `crates/fastenv/docs/ext-vm-design.md`, the bounded prototype `crates/fastenv/src/org_vm.rs` with `crates/fastenv/tests/org_vm.rs`, and `OrgVmDesignAnswer` revised to `Unrecorded`, `Designed` and `OwnerDecisionOpen` (`placement.rs`). The scaffold was revised, not kept: a ninth question (`VmmAdoption`) was split out of `KvmHostProvisioning`.
- Breadcrumbs: `crates/fastenv/src/host_control_plane.rs:8`, `crates/fastenv/src/placement.rs`, `melt/crates/melt-runtime/src/runtime_review.rs:130`, `platform/src/acceptance.rs:194`. Each now points at the design.
- Connection and limits: Seven questions are `Designed`. Two stay `OwnerDecisionOpen` (the VMM, and KVM access), so `require_org_vm_design` still refuses and `runtime_review` lists those two. The prototype ran against a stand-in VMM because this host grants no `/dev/kvm` and has no Firecracker. No guest booted and no multi-org claim follows.

## fastenv-ext-vm-per-org

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-ext-vm-design, fastenv-seam-services.
- Touchpoints: crates/fastenv/src/host_control_plane.rs, crates/fastenv/src/guest_harness.rs, crates/fastenv/src/deployment.rs, crates/fastenv/docs/migration-note.md.
- Coverage: own. Seam: OrgVmLifecycle, OrgVmPrerequisite (own); PlacementIntent::OrgVm (shared).
- Breadcrumbs: `crates/fastenv/src/placement.rs:6`, `crates/fastenv/src/placement.rs:52`.
- Connection and limits: Preflight refuses by missing prerequisite. Guest attestation, VM lifecycle and tenant isolation are unimplemented.

## fastenv-launcher-from-melt

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-runtime-journal-recovery, fastenv-runtime-admission-storage, fastenv-socket-sender-binding, fastenv-ci-regression-coverage.
- Touchpoints: melt/crates/melt-runtime/src/launch.rs, melt/crates/melt-runtime/src/rootless.rs, melt/crates/melt-runtime/src/seccomp.rs, melt/crates/melt-runtime/src/usage.rs, crates/fastenv/src/ns/mod.rs.
- Coverage: own. Seam: PrepareBarrier, UserMapping, ReleaseAuthority.
- Breadcrumbs: `crates/fastenv/src/lifecycle.rs:50`.
- Connection and limits: Melt's launcher is not moved. No prepare barrier or mapping check exists; root or multi-user images would refuse by field once implemented.

## fastenv-native-containment-prototype

- Plan: dev-scout, group fastenv, status specced, ready false; depends on runtime-sibling-placement-decision, fastenv-wire-lifecycle-server.
- Touchpoints: crates/fastenv/src/ns, crates/fastenv/src/service.rs, crates/fastenv/tests.
- Coverage: own. Seam: `conformance::acceptance::NATIVE_CONTAINMENT_PROTOTYPE`, ScoutFinding (own); DescendantIntent, DescendantBoundary (shared with fastenv-recursive-containment).
- Breadcrumbs: `crates/fastenv/src/conformance/acceptance.rs:15`, `crates/fastenv/src/conformance/acceptance.rs:197`, `crates/fastenv/src/containment.rs:5`, `melt/crates/melt-runtime/src/runtime_review.rs:113`, `melt/crates/melt-runtime/src/runtime_review.rs:124`.
- Connection and limits: Dev scout. The contract names the three-level cases, both defeat runs and the positive host-grant control. ScoutFinding can name a needed privilege but has no state that accepts one. `runtime_review` reports its refusals and `placement::native_nesting_standing` points a recursive relation at it. No namespace, cgroup or child is created.

## fastenv-native-foundation-conformance

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-wire-event-log-streams, fastenv-controller-reservations, fastenv-network-relay, fastenv-runtime-watchdog, fastenv-runtime-storage-quota, fastenv-defeat-run-i5, fastenv-ci-regression-coverage.
- Touchpoints: crates/fastenv/src/conformance, crates/fastenv/tests, melt/crates/melt-runtime/tests/provider_conformance.rs.
- Coverage: own. Seam: FoundationContract, FoundationRequirement, Mechanism, PROPOSED_CONTRACT_VERSION (`conformance::foundation`).
- Breadcrumbs: `crates/fastenv/src/conformance/cases.rs:106`, `crates/fastenv/src/conformance/cases.rs:114`, `crates/fastenv/src/conformance/foundation.rs:4`.
- Connection and limits: Version 0 and no requirement rows: the feature fills them. `cases.rs` gap owners still name features that are no longer open (fastenv-runtime-storage-quota, fastenv-registry-authorized-cache); breadcrumbs at those two rows say the reassignment is this feature's, because its YAML names no successor. The owner strings are unchanged. `FoundationService::publish` consumes the contract. No case or profile is added.

## fastenv-network-datagrams

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-network-protocol-compat, fastenv-socket-sender-binding.
- Touchpoints: crates/fastenv/src/ns/mod.rs, crates/fastenv/src/service.rs, melt/crates/melt-quic, platform/tests.
- Coverage: own. Seam: DatagramFlowIntent (own); EndpointIntent::Datagram (shared).
- Breadcrumbs: `crates/fastenv/src/network.rs:6`, `crates/fastenv/src/network.rs:47`.
- Connection and limits: `melt_runtime::runtime_review` checks the flow's target incarnation. No UDP or QUIC path exists.

## fastenv-network-protocol-compat

- Plan: dev-scout, group fastenv, status specced, ready false; depends on fastenv-network-relay.
- Touchpoints: platform/src, platform/tests/git_roundtrip.sh, melt/crates/melt-quic, crates/fastenv/docs/service-seam.md.
- Coverage: own. Seam: ProtocolRequirement, Protocol, Disposition (own); EndpointIntent (shared).
- Breadcrumbs: `crates/fastenv/src/network.rs:6`, `crates/fastenv/src/network.rs:62`.
- Connection and limits: Dev scout. The inventory row shape defaults to `NotProbed`; probes are executed evidence and none ran.

## fastenv-network-relay

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-runtime-admission-storage, fastenv-wire-lifecycle-server, fastenv-socket-sender-binding.
- Touchpoints: crates/fastenv/src/ns/mod.rs, crates/fastenv/src/service.rs, melt/crates/melt-runtime/src/net.rs, crates/fastenv/docs/redesign-architecture.md.
- Coverage: own. Seam: RelayAuthority, RelayEndpoint, RelayClass (own); NetworkIntent (shared).
- Breadcrumbs: `crates/fastenv/src/network.rs:6`, `crates/fastenv/src/network.rs:26`.
- Connection and limits: `melt_runtime::runtime_review` checks the grant targets the execution incarnation and generation. No relay or socketpair exists. No ambient network is enabled.

## fastenv-policy-tightening-transaction

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-recursive-containment, fastenv-socket-sender-binding.
- Touchpoints: crates/fastenv/src/socket_grant.rs, crates/fastenv/src/journal.rs, crates/fastenv/src/service.rs, crates/fastenv/tests.
- Coverage: own. Seam: PolicyTightening, PolicyVersions, TighteningPhase.
- Breadcrumbs: `crates/fastenv/src/containment.rs:40`.
- Connection and limits: No transaction, journal record or attenuation exists.

## fastenv-recursive-containment

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-native-containment-prototype, fastenv-seam-services.
- Touchpoints: crates/fastenv/src/ns, crates/fastenv/src/service.rs, crates/fastenv/src/job, crates/fastenv/tests.
- Coverage: own. Seam: RecursiveContainment, SubtreeState (own); DescendantIntent, DescendantBoundary (shared).
- Breadcrumbs: `crates/fastenv/src/containment.rs:5`, `crates/fastenv/src/containment.rs:23`.
- Connection and limits: `melt_runtime::runtime_review` checks descendant parent incarnation. No namespace, cgroup or child is created.

## fastenv-registry-live-source

- Plan: feature, group fastenv, status specced, ready false; depends on ctl-registry-descriptor-transport, fastenv-registry-authorized-cache, fastenv-socket-sender-binding.
- Touchpoints: crates/fastenv/src/layer_cache.rs, crates/fastenv/src/backend.rs, crates/fastenv/tests.
- Coverage: own. Seam: LiveRegistrySource implementing the existing `layer_cache::DescriptorSource`, RegistryGrant.
- Breadcrumbs: `crates/fastenv/src/registry_source.rs:1`.
- Connection and limits: implemented. `registry_source.rs` speaks the `ctl-registry-descriptor-transport` wire protocol with `SCM_RIGHTS` descriptor passing, and `RegistryAuthority` derives the grant from a verified `socket_grant::AdmittedAuthority`. Evidence is `crates/fastenv/tests/registry_live_source.rs` against an in-test stand-in host; the installed flowd was not on `PATH`, so its live half is a declared run-time skip. No server operation calls `Preparation` yet. See service-seam.md, "Live registry source, as implemented".

## fastenv-runtime-log-pipeline

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-runtime-admission-storage, fastenv-wire-lifecycle-server.
- Touchpoints: crates/fastenv/src/service.rs, crates/fastenv/src/telemetry.rs, crates/anomaly, ccsd/docs/adr/0006-monitoring.md.
- Coverage: own. Seam: ProtectedCapture, CaptureGap (own); RawMonitorCursor, PublicLogCursor (shared).
- Breadcrumbs: `crates/fastenv/src/log_pipeline.rs:6`, `crates/fastenv/src/log_pipeline.rs:31`.
- Connection and limits: `melt_runtime::runtime_review` checks both cursors' incarnation; the Platform example checks the monitor position. Capture, redaction, spooling and loss policy are absent.

## fastenv-runtime-telemetry

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-network-relay, runtime-collector-egress-decision, fastenv-wire-lifecycle-server.
- Touchpoints: crates/fastenv/src/telemetry.rs, melt/crates/melt-runtime/src/usage.rs, crates/anomaly, melt/docs/design/telemetry-conventions.md.
- Coverage: own. Seam: TelemetryIntent.
- Breadcrumbs: `crates/fastenv/src/log_pipeline.rs:62`.
- Connection and limits: The collector is an operator-declared endpoint name, never a URL. `melt_runtime::runtime_review` checks scope and incarnation. No collector or exporter exists.

## fastenv-runtime-watchdog

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-wire-lifecycle-server.
- Touchpoints: crates/fastenv/src/service.rs, crates/fastenv/src/run_cgroup.rs, crates/fastenv/src/deployment.rs.
- Coverage: own. Seam: IndependentWatchdog, DeadlineIntent, WatchdogObservation (`watchdog.rs`).
- Breadcrumbs: `crates/fastenv/src/watchdog.rs:6`.
- Connection and limits: Phase 2 moved DeadlineIntent out of containment and pinned it to `journal::ProcessIdentity`. `melt_runtime::runtime_review` checks the deadline's process. The watchdog now exists: one locked, epoch-fenced process per domain holds fsynced deadline enrollments and enforces them without the serving daemon (`crates/fastenv/docs/service-seam.md`, "The independent domain watchdog, as implemented"). The guarantee is bounded to that document's claims: no renewal, `limits.wall_clock_secs` only, and the evidence is developer-host advisory, so the conformance row `deadline-survives-daemon-death` stays open.

## fastenv-seam-services

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-runtime-telemetry, runtime-sibling-placement-decision, fastenv-native-foundation-conformance, fastenv-network-protocol-compat.
- Touchpoints: crates/fastenv/src/service.rs, crates/fastenv/src/main.rs, crates/fastenv/src/deployment.rs, crates/fastenv/docs/service-seam.md.
- Coverage: own. Seam: NativeFoundation, FoundationService (`foundation.rs`); PlacementIntent (shared).
- Breadcrumbs: `crates/fastenv/src/foundation.rs:6`, `crates/fastenv/src/placement.rs:6`.
- Connection and limits: Composes the per-feature seams and derives capabilities from a validated report. Nothing implements it. No service starts and no profile is registered.

## fastenv-socket-sender-binding

- Plan: feature, group fastenv, status coded, ready true; depends on fastenv-socket-grant, fastenv-runtime-journal-recovery.
- Touchpoints: crates/fastenv/src/socket_grant.rs, crates/fastenv/src/service.rs, crates/fastenv/tests/socket_grant.rs.
- Coverage: own. Seam: SenderObservation (own data shape); ExecutionIdentity (shared). The `RequestSenderAuthority` trait is replaced by `socket_grant::{SenderPeer, FramedStreamReader, Conn::admit_sender}`.
- Breadcrumbs: `crates/fastenv/src/lifecycle.rs:29`, `crates/fastenv/src/sender_binding.rs:9`, `melt/crates/melt-runtime/src/runtime_review.rs:68`.
- Connection and limits: Delivered on its own branch. The gate authenticates the actual sender of every request line from `SCM_CREDENTIALS`, with a pinned pidfd and bounded framing. `SenderObservation` stays as the review data shape that `melt_runtime::runtime_review` compares. Advisory developer-host evidence.

## fastenv-wire-event-log-streams

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-wire-lifecycle-server, fastenv-runtime-log-pipeline.
- Touchpoints: crates/fastenv/src/backend.rs, crates/fastenv/src/service.rs, crates/fastenv/tests.
- Coverage: own. Seam: ScopedStreams (own); StreamIntent, PublicLogCursor (shared).
- Breadcrumbs: `crates/fastenv/src/log_pipeline.rs:6`, `crates/fastenv/src/log_pipeline.rs:48`.
- Connection and limits: Server half of `Backend::events`/`logs`. No opcode, transport, reconnect snapshot or backpressure exists.

## fastenv-wire-lifecycle-server

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-launcher-from-melt, fastenv-socket-sender-binding, fastenv-registry-live-source, fastenv-runtime-admission-storage.
- Touchpoints: crates/fastenv/src/service.rs, crates/fastenv/src/backend.rs, crates/fastenv/src/journal.rs, crates/fastenv/tests.
- Coverage: own. Seam: LifecycleServer.
- Breadcrumbs: `crates/fastenv/src/lifecycle.rs:9`.
- Connection and limits: Server side of the existing `Backend`/`Envelope`/`Mutation` contract (Phase 2 dropped the duplicate WorkloadIntent). No server, journal wiring or capability advertisement exists.

## forgectl-dynamic-lanes-and-pending-batches

- Plan: feature, group ci-test-selection, status specced, ready false; depends on forgectl-speculative-merge-queue, ci-merge-runs-select-by-symbol-graph, ci-loop-measures-queue-wait-cpu-and-token-cost.
- Touchpoints: ctl/forgectl, ctl/crates/core, crates/sharp.
- Coverage: own. Seam: InterferenceEdge, Interference, PendingBatchIntent, PendingBatchComposer.
- Breadcrumbs: `ctl/crates/core/src/batches.rs:5`.
- Connection and limits: CiReviewPlan checks batch trunk and membership. The singleton queue stays authoritative.

## melt-agent-flow-runtime

- Plan: feature, group melt, status specced, ready false; depends on melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, melt-runbook-operator-authentication.
- Touchpoints: melt/crates/melt-flow, melt/examples/agent-graph, melt/docs/architecture.md.
- Coverage: own. Seam: GraphIntent, NodeIntent, ActionIntent, GraphAuthority.
- Breadcrumbs: `melt/crates/melt-flow/src/graph.rs:3`, `melt/crates/melt-flow/src/lib.rs:5`.
- Connection and limits: The example checks edges exist and workload deployment scope. Effects, approvals and cancellation are not executed.

## melt-deploy-compose-ramp

- Plan: feature, group melt, status specced, ready false; depends on melt-runtime-fastenv-provider, fastenv-docker-app-profile-completion.
- Touchpoints: melt/crates/melt-cli/src, melt/docs/design/deploy.md, melt/crates/melt-runtime/tests.
- Coverage: own. Seam: ComposeReview, ConversionIssue.
- Breadcrumbs: `melt/crates/melt-runtime/src/compose_plan.rs:5`.
- Connection and limits: `melt_runtime::runtime_review` checks provenance for the same scope. No Compose parser, exporter or runnable output exists.

## melt-runtime-credential-orchestration

- Plan: feature, group melt, status specced, ready false; depends on fastenv-credential-activation, ccsd-container-log-adapter, ccsd-proxy-transport-and-monitor.
- Touchpoints: melt/crates/melt-runtime/src/lib.rs, melt/crates/melt-cred/src, melt/docs/design/runtime.md, melt/docs/design/deploy.md.
- Coverage: own. Seam: StartRecipe, StartStep, CredentialMode, Compensation.
- Breadcrumbs: `melt/crates/melt-cred/src/lib.rs:16`, `melt/crates/melt-runtime/src/credential_start.rs:5`, `melt/crates/melt-runtime/src/runtime_review.rs:63`, `platform/examples/customer_work_review.rs:57`.
- Connection and limits: `StartRecipe::describe` returns an ordered review artifact only. No store mutation, proxy issue, rollback or reconcile executor exists.

## melt-runtime-delete-launcher

- Plan: chore, group melt, status specced, ready false; depends on melt-runtime-native-default.
- Touchpoints: melt/crates/melt-runtime/src, melt/crates/melt-runtime/Cargo.toml, scripts/product-deps.toml, melt/docs/architecture.md.
- Coverage: own. Seam: LAUNCHER_INVENTORY, Disposition, RemovalBlocker, `removal_blockers` (`launcher_retirement.rs`); ProviderIntent::ExistingLocal (shared).
- Breadcrumbs: `melt/crates/melt-runtime/src/launcher_retirement.rs:7`, `melt/crates/melt-runtime/src/provider.rs:33`, `melt/crates/melt-runtime/src/provider_migration.rs:8`, `melt/crates/melt-runtime/src/runtime_review.rs:136`.
- Connection and limits: An unverified module inventory with proposed dispositions, and a blocker check that always includes `NativeDefaultNotRecorded`, so it never answers that removal may start. `runtime_review` reports the blockers. LocalProvider carries a comment only. Nothing is removed, gated or marked deprecated.

## melt-runtime-fastenv-provider

- Plan: feature, group melt, status specced, ready false; depends on fastenv-seam-services, fastenv-backend-trait, fastenv-wire-event-log-streams.
- Touchpoints: melt/crates/melt-runtime/src/lib.rs, melt/crates/melt-cli/src, melt/docs/design/deploy.md, melt/docs/design/runtime.md.
- Coverage: own. Seam: DeploymentIntent (desired `fastenv::backend::Envelope`), DeploymentReconciler (own); ProviderIntent, Observed (shared).
- Breadcrumbs: `melt/crates/melt-runtime/src/provider_migration.rs:8`, `melt/crates/melt-runtime/src/provider_migration.rs:20`, `melt/crates/melt-runtime/src/runtime_review.rs:63`.
- Connection and limits: `melt_runtime::runtime_review` checks desired versus prepared scope and generation; the Platform example checks deployment provenance. No provider is registered with Runtime; `provider::LocalProvider` is unchanged.

## melt-runtime-native-default

- Plan: feature, group melt, status specced, ready false; depends on melt-runtime-testhelpers-native, platform-runtime-vision-acceptance, runtime-efficiency-bench, runtime-grant-profile-release-evidence.
- Touchpoints: melt/crates/melt-runtime/src/lib.rs, melt/crates/melt-cli/src, melt/docs/design/runtime.md, melt/README.md.
- Coverage: own. Seam: ConsumerCutoverEvidence (own); ProviderIntent::Native (shared).
- Breadcrumbs: `melt/crates/melt-runtime/src/provider_migration.rs:8`, `melt/crates/melt-runtime/src/provider_migration.rs:43`.
- Connection and limits: Nothing reads the record. Defaults are unchanged.

## melt-runtime-testhelpers-native

- Plan: feature, group melt, status specced, ready false; depends on melt-runtime-fastenv-provider, fastenv-runtime-storage-quota, fastenv-network-protocol-compat.
- Touchpoints: melt/crates/melt-runtime/src/testpg.rs, melt/crates/melt-runtime/src/testmail.rs, melt/crates/melt-runtime/src/testrt.rs, melt/crates/melt-runtime/tests.
- Coverage: own. Seam: HelperImageProfile, TestHelper (own); ProviderIntent, Observed (shared).
- Breadcrumbs: `melt/crates/melt-runtime/src/provider_migration.rs:8`, `melt/crates/melt-runtime/src/provider_migration.rs:55`.
- Connection and limits: testpg, testmail and testrt are unchanged.

## melt-scheduler

- Plan: feature, group melt, status specced, ready false; depends on fastenv-seam-services, melt-task-effect-idempotency, fastenv-controller-reservations, melt-worker-api-transport.
- Touchpoints: melt/crates/melt-runtime/src/lib.rs, melt/crates/melt-queue/src/lib.rs, melt/crates/melt-worker/src/worker.rs, melt/docs/design/scheduler.md.
- Coverage: own. Seam: SchedulerIntent, WorkerActivity, SchedulerAuthority.
- Breadcrumbs: `melt/crates/melt-runtime/src/scheduler.rs:8`.
- Connection and limits: Reservation authority is `fastenv::reservations::ControllerReservations`. `melt_runtime::runtime_review` checks reservation scope and generation. No scheduler runs.

## melt-scheduler-event-sources

- Plan: feature, group melt, status specced, ready false; depends on melt-worker-api-transport, melt-scheduler.
- Touchpoints: melt/crates/melt-runtime, melt/crates/melt-queue, melt/docs/design/scheduler.md, melt/docs/design/deploy.md.
- Coverage: own. Seam: TriggerIntent, MissedRuns, TriggerSource.
- Breadcrumbs: `melt/crates/melt-runtime/src/scheduler.rs:34`.
- Connection and limits: No timer, webhook or database listener exists.

## melt-scheduler-recovery-acceptance

- Plan: feature, group melt, status specced, ready false; depends on melt-scheduler, melt-worker-api-transport, melt-runtime-fastenv-provider.
- Touchpoints: melt/crates/melt-runtime/tests, melt/crates/melt-worker/tests, melt/crates/melt-queue/tests.
- Coverage: own. Seam: `scheduler::RECOVERY_ACCEPTANCE`, on FastEnv's shared acceptance contract (no copy).
- Breadcrumbs: `crates/fastenv/src/conformance/acceptance.rs:15`, `melt/crates/melt-runtime/src/runtime_review.rs:124`, `melt/crates/melt-runtime/src/scheduler.rs:56`.
- Connection and limits: Names epoch and reservation reconciliation, lost completion with one effect, stale-worker fencing, slow readiness and backoff, the claim and drain race, and the two defeat runs, each over real scheduler, API, Worker, Postgres and FastEnv processes. `runtime_review` reports its refusals. No test, fixture or loop exists.

## platform-architecture-evaluation-baselines

- Plan: dev-scout, groups platform + stage-6-expert-model, status specced, ready false; depends on platform-consented-audit-dataset.
- Touchpoints: platform, blueprint/docs/research-program.md, blueprint/tests.
- Coverage: own. Seam: EvaluationContract, Baseline, Metric, EvaluationOutcome (`engine_evaluation.rs`).
- Breadcrumbs: `platform/src/engine_evaluation.rs:4`.
- Connection and limits: Dev scout whose baselines are code plus reports. Record shape only; no harness, model or number.

## platform-blueprint-audit

- Plan: feature, groups platform + stage-5-hosting-ui, status in-progress, ready false; depends on blueprint-deterministic-evaluator, platform-service-request-dispatch, platform-eula-training-provenance.
- Touchpoints: platform.
- Coverage: implemented by the feature, not by the Hero Pass. The scaffold seam (`blueprint_audit.rs`, `AuditExecutionIntent`) was removed when the feature landed. RightsProvenanceRef was removed with `data_rights.rs` when platform-consented-audit-dataset landed.
- Breadcrumbs: `platform/src/blueprint.rs` (binary-only: release pinning, the Blueprint executor, the report), `platform/tests/blueprint_audit.rs`, "Blueprint audits" in `platform/docs/architecture.md`.
- Connection and limits: The isolated library and its example no longer carry an audit intent. Results carry rights provenance from `eula::current_rights_provenance`. Evidence is advisory.

## platform-blueprint-engine-baseline

- Plan: feature, groups platform + stage-6-expert-model, status specced, ready false; depends on platform-architecture-evaluation-baselines.
- Touchpoints: platform/src/dave.rs, platform/tests, blueprint.
- Coverage: own. Seam: EngineBaselineIntent.
- Breadcrumbs: `platform/src/engine_evaluation.rs:26`.
- Connection and limits: No engine is served. `dave.rs` is unchanged.

## platform-ci-request-executor

- Plan: feature, groups platform + stage-4-ci-tasks, status specced, ready false; depends on platform-request-cancel-reconcile, runtime-grant-runner-provisioning, forgectl-run-ci-uses-v2-execution-attempts.
- Touchpoints: platform/src, platform/tests, ctl/docs/architecture.md.
- Coverage: own. Seam: ProtectedCiIntent, ProtectedReceiptVerifier (now keyed by `customer_work::DispatchRef`).
- Breadcrumbs: `platform/src/executors.rs:28`.
- Connection and limits: Product-side seam separate from ctl's protected runner. A CI kind would plug into main's `executor::Executor`, and its terminal report still passes `dispatch.rs` verification. Platform never links ctl. No flowd transport or verifier exists.

## platform-consented-audit-dataset

- Plan: feature, groups platform + stage-6-expert-model, status specced, ready false; depends on platform-blueprint-audit, platform-eula-training-provenance, platform-hosting-ui-product-acceptance.
- Touchpoints: platform, blueprint/docs/research-program.md, blueprint/tests.
- Coverage: implemented, no seam. The Hero Pass seam (`data_rights.rs`: ReviewedDatasetIntent, ReviewedItem, Split, CaseClass, ReviewedDatasetBuilder, RightsProvenanceRef) was removed when this feature landed, and the example no longer carries a dataset input.
- Implementation: `platform/src/reviewed_dataset.rs` builds the manifests, and `eula::admit_dataset_op` admits them under live rights. `eula::train_model_op` checks the rights again at training. The rule is "Reviewed audit datasets" in `platform/docs/architecture.md`.
- Tests: `platform/tests/reviewed_audit_dataset.rs`, with defeat runs that arm `stale-consent` and `leak-family-across-splits`. `blueprint/tests/reviewed_pilot.test.ts` checks the pilot labels.

## platform-customer-deploy-executor

- Plan: feature, groups platform + stage-5-hosting-ui, status specced, ready false; depends on platform-request-cancel-reconcile, melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, platform-customer-telemetry, runtime-grant-profile-release-evidence, platform-ci-request-executor, melt-runbook-operator-authentication.
- Touchpoints: platform/src, platform/tests, platform/docs/architecture.md.
- Coverage: own. Seam: DeploymentExecutionIntent, DeploymentProvenance.
- Breadcrumbs: `platform/src/executors.rs:48`.
- Connection and limits: The example checks build provenance against the runtime source artifact. Verification, approval, routes and rollback are absent.

## platform-customer-telemetry

- Plan: feature, groups platform + stage-5-hosting-ui, status specced, ready false; depends on platform-projects-service-enablement, fastenv-runtime-telemetry, melt-runtime-fastenv-provider.
- Touchpoints: platform/src, platform/tests/stage5_hosting.rs, melt/crates/melt-cli, melt/crates/melt-telemetry.
- Coverage: own. Seam: TelemetryQueryIntent, ScopedTelemetryQuery.
- Breadcrumbs: `platform/src/telemetry_catalog.rs:8`.
- Connection and limits: The example checks tenant, project and incarnation. No collector, query or retention exists.

## platform-dataset-admit-tenant-scope

- Plan: feature, group platform, status in-progress, ready false; depends on platform-defeat-hooks-test-only.
- Touchpoints: platform/src/eula.rs, platform/src/edge.rs, platform/tests/eula_training_provenance.rs.
- Coverage: implemented, no seam. The Hero Pass seam (`CrossTenantReport`, `DatasetCaller`, `DatasetScope` in `data_rights.rs`) was removed when this feature landed.
- Implementation: the report was confirmed. `eula.rs` now resolves the caller's tenant from its agent for every dataset and model operation. Admission reads only that tenant's audit results and refuses a candidate item naming another tenant with `404 not_found`. A dataset or model of another tenant answers 404 like a missing one. `dataset_manifests` and `trained_models` carry `tenant_id`. The rule is "Datasets and models" in `platform/docs/architecture.md`.
- Tests: `dataset_admission_reads_and_training_stay_in_the_callers_tenant` in `platform/tests/eula_training_provenance.rs`, with a defeat run that arms `dataset-any-tenant` in the defeat build.

## platform-defeat-hooks-test-only

- Plan: feature, group platform, status in-progress, ready false; depends on platform-service-request-dispatch, platform-projects-service-enablement, platform-billable-service-admission, platform-eula-training-provenance, platform-artifact-access-retention, platform-source-snapshot-pinning.
- Touchpoints: platform/src/requests.rs, platform/src/projects.rs, platform/src/eula.rs, platform/Cargo.toml, platform/tests/service_requests.rs, platform/tests/billable_service_admission.rs, platform/tests/eula_training_provenance.rs, platform/docs/architecture.md.
- Coverage: implemented, no seam. The Hero Pass inventory (`defeat_hooks.rs`) and its example field were removed when this feature landed.
- Implementation: `platform/src/defeat.rs` holds every hook. `defeat::on` is a constant `false` without the `defeat-hooks` cargo feature, so the shipped binary reads no `x-defeat-*` header, no defeat body field and no `PLATFORM_DEFEAT` setting. The feature builds the test-only binary `superfield-platform-defeat-hooks` (`platform/src/bin/superfield-platform-defeat-hooks.rs`). The rule is "Defeat hooks never ship" in `platform/docs/architecture.md`.
- Tests: `platform/tests/defeat_hooks.rs` scans the shipped binary. The defeat runs in `platform/tests/billable_service_admission.rs`, `projects_service_enablement.rs`, `eula_training_provenance.rs` and `service_requests.rs` send the old headers to the shipped build, then arm each hook in the defeat build through `platform/tests/common/defeat.rs`. Main's `PLATFORM_DISPATCH_DEFEAT` is now two hooks of the same build.

## platform-deploy-test-orphaned-processes

- Plan: feature, group ci-first, status in-progress, ready false; depends on none.
- Touchpoints: platform/tests/common/deployed.rs, melt/crates/melt-cli/tests/deploy.rs.
- Coverage: none. No breadcrumb.
- Reason: Every touchpoint is test harness code (`platform/tests/common/deployed.rs` `impl Drop for Host`, `melt/crates/melt-cli/tests/deploy.rs`), and the behavior is how a test kills the processes it starts. No production module owns it, so a seam would have to be test code, which a Hero Pass may not create or edit.

## platform-expert-model

- Plan: feature, groups platform + stage-6-expert-model, status specced, ready false; depends on platform-blueprint-engine-baseline, platform-hosting-ui-product-acceptance, platform-consented-audit-dataset.
- Touchpoints: platform.
- Coverage: own. Seam: EnginePromotionIntent.
- Breadcrumbs: `platform/src/engine_evaluation.rs:40`.
- Connection and limits: The example checks the rollback target is the current engine. No training or serving.

## platform-hosting-ui-product-acceptance

- Plan: feature, groups platform + stage-5-hosting-ui, status specced, ready false; depends on platform-customer-deploy-executor, platform-customer-telemetry, platform-surface-publication, platform-key-loss-recovery.
- Touchpoints: platform/tests, platform/docs/prd.md, platform/docs/architecture.md.
- Coverage: own. Seam: `acceptance::HOSTING_UI_PRODUCT_ACCEPTANCE` on Platform's AcceptanceContract, RecordedRun, Substitute, AcceptanceRefusal.
- Breadcrumbs: `platform/examples/customer_work_review.rs:153`, `platform/src/acceptance.rs:9`, `platform/src/acceptance.rs:166`.
- Connection and limits: Public-API cases for deploy, restart and rollback with retained data, tenant telemetry, surface publication, billing and recovery, and the fixture or cross-tenant defeat run. Advisory evidence, skips, substitutes and missing processes refuse. The example reports its refusals. Platform cannot link FastEnv, so this is a smaller Platform copy of the contract shape; converging them is a buy-versus-build decision.

## platform-key-loss-recovery

- Plan: feature, group platform, in progress; depends on platform-owner-agent-enrollment.
- Touchpoints: platform/src, platform/src/bin/sf, platform/tests/key_loss_recovery.rs, platform/docs/onboarding.md.
- Coverage: implemented in the binary, no seam left. The `restore` recovery-key action, `organization_restore.challenge` and `organization_restore.submit` in `claims.rs`, `Registry::complete_restore`, and `sf agent restore` replace the KeyLossRecoveryIntent and KeyLossRecovery proposal. `platform/src/owner_recovery.rs` and its `lib.rs` line are deleted, and the example no longer carries a key-loss input.
- Connection and limits: The binary serves it (`platform/docs/onboarding.md`, "Recovery after losing every agent key"). Its evidence is `platform/tests/key_loss_recovery.rs`, which is advisory: it runs under the developer's own UID.

## platform-org-vm-acceptance

- Plan: feature, group platform, status specced, ready false; depends on fastenv-ext-vm-per-org, platform-runtime-vision-acceptance, platform-customer-deploy-executor.
- Touchpoints: platform/tests, platform/docs/architecture.md, platform/docs/prd.md, crates/fastenv/docs/migration-note.md.
- Coverage: own. Seam: `acceptance::ORG_VM_ACCEPTANCE`.
- Breadcrumbs: `platform/examples/customer_work_review.rs:153`, `platform/src/acceptance.rs:9`, `platform/src/acceptance.rs:190`.
- Connection and limits: Two-org cases for deploy, task and Git, no cross-org access, stop, reboot, adoption and restore, unsupported-host refusal, and the cross-wired binding defeat run. It also waits on the unrecorded org VM design questions. The example reports its refusals.

## platform-request-cancel-reconcile

- Plan: feature, groups platform + stage-4-ci-tasks, status specced, ready false; depends on platform-service-request-dispatch, platform-defeat-hooks-test-only.
- Touchpoints: platform/src/requests.rs, platform/src/worker.rs, platform/tests.
- Coverage: own. Seam: CancelOutcome, CancelReconciler (`cancel_reconcile.rs`), over `customer_work::DispatchRef`.
- Breadcrumbs: `platform/src/cancel_reconcile.rs:9`.
- Connection and limits: Superseded by `platform-request-cancel-reconcile`. Main's `platform/src/cancellation.rs` records the cancel durably and reports `cancel_pending`, `cleanup_pending`, `canceled`, `interrupted` or `unknown` until the same operation id reconciles through `executor::Executor::query` (`platform/docs/architecture.md`, "Request cancellation"). Nothing implements this seam's trait.

## platform-runtime-vision-acceptance

- Plan: feature, group platform, status specced, ready false; depends on melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, fastenv-network-datagrams, runtime-grant-profile-release-evidence, platform-task-request-executor, melt-scheduler-recovery-acceptance.
- Touchpoints: platform/tests/git_roundtrip.sh, platform/tests, platform/docs/architecture.md, platform/docs/prd.md.
- Coverage: own. Seam: `acceptance::RUNTIME_VISION_ACCEPTANCE`.
- Breadcrumbs: `platform/examples/customer_work_review.rs:153`, `platform/src/acceptance.rs:9`, `platform/src/acceptance.rs:215`.
- Connection and limits: Cases for the Git round trip, a queued task from scale zero, rollback and exact-incarnation adoption, credential denial, cancellation without fallback, and the lost-completion defeat run, all through public APIs. Direct queue or runtime calls are a refused substitute. git_roundtrip.sh is unchanged and did not run.

## platform-surface-publication

- Plan: feature, groups platform + stage-5-hosting-ui, status specced, ready false; depends on platform-authorized-api-catalog, studio-vamp-checks, melt-wham-demo-adapter.
- Touchpoints: platform/src, platform/tests, platform/docs/ui-scheme.md, melt/examples/wham-demo.
- Coverage: own. Seam: SurfaceIntent, PublicationAuthority.
- Breadcrumbs: `platform/src/telemetry_catalog.rs:46`.
- Connection and limits: Executed-evidence digests are unverified inputs. No preview, journey or publication exists.

## platform-task-request-executor

- Plan: feature, groups platform + stage-4-ci-tasks, status specced, ready false; depends on platform-request-cancel-reconcile, melt-runtime-fastenv-provider, melt-runtime-credential-orchestration, runtime-grant-profile-release-evidence.
- Touchpoints: platform/src, platform/tests, platform/docs/architecture.md.
- Coverage: own. Seam: TaskExecutionIntent, for an implementation of main's `executor::Executor` (binary-only `executor.rs`).
- Breadcrumbs: `platform/examples/customer_work_review.rs:57`, `platform/src/executors.rs:13`.
- Connection and limits: The scaffold `ExecutorAdapter` was removed because main's `Executor` trait (submit, query, cancel by one `op-<uuid>` id) does that job. No task adapter exists and no task runs.

## platform-tasks-ci-acceptance

- Plan: feature, groups platform + stage-4-ci-tasks, status specced, ready false; depends on platform-task-request-executor, platform-ci-request-executor, platform-runtime-vision-acceptance, platform-artifact-access-retention, runtime-grant-runner-provisioning.
- Touchpoints: platform.
- Coverage: own. Seam: `acceptance::TASKS_CI_ACCEPTANCE`.
- Breadcrumbs: `platform/examples/customer_work_review.rs:153`, `platform/src/acceptance.rs:9`, `platform/src/acceptance.rs:242`.
- Connection and limits: Cases for the signed protected receipt binding, stale, replayed and developer receipts, isolated task artifacts, cross-project denial, quotas and 402 with idempotent usage, and the substitutes defeat run. Receipt verification is `executors::ProtectedReceiptVerifier`, which nothing implements.

## runtime-efficiency-bench

- Plan: feature, group fastenv, status specced, ready false; depends on fastenv-seam-services, melt-scheduler-recovery-acceptance, melt-runtime-credential-orchestration.
- Touchpoints: crates/fastenv/benches, crates/fastenv/src/bench.rs, melt/crates/melt-worker/src/worker.rs, docs/technical/runtime-architecture/11-testing.md.
- Coverage: own. Seam: AttemptRecord, AttemptOutcome, Condition, EnergyClaim (`efficiency.rs`).
- Breadcrumbs: `crates/fastenv/src/efficiency.rs:5`.
- Connection and limits: Record shape only. `fastenv bench` is unchanged. No benchmark ran and no number is claimed.

## runtime-grant-profile-release-evidence

- Plan: chore, group repo, status specced, ready false; depends on fastenv-seam-services, fastenv-runtime-storage-quota, fastenv-defeat-run-i5, runtime-grant-runner-provisioning, fastenv-native-foundation-conformance.
- Touchpoints: ci, scripts/ci-gates.sh, docs/engineering-strategy.md, ctl/docs/technical/ci-sandbox-backends.md.
- Coverage: own. Seam: ProtectedRunnerIntent, EvidenceClass.
- Breadcrumbs: `ctl/crates/sandbox/src/protected_runner.rs:6`.
- Connection and limits: Cites the foundation contract version (0, a proposal). No protected execution, receipt or release tag exists.

## runtime-sibling-placement-decision

- Plan: chore, group repo, status qa, ready true; depends on runtime-design-merge.
- Touchpoints: melt/docs/decisions.md, crates/fastenv/docs/prd.md.
- Coverage: own. Seam: NestingRelation, NestingStanding, `native_nesting_standing`, SiblingPlacementDecision::Unrecorded, DecisionUnrecorded (`placement.rs`).
- Breadcrumbs: `crates/fastenv/src/placement.rs:128`, `melt/crates/melt-runtime/src/runtime_review.rs:113`.
- Connection and limits: A sibling always answers `NeverNativeNesting`, which restates the confirmed FastEnv PRD rule. A recursive relation answers only `RequiresProtectedEvidence`. The sibling-versus-nested decision, which the PRD calls open, has the single state `Unrecorded`, and `require_recorded` refuses. `runtime_review` flags a sibling labelled with the execution as parent, which is the decision's defeat case. PlacementIntent still has no native variant. No decision is recorded and no canonical document was edited. Status qa on its own branch.

## Totals

68 features are listed. 66 have their own seam and breadcrumb. None has only a shared seam. 1 has none (platform-deploy-test-orphaned-processes), with the reason above. 1 (platform-defeat-hooks-test-only) is implemented and its seam was removed. Acceptance, defeat-run, coverage, decision and inventory records only refuse. A breadcrumb means only that a proposal type or comment exists. No feature is delivered.
