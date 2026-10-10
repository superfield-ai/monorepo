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

The local server in `src/main.rs` implements only a small portion of the Git ingress box. It binds to loopback and delegates Git smart HTTP to the installed `git-http-backend`. With a database, a claimed agent reaches only its own tenant's repositories, under the [tenant policy](#tenants-and-git-ingress) below. A process-wide bootstrap token still mints development tokens for the development space. Production ingress must still add TLS at the edge, limits, and audit events. The worker already enforces [protected refs](#protected-refs).

The browser URL is derived from a persistent browser installation public key, not from ambient device attributes. The URL is a short-lived pairing rendezvous. The CLI signs a fresh claim challenge with a CCSD-held agent key; subsequent authorization uses the enrolled principal and scoped sessions, not the route hash. See [onboarding](onboarding.md) for recovery and one-time claim semantics.
After claim, the browser must also prove possession of its installation key and receive an audience role before Platform serves a company surface or data.

## Durable identifiers and authority

- `tenant_id` owns one or more `project_id` values.
- `agent_id` binds a verified public key to a tenant and grants; a browser installation key identifies a pairing address only.
- A project contains `repo_id` values. Every source-driven request carries `repo_id`, immutable commit SHA, and requestor identity.
- A `run_id` identifies a single audit, CI run, or task. It pins the tool version, policy version, input digest, and output artifact manifest.
- A `deployment_id` points at an immutable build artifact digest and the runtime configuration digest; promotion changes a route pointer only after health checks.
- Git ref updates are treated as untrusted events until the identity, authorization, and source SHA are recorded. A mirror never gets to claim the protected merge gate's authority.

### Tenants and Git ingress

This is Platform policy, decided for the `platform-tenant-git-ingress` feature. Projects do not exist yet, so a repository belongs to its tenant directly. A later project feature puts a `project_id` between them.

1. **The first claim creates the tenant.** The statement that binds a pairing address to a new agent also creates one new tenant and places the agent in it. The tenant ID is a random UUID. One tenant has one agent today. A policy for adding a second agent to a tenant is not defined yet.
2. **Recovery keeps the tenant.** A recovery moves the agent's pairing address only. The agent keeps its ID, its key, its tenant, and so every repository in that tenant.
3. **An agent enrolled before tenants existed** gets a new tenant at its next session renewal. The seed never writes rows, so the application does this.
4. **A repository belongs to one tenant.** Its Git URL is `/git/<tenant_id>/<name>.git`. The owner path component is the tenant ID, in its lowercase canonical form. The name is unique within the tenant.
5. **The tenant comes from the principal, never from the path.** An agent session carries `agent:self`, `repo:create`, `git:read`, and `git:write`. The scopes name what the agent may do. The tenant is looked up from the agent ID on every request, so a change to the agent takes effect at once. `POST /v1/repos` may omit `owner`; the server then supplies the caller's tenant. An `owner` that is not the caller's tenant ID is refused.
6. **The Git worker is the authority.** The edge passes the verified principal to the worker with every `repo.create` and `git.backend` call. The worker resolves the principal's tenant and checks the owner component itself. The edge checks only the scope.
7. **A refusal reveals nothing.** A request for a repository outside the caller's tenant answers `404 not found`, byte for byte the same answer as a repository that does not exist. A create under another tenant's ID answers `404` too, before any lookup.
8. **The development space.** A token minted with the bootstrap token (`POST /v1/tokens`) has no tenant. It reaches only repositories that have no tenant, whose owner is any safe name that is not shaped like a UUID. UUID-shaped owners are reserved for tenants. An agent session never reaches the development space, and a development token never reaches a tenant. Repositories created through the bootstrap path before tenants existed stay in the development space. `tests/git_roundtrip.sh` runs entirely there. Without a database there are no tenants, so only the development space exists.

### Protected refs

This is Platform policy, decided for the `platform-protected-refs` feature. The Git worker enforces it on the server. The client is never trusted to enforce it.

1. **What a protected ref refuses.** A push may not delete a protected ref. A push may not move a protected ref to a commit that does not contain its current commit. A fast-forward lands. Creating a protected ref that does not exist yet also lands.
2. **The default.** Every repository protects its default branch. That is the ref its `HEAD` names, `refs/heads/main` today. The default cannot be lifted.
3. **Naming more.** The repository's owner names more refs with `POST /v1/repos/<owner>/<name>/protected-refs` and the body `{"ref": "<full ref name>"}`. The call needs `git:write`. It answers 201 for a new name. It answers 200 for a name already held. A name is a full ref name under `refs/` that `git check-ref-format` accepts. It is at most 255 bytes long. It matches one ref exactly. Patterns are not supported. A repository holds at most 100 named refs. `GET` on the same path lists the default and the named refs. It needs `git:read`. A repository outside the caller's space answers 404, the same as one that does not exist.
4. **No call removes a protection.** Naming a ref only tightens the policy. A stolen session can add a protection. It can never lift one. Who may lift a protection is not defined yet.
5. **A refusal is whole.** The worker's `pre-receive` hook checks every update in a push before Git applies any of them. One refused update refuses the whole push. No ref changes, not even an update that was allowed. The remote names each refused ref.
6. **Where it runs.** The worker runs `git-http-backend` with `core.hooksPath` set to a hook directory it owns. That directory sits beside the repositories. Git never serves it. The hook runs the Platform binary itself. Before each push the worker reads the named refs from the registry and passes them to the hook. A push is refused when the hook is missing. It is refused when the registry cannot be read. The named refs live in the `protected_refs` table. They go when their repository goes.
7. **Without a database.** Only the default branch is protected. A call to name a ref answers 501.

Git itself refuses to delete the branch that `HEAD` names. Platform does not rely on that default.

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
