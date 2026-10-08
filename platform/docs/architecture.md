# Platform architecture

## Ownership

`platform` owns agent onboarding, Dave (the Superfield agent and his skills), hosted identity, tenants, projects, Git ingress, service requests, public APIs, generated surface publication, and billing/quotas. Each downstream system retains its own authority: `forgectl` for work plans and gates, `flowd` for protected effects and evidence, FastEnv for execution isolation, CCSD for agent keys and secrets, Blueprint for audit rules, Melt for first-class application packaging, and Chord/Vamp for the generated UI contract and its evaluation.

Platform's target implementation is a Melt application. Reusable application behavior is added to Melt as features in the monorepo plan; lower-level Superfield capabilities are changed in their owning repositories and integrated through Melt. The [engineering strategy](../docs/engineering-strategy.md) defines this development loop and the transition from the current prototype.

```text
Human browser -> pairing page -> local agent + verified sf CLI + CCSD key
                                      |
                               TLS + identity edge
                                      |
                 Platform control plane ---- durable identity/project/request store
                       |       |       |       |       |
                       |       |       |       |       +-- Chord surfaces + Vamp publication gate
                       |       |       |       +---------- app deployments + telemetry
                       |       |       +------------------ FastEnv tasks
                       |       +-------------------------- flowd CI and workctl/forgectl
                       +---------------------------------- Git repository storage + Blueprint audit
```

Dave sits beside the control plane. He reaches a third-party model provider through an OpenAI-compatible API and reaches Platform only through its public API under the customer's grants. No repository content or secret crosses to the provider. The Superfield Git remote is the first service every customer uses, because every later service reads source from it.

The local server in `src/main.rs` implements only a small portion of the Git ingress box. It binds to loopback, uses one process-wide token, and delegates Git smart HTTP to the installed `git-http-backend`. Production ingress must replace that token with tenant identity and per-repo grants, and must add TLS at the edge, request streaming, limits, audit events, and protected ref updates.

The browser URL is derived from a persistent browser installation public key, not from ambient device attributes. The URL is a short-lived pairing rendezvous. The CLI signs a fresh claim challenge with a CCSD-held agent key; subsequent authorization uses the enrolled principal and scoped sessions, not the route hash. See [onboarding](onboarding.md) for recovery and one-time claim semantics.
After claim, the browser must also prove possession of its installation key and receive an audience role before Platform serves a company surface or data.

## Durable identifiers and authority

- `tenant_id` owns one or more `project_id` values.
- `agent_id` binds a verified public key to a tenant and grants; a browser installation key identifies a pairing address only.
- A project contains `repo_id` values. Every source-driven request carries `repo_id`, immutable commit SHA, and requestor identity.
- A `run_id` identifies a single audit, CI run, or task. It pins the tool version, policy version, input digest, and output artifact manifest.
- A `deployment_id` points at an immutable build artifact digest and the runtime configuration digest; promotion changes a route pointer only after health checks.
- Git ref updates are treated as untrusted events until the identity, authorization, and source SHA are recorded. A mirror never gets to claim the protected merge gate's authority.

## Integration contracts

| Capability | Platform sends | System returns |
|---|---|---|
| Dave inference | Conversation turns without repository content or secrets, skill definitions, pinned model ID | Model text and token usage, recorded on the usage ledger |
| Blueprint audit | Authorized source snapshot, Blueprint release, audit profile | Findings with rule IDs and evidence; later, grounded architecture suggestions |
| CI / forge | Project identity, source SHA, workflow digest, requested operation | Flowd receipt and commit-bound status; forgectl plan state |
| FastEnv task | Snapshot, task manifest, resource/network grants, CCSD handle | Attested outcome, logs, artifacts, termination status |
| Application runtime | Artifact digest, runtime class, database and route configuration | Deployment state, health, rollback record |
| Telemetry | Tenant/project/deployment identity, OTLP or native events | Scoped traces, metrics, logs, anomaly findings |
| Generated UI | Authorized entity/action catalog, pinned Chord contract and company intent | Validated spec, Vamp evidence, published surface version |

No platform API may turn a submitted `success` string into a green protected gate. The authority and evidence remain with `flowd`. Audit findings are advisory until an authorized work request is created. A model distilled from Blueprint is a future optimization; its answers retain rule citations and version identity, and model output never substitutes for a deterministic gate.

Generated UI is also a request, not authority. Platform binds its Chord action names to server-side permissions and data scopes, and Vamp proves the rendered result before publication. The [UI scheme](ui-scheme.md) describes the proposed API catalog and the existing component vocabulary.

## Deployment classes

1. **OCI/Docker compatible:** accept an immutable image digest and run it under a documented isolation and network policy.
2. **Postgres-backed:** provision a project-scoped database, issue credentials through CCSD, and bind migrations to an application release.
3. **FastEnv native:** run a task or service using FastEnv's project VM boundary and lifecycle.
4. **Melt native:** consume Melt's application manifest, health and telemetry conventions, and package it into a supported runtime class.

These are product interfaces, not claims that the corresponding runtime is implemented here today. The target trust boundary follows FastEnv's project VM design. Customer code, build scripts, and tests never execute in the platform API process.
