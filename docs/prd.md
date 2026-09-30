# Platform product requirements

**Status:** product direction and initial implementation scope, 30 September 2026.

## Product

Superfield Platform is a hosted software delivery and application runtime service at `superfield.co`. A customer can use it beside GitHub or another source host, or make it their Git remote. The service should make expert code work and serious application hosting accessible without requiring the customer to operate the underlying forge, CI workers, agents, or runtime.

The smallest useful unit is a **project** with one or more repositories and independently enabled services. Repository hosting is an entry point, not a prerequisite for every service: a customer may use CI only, request a one-off FastEnv task, or deploy an application from an authorized source mirror.

## User journeys

1. **Connect code.** Create a project and repository, authenticate, add a `superfield` Git remote, and push. Existing remotes remain valid. If the project has no Git repository, Platform creates an empty remote first; the user clones it and makes the first commit. The service records the source commit and branch for every downstream operation. Source-host mirroring is optional and must preserve clear authority over which ref triggers work.
2. **Request a code audit.** Choose a ref and an audit profile. The service snapshots that exact commit, evaluates applicable versioned Blueprint rules, and returns findings with rule IDs, file and line evidence, severity, confidence, and suggested remediation. An audit can propose a `forgectl` work plan; it does not silently change code.
3. **Run CI.** Define a CI workflow for a ref and run it under `flowd`/FastEnv. The result is bound to commit SHA and workflow digest. Users can consume CI without an agent or hosted app.
4. **Run one task.** Start a FastEnv workspace on demand, give it a bounded task, inspect logs and artifacts, and shut it down. Credentials are brokered by CCSD according to explicit grants.
5. **Host an application.** Deploy a versioned artifact as an OCI/Docker image, a Postgres-backed service, or a FastEnv-native workload. Receive health, logs, traces, metrics, rollback, and credential management. `melt` applications have a first-class deployment and telemetry path.

## Requirements

| ID | Requirement and acceptance evidence |
|---|---|
| P1 | Authenticated user can create a repo, push and fetch over a documented Git remote. Unauthorized users cannot read or mutate it. Path and protocol inputs cannot escape the assigned repository. |
| P2 | A project can attach another Git host without forcing a move. A request names one immutable commit SHA, and mirroring conflicts cannot silently select a different source. |
| P3 | Audit output cites an immutable Blueprint release and exact source commit. Findings distinguish deterministic rule checks from model judgment and include inspectable evidence. |
| P4 | Model-assisted architecture advice is grounded in retrieved Blueprint rules and tenant-authorized code. Training or distillation uses only source and outputs for which Superfield has explicit rights; one customer's private code never becomes another customer's model context or training data by default. |
| P5 | CI runs alone, with commit-bound results and protected execution. A green status cannot be asserted by a customer workload or stale job. |
| P6 | On-demand tasks have explicit runtime, resource, network, credential, and expiry limits. The customer can retrieve outputs and terminate the task. |
| P7 | A deployment specifies an artifact digest, runtime class, resources, network exposure, database attachment, health contract, and rollback target. Operations are observable and reversible. |
| P8 | Telemetry has tenant-scoped collection and retention. `melt` can emit native telemetry; other workloads use documented open protocols. |
| P9 | Secrets are issued by CCSD under scoped policy. Secret values do not enter source control, audit reports, job logs, or model prompts. |
| P10 | Account, project, repository, job, task, and deployment operations produce attributable audit events and enforce quotas before expensive work starts. |

## Service independence

Users can enable `audit`, `ci`, `task`, and `app` independently for a project. Each service receives a source snapshot or artifact through a controlled interface and returns a durable result. A Git push alone does not schedule an agent or deploy code.

## First milestone

The first milestone is the local development forge: repository creation and Git smart HTTP push/fetch. It proves the remote workflow and supplies a source repository for later services. It is intentionally not a public production service.
