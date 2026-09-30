# Platform architecture

## Ownership

`platform` owns hosted identity, tenants, projects, Git ingress, service requests, public APIs, status views, and billing/quotas. Each downstream system retains its own authority: `forgectl` for work plans and gates, `flowd` for protected effects and evidence, FastEnv for execution isolation, CCSD for secrets, Blueprint for audit rules, and Melt for first-class application packaging.

```text
Git client / browser / API client
             |
      TLS + identity edge
             |
  Platform control plane ---- durable project and request store
       |       |       |       |
       |       |       |       +-- app deployments + telemetry
       |       |       +---------- FastEnv tasks
       |       +------------------ flowd CI and workctl/forgectl
       +-------------------------- Git repository storage + Blueprint audit
```

The local server in `src/main.rs` implements only a small portion of the Git ingress box. It binds to loopback, uses one process-wide token, and delegates Git smart HTTP to the installed `git-http-backend`. Production ingress must replace that token with tenant identity and per-repo grants, and must add TLS at the edge, request streaming, limits, audit events, and protected ref updates.

## Durable identifiers and authority

- `tenant_id` owns one or more `project_id` values.
- A project contains `repo_id` values. Every source-driven request carries `repo_id`, immutable commit SHA, and requestor identity.
- A `run_id` identifies a single audit, CI run, or task. It pins the tool version, policy version, input digest, and output artifact manifest.
- A `deployment_id` points at an immutable build artifact digest and the runtime configuration digest; promotion changes a route pointer only after health checks.
- Git ref updates are treated as untrusted events until the identity, authorization, and source SHA are recorded. A mirror never gets to claim the protected merge gate's authority.

## Integration contracts

| Capability | Platform sends | System returns |
|---|---|---|
| Blueprint audit | Authorized source snapshot, Blueprint release, audit profile | Findings with rule IDs and evidence; later, grounded architecture suggestions |
| CI / forge | Project identity, source SHA, workflow digest, requested operation | Flowd receipt and commit-bound status; forgectl plan state |
| FastEnv task | Snapshot, task manifest, resource/network grants, CCSD handle | Attested outcome, logs, artifacts, termination status |
| Application runtime | Artifact digest, runtime class, database and route configuration | Deployment state, health, rollback record |
| Telemetry | Tenant/project/deployment identity, OTLP or native events | Scoped traces, metrics, logs, anomaly findings |

No platform API may turn a submitted `success` string into a green protected gate. The authority and evidence remain with `flowd`. Audit findings are advisory until an authorized work request is created. A model distilled from Blueprint is a future optimization; its answers retain rule citations and version identity, and model output never substitutes for a deterministic gate.

## Deployment classes

1. **OCI/Docker compatible:** accept an immutable image digest and run it under a documented isolation and network policy.
2. **Postgres-backed:** provision a project-scoped database, issue credentials through CCSD, and bind migrations to an application release.
3. **FastEnv native:** run a task or service using FastEnv's project VM boundary and lifecycle.
4. **Melt native:** consume Melt's application manifest, health and telemetry conventions, and package it into a supported runtime class.

These are product interfaces, not claims that the corresponding runtime is implemented here today. The target trust boundary follows FastEnv's project VM design. Customer code, build scripts, and tests never execute in the platform API process.
