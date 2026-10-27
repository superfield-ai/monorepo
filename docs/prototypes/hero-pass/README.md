# Hero Pass synthesis candidate, 27 October 2026

This branch is a disposable, non-deployable synthesis candidate. It delivers no plan feature and supplies no acceptance or release evidence. Production defaults remain the baseline. The live forgectl plan owns requirements, dependencies, groups and completion.

Base: `2efd95359639636f2e1046b520db3022c2cffabf`. Branch: `adhoc/20261027-024619-hero-pass-synthesis`.

The installed `forgectl 0.14.5 (0b66e763)` enumerated 87 active open features (83 specced, 4 coded); all 87 were inspected with `show-feature`. Dependency-blocked features are included. This inventory is a snapshot, not a second task tracker.

## Execution and evidence boundary

One implementation worker owns scaffold, refactor and prototype. Edits/builds run through installed workctl run-only flows and flowd/forge-sandbox, with the configured agent image `sha256:453818db7b26f90f63e41933d07c152bd41f956653a8fede820c0e8adfcf4691`, unprivileged uid/gid 1003 and network disabled. Run-only commands use stricter default resource limits than the agent policy. A private scratch workctl database prevents changing the live plan. No second model is invoked. Git checkpoint operations run on the host in this isolated worktree.

Tests and test fixtures are neither created nor run. Lint and formatting checks are not run; no lint/format findings are fixed. No runtime probes, benchmarks or deployment run. The ordinary fast gate includes forbidden checks and is intentionally not run for this Hero Pass. Compile results will be recorded after scaffold integration; compilation cannot prove behavior preservation, security, integration or acceptance.

## Planned ownership boundaries

FastEnv owns native lifecycle, authority and resource enforcement; CCSD owns credential authority; Melt composes runtime, scheduler and application APIs; Platform owns tenant policy, admission and customer outcomes; ctl owns protected execution and development evidence. The prototype will use explicit unsupported boundaries where behavior is missing. No closed product code enters an open crate. No harness implementation becomes an application runtime dependency.

The per-feature coverage table is under construction. The following touchpoint inventory records every active feature before implementation; later checkpoints replace planned coverage with concrete seam locations or explicit omission reasons.

| Feature | Plan touchpoints |
| --- | --- |
| blueprint-tooling-to-bun-typescript | blueprint/*.py; blueprint/web/serve.py; blueprint/ci/report.py; blueprint/ci/gates.sh; blueprint/tests/; ci/Dockerfile |
| ccsd-bind-session-to-container | ccsd/crates/protocol/src/lib.rs; ccsd/crates/core/src; crates/fastenv/docs/service-seam.md; ccsd/docs/architecture.md |
| ccsd-container-log-adapter | ccsd/crates/core/src; ccsd/docs/adr/0006-monitoring.md; ccsd/docs/adr/0010-denial-durability-and-fencing.md; crates/fastenv/src/telemetry.rs |
| ccsd-github-app-wire-adapter | ccsd/crates/core/src; ccsd/docs/adr/0002-derivative-credentials.md |
| ccsd-proxy-transport-and-monitor | ccsd/crates |
| ci-flake-audit-and-recheck-log | ctl/crates/core/src/plan;  ctl/forgectl;  ci/skips.sh;  ci/skips.tsv;  ci/write-test-report.py;  scripts/ci-gates.sh |
| ci-infrastructure-failure-classes-and-per-check-outcomes | ctl/crates/ci/src/lib.rs;  ctl/crates/ci/src/watch.rs;  ci/write-test-report.py;  scripts/ci-gates.sh |
| ci-merge-runs-select-by-symbol-graph | ci/affected-packages.py; crates/sharp; ctl/crates/workflow/src/scope.rs; docs/engineering-strategy.md |
| ci-per-check-evidence-carry-forward | ctl/forgectl (check-merge-ready;  run-ci;  merge-feature);  ctl/crates/core;  ci/affected-packages.py |
| ci-run-records-oom-kill-as-infrastructure-failure | ctl/crates/ci/src/watch.rs; ctl/crates/ci/src/lib.rs |
| ctl-agent-sandbox-on-fastenv | ctl/crates/agent/src; ctl/workctl; ctl/crates/sandbox/src; ctl/docs/architecture.md |
| ctl-ci-fastenv-backend | ctl/crates/sandbox/src/backend.rs; ctl/crates/ci/src/ci_sandbox.rs; ctl/crates/ci/src/job_evidence_writer.rs; ctl/docs/technical/ci-sandbox-backends.md |
| ctl-nested-containers-via-fastenv | ctl/crates/sandbox/src/backend.rs; ctl/crates/ci/src/exec.rs; ctl/crates/flowd/src; crates/fastenv/src/service.rs |
| ctl-registry-descriptor-transport | ctl/crates/oci/src/descriptor.rs; ctl/crates/oci/src/access.rs; ctl/crates/flowd; ctl/crates/flowd-client |
| fastenv-ci-regression-coverage | ci/select-packages.sh; scripts/ci-gates.sh; ci/skips.tsv; ci/not-run-in-ci.tsv; crates/fastenv/tests |
| fastenv-controller-reservations | crates/fastenv/src/service.rs; crates/fastenv/src/journal.rs; crates/fastenv/src; crates/fastenv/tests |
| fastenv-credential-activation | crates/fastenv/src/service.rs; crates/fastenv/src/ns/mod.rs; crates/fastenv/src/deployment.rs; crates/fastenv/docs/service-seam.md |
| fastenv-defeat-run-i5 | crates/fastenv/src/ns/seccomp.rs; crates/fastenv/src/security_regression.rs; crates/fastenv/docs/redesign-architecture.md; ci/not-run-in-ci.tsv |
| fastenv-docker-app-profile-completion | crates/fastenv/src/docker; crates/fastenv/src/conformance/docker.rs; melt/crates/melt-runtime/tests/docker_conformance.rs |
| fastenv-ebpf-extension-disposition | crates/fastenv/docs/prd.md; crates/fastenv/docs/rootless-design.md; crates/fastenv/docs/architecture.md |
| fastenv-ext-vm-design | crates/fastenv/src/guest_harness.rs; crates/fastenv/src/host_control_plane.rs; crates/fastenv/docs/migration-note.md; crates/fastenv/docs/architecture.md |
| fastenv-ext-vm-per-org | crates/fastenv/src/host_control_plane.rs; crates/fastenv/src/guest_harness.rs; crates/fastenv/src/deployment.rs; crates/fastenv/docs/migration-note.md |
| fastenv-launcher-from-melt | melt/crates/melt-runtime/src/launch.rs; melt/crates/melt-runtime/src/rootless.rs; melt/crates/melt-runtime/src/seccomp.rs; melt/crates/melt-runtime/src/usage.rs; crates/fastenv/src/ns/mod.rs |
| fastenv-native-containment-prototype | crates/fastenv/src/ns; crates/fastenv/src/service.rs; crates/fastenv/tests |
| fastenv-native-foundation-conformance | crates/fastenv/src/conformance; crates/fastenv/tests; melt/crates/melt-runtime/tests/provider_conformance.rs |
| fastenv-network-datagrams | crates/fastenv/src/ns/mod.rs; crates/fastenv/src/service.rs; melt/crates/melt-quic; platform/tests |
| fastenv-network-protocol-compat | platform/src; platform/tests/git_roundtrip.sh; melt/crates/melt-quic; crates/fastenv/docs/service-seam.md |
| fastenv-network-relay | crates/fastenv/src/ns/mod.rs; crates/fastenv/src/service.rs; melt/crates/melt-runtime/src/net.rs; crates/fastenv/docs/redesign-architecture.md |
| fastenv-policy-tightening-transaction | crates/fastenv/src/socket_grant.rs; crates/fastenv/src/journal.rs; crates/fastenv/src/service.rs; crates/fastenv/tests |
| fastenv-recursive-containment | crates/fastenv/src/ns; crates/fastenv/src/service.rs; crates/fastenv/src/job; crates/fastenv/tests |
| fastenv-registry-live-source | crates/fastenv/src/layer_cache.rs; crates/fastenv/src/backend.rs; crates/fastenv/tests |
| fastenv-runtime-log-pipeline | crates/fastenv/src/service.rs; crates/fastenv/src/telemetry.rs; crates/anomaly; ccsd/docs/adr/0006-monitoring.md |
| fastenv-runtime-storage-quota | crates/fastenv/src/quota.rs; crates/fastenv/src/du.rs; crates/fastenv/src/service.rs; crates/fastenv/docs/prd.md |
| fastenv-runtime-telemetry | crates/fastenv/src/telemetry.rs; melt/crates/melt-runtime/src/usage.rs; crates/anomaly; melt/docs/design/telemetry-conventions.md |
| fastenv-runtime-watchdog | crates/fastenv/src/service.rs; crates/fastenv/src/run_cgroup.rs; crates/fastenv/src/deployment.rs |
| fastenv-seam-services | crates/fastenv/src/service.rs; crates/fastenv/src/main.rs; crates/fastenv/src/deployment.rs; crates/fastenv/docs/service-seam.md |
| fastenv-socket-sender-binding | crates/fastenv/src/socket_grant.rs; crates/fastenv/src/service.rs; crates/fastenv/tests/socket_grant.rs |
| fastenv-storage-bound-feasibility | crates/fastenv/src; crates/fastenv/docs/service-seam.md; crates/fastenv/tests |
| fastenv-wire-event-log-streams | crates/fastenv/src/backend.rs; crates/fastenv/src/service.rs; crates/fastenv/tests |
| fastenv-wire-lifecycle-server | crates/fastenv/src/service.rs; crates/fastenv/src/backend.rs; crates/fastenv/src/journal.rs; crates/fastenv/tests |
| forgectl-dynamic-lanes-and-pending-batches | ctl/forgectl;  ctl/crates/core;  crates/sharp |
| forgectl-speculative-merge-queue | ctl/crates/core (dag;  plan results);  ctl/forgectl (check-merge-ready;  merge-feature;  sync-branch;  run-ci);  ctl/crates/ci/src/workflow.rs |
| melt-agent-flow-runtime | melt/crates/melt-flow; melt/examples/agent-graph; melt/docs/architecture.md |
| melt-deploy-compose-ramp | melt/crates/melt-cli/src; melt/docs/design/deploy.md; melt/crates/melt-runtime/tests |
| melt-requirements-review-disposition | melt/docs; melt/crates; docs/engineering-strategy.md |
| melt-runbook-operator-authentication | melt/crates/melt-cli/src/main.rs; melt/crates/melt-cli/src/runbook_run.rs; melt/crates/melt-runbook; melt/docs/blockers.md |
| melt-runtime-credential-orchestration | melt/crates/melt-runtime/src/lib.rs; melt/crates/melt-cred/src; melt/docs/design/runtime.md; melt/docs/design/deploy.md |
| melt-runtime-delete-launcher | melt/crates/melt-runtime/src; melt/crates/melt-runtime/Cargo.toml; scripts/product-deps.toml; melt/docs/architecture.md |
| melt-runtime-fastenv-provider | melt/crates/melt-runtime/src/lib.rs; melt/crates/melt-cli/src; melt/docs/design/deploy.md; melt/docs/design/runtime.md |
| melt-runtime-native-default | melt/crates/melt-runtime/src/lib.rs; melt/crates/melt-cli/src; melt/docs/design/runtime.md; melt/README.md |
| melt-runtime-testhelpers-native | melt/crates/melt-runtime/src/testpg.rs; melt/crates/melt-runtime/src/testmail.rs; melt/crates/melt-runtime/src/testrt.rs; melt/crates/melt-runtime/tests |
| melt-scheduler | melt/crates/melt-runtime/src/lib.rs; melt/crates/melt-queue/src/lib.rs; melt/crates/melt-worker/src/worker.rs; melt/docs/design/scheduler.md |
| melt-scheduler-event-sources | melt/crates/melt-runtime; melt/crates/melt-queue; melt/docs/design/scheduler.md; melt/docs/design/deploy.md |
| melt-scheduler-recovery-acceptance | melt/crates/melt-runtime/tests; melt/crates/melt-worker/tests; melt/crates/melt-queue/tests |
| melt-support-recovery-recipient-binding | melt/crates/melt-auth/src/support_recovery.rs; melt/crates/melt-auth/src/recovery_flow.rs; melt/crates/melt-auth/tests |
| melt-worker-api-transport | melt/crates/melt-worker; melt/crates/melt-queue; melt/crates/melt-quic; melt/docs/design/scheduler.md |
| platform-architecture-evaluation-baselines | platform; blueprint/docs/research-program.md; blueprint/tests |
| platform-artifact-access-retention | platform/src/requests.rs; platform/src; platform/tests/service_requests.rs |
| platform-authorized-api-catalog | platform/src; platform/tests; platform/docs/ui-scheme.md |
| platform-billable-service-admission | platform/src/requests.rs; platform/src/billing.rs; platform/src/payments.rs; platform/tests |
| platform-blueprint-audit | platform |
| platform-blueprint-engine-baseline | platform/src/dave.rs; platform/tests; blueprint |
| platform-ci-request-executor | platform/src; platform/tests; ctl/docs/architecture.md |
| platform-consented-audit-dataset | platform; blueprint/docs/research-program.md; blueprint/tests |
| platform-customer-deploy-executor | platform/src; platform/tests; platform/docs/architecture.md |
| platform-customer-telemetry | platform/src; platform/tests/stage5_hosting.rs; melt/crates/melt-cli; melt/crates/melt-telemetry |
| platform-eula-training-provenance | platform/src; platform/tests; platform/docs/prd.md |
| platform-expert-model | platform |
| platform-hosting-ui-product-acceptance | platform/tests; platform/docs/prd.md; platform/docs/architecture.md |
| platform-key-loss-recovery | platform/src; platform/src/bin/sf; platform/tests/onboarding_acceptance.rs; platform/docs/onboarding.md |
| platform-melt-open-plan-review | docs/code-reviews/2026-10-26-platform-melt-open-plan-review.md |
| platform-org-vm-acceptance | platform/tests; platform/docs/architecture.md; platform/docs/prd.md; crates/fastenv/docs/migration-note.md |
| platform-owner-agent-enrollment | platform/src; platform/src/bin/sf; platform/tests; platform/docs/architecture.md |
| platform-owner-recovery-training-policy | platform/docs/architecture.md; platform/docs/onboarding.md; platform/docs/prd.md |
| platform-projects-service-enablement | platform/src; platform/tests; platform/docs/architecture.md; platform/docs/prd.md |
| platform-recovery-key-provisioning | platform/src; platform/src/bin/sf; platform/tests; platform/docs/onboarding.md |
| platform-request-cancel-reconcile | platform/src/requests.rs; platform/src/worker.rs; platform/tests |
| platform-runtime-vision-acceptance | platform/tests/git_roundtrip.sh; platform/tests; platform/docs/architecture.md; platform/docs/prd.md |
| platform-service-request-dispatch | platform/src/requests.rs; platform/src/worker.rs; platform/tests/service_requests.rs |
| platform-source-snapshot-pinning | platform/src/requests.rs; platform/src; platform/tests/service_requests.rs |
| platform-surface-publication | platform/src; platform/tests; platform/docs/ui-scheme.md; melt/examples/wham-demo |
| platform-task-request-executor | platform/src; platform/tests; platform/docs/architecture.md |
| platform-tasks-ci-acceptance | platform |
| runtime-efficiency-bench | crates/fastenv/benches; crates/fastenv/src/bench.rs; melt/crates/melt-worker/src/worker.rs; docs/technical/runtime-architecture/11-testing.md |
| runtime-grant-profile-release-evidence | ci; scripts/ci-gates.sh; docs/engineering-strategy.md; ctl/docs/technical/ci-sandbox-backends.md |
| runtime-grant-runner-provisioning | docs/engineering-strategy.md; ctl/docs/technical/ci-sandbox-backends.md; ci; scripts |
| runtime-sibling-placement-decision | melt/docs/decisions.md; crates/fastenv/docs/prd.md |
