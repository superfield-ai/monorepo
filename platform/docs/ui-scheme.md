# Agent-generated company interfaces

**Status:** integration contract, with the catalog live. Platform serves the versioned, principal-scoped catalog described in [The implemented catalog](#the-implemented-catalog) (`src/api_catalog.rs`). It does not yet host Chord or Vamp, store surface specs, or publish surfaces. The tables below distinguish existing Studio protocol vocabulary from proposed Platform API operations.

## Ownership and publication

The local agent asks what the company's people need to see and operate. It receives a **versioned, principal-scoped catalog** from `GET /v1/catalog`: entity schemas, readable data bindings, named actions, role policy, allowed Chord components, and supported surface classes. It emits a Chord **domain spec** as data, not browser code. Platform validates it against the pinned Chord schema and capability registry, renders a preview, runs Vamp checks and an executed human journey, then publishes a versioned surface after the authorized actor approves publication.

The authoritative server remains the action boundary. A spec may reference a capability only when the agent's role and the company's policy permit it; editing the spec cannot widen those grants. Generated UI cannot contain arbitrary HTML, JavaScript, expressions, or direct secret values. A company can have distinct surfaces for operators, finance, developers, and executives. The same domain model can provide desktop and mobile layouts.

## Existing Studio vocabulary

The [Chord contract](https://github.com/superfield-ai/studio/tree/main/chord) currently defines `runtimeVersion: "1"`, entities, views, actions, roles, and desktop/mobile surfaces. Its bounded components include `container`, `stack`, `grid`, `text`, `heading`, `badge`, `key-value`, `list`, `data-table`, `form`, `field`, `markdown-editor`, `markdown-preview`, `outline`, `tree`, `timeline`, `chart`, `action`, and `placeholder`. The [capability registry](https://github.com/superfield-ai/studio/blob/main/chord/capabilities.json) names `entity.save`, `view.navigate`, `surface.promote`, `studio.steer`, and `studio.publish`; it describes required authority but grants none. Platform must pin a Chord release and negotiate extensions instead of treating these current names as a permanent list.

The [Vamp harness](https://github.com/superfield-ai/studio/tree/main/vamp) checks schema validity, resolved bindings, known components and actions, and browser console errors before quality ranking. Platform publication additionally needs executed role/action journeys and accessibility evidence for the requested surface.

[Wham](https://github.com/superfield-ai/wham) is a Rust/WebAssembly canvas forms library with its own widget and accessibility model. It is a possible renderer or component source for specialized forms; it is not the Chord wire contract. A Wham-backed surface must still obey Platform action authority and pass equivalent executed checks.

## Proposed Platform API catalog

These operation names describe the intended agent-visible catalog. The catalog route and the operations that [the implemented catalog](#the-implemented-catalog) lists are served. The others are **not implemented** in the current Git development server. Every operation requires a scoped principal, schema validation, idempotency for writes, tenant binding, and an auditable result.

| Domain | Read operations | Mutating operations |
|---|---|---|
| Identity and organization | `GET /v1/me`, `/v1/organization`, `/v1/agents` | agent revoke/rotate, organization policy proposals |
| Projects and source | `GET /v1/projects`, `/v1/repos`, `/v1/refs` | project/repo creation on the Superfield remote |
| Dave conversations | `GET /v1/conversations`, `/v1/conversations/{id}` | `POST /v1/conversations`, `POST /v1/conversations/{id}/messages` |
| Audit | `GET /v1/audits`, `/v1/audits/{id}/findings` | `POST /v1/audits`, create forgectl proposal |
| CI | `GET /v1/ci/runs`, `/v1/ci/runs/{id}` | `POST /v1/ci/runs`, cancel run |
| FastEnv tasks | `GET /v1/tasks`, `/v1/tasks/{id}/artifacts` | `POST /v1/tasks`, terminate task |
| Apps and deployments | `GET /v1/apps`, `/v1/deployments`, `/v1/health` | app creation, deploy, rollback, route update |
| Data and secrets | `GET /v1/databases`, secret metadata only | provision database, request CCSD grant/rotation |
| Telemetry | traces, metrics, logs, anomaly findings | alert and retention policy proposals |
| Usage and billing | metered usage, price version, deferred-credit balance, amount owed, invoices, payment state | payment authorization and credit acceptance through separately authorized flow |
| UI surfaces | `GET /v1/catalog`, `/v1/surfaces`, preview evidence | create spec version, preview, publish, revoke |

The generated page receives only the subset of operations and data that its audience may use. Billing actions, secret grants, deployment promotion, and agent revocation require authority beyond merely rendering a button. The catalog carries schema and capability versions so an agent can generate a surface against a stable contract and revalidate it before publication.

## The implemented catalog

`platform-authorized-api-catalog`. The catalog is a description. It grants nothing. Every action route keeps its own authorization (scope, tenant, service enablement, role or proof), and no route reads the catalog to decide.

**Routes.** All three are open at the auth layer, because a browser holds a cookie and no bearer. The handler identifies the caller itself and refuses anything it cannot identify.

| Route | Credential | Audience |
|---|---|---|
| `GET /v1/catalog` | A claimed agent's session bearer | `member` |
| `GET /v1/catalog` | A browser session cookie with the `billing` role | `browser` |
| `POST /v1/catalog` with `{"challenge_id", "public_key", "signature"}` | The owner's proof of possession, over a `prove` challenge from `POST /v1/recovery-keys/challenges` | `owner` |
| `POST /v1/catalog/check` | As `GET /v1/catalog` | `member` or `browser` |

A bearer that is present decides: one that is not a claimed agent's session is refused and never retried as a cookie. A bootstrap-minted development token is never a member. The owner route ignores any bearer. Its challenge is single use, the key must still be the tenant's active recovery key, and a challenge for another action (`rotate`, `enroll`) is refused there and spent only by its own route. Each allowed or refused owner read writes a `catalog.read` audit row naming the key's fingerprint. A prove challenge's context names the tenant and the action `prove`, and the catalog it unlocks is read-only, so spending a prove challenge on it is safe.

**One catalog is for one tenant and one audience.** The tenant comes from the credential and the database, never from a query, header or body. A request that names another tenant gets the caller's own catalog. A member's catalog lists the tenant's projects with their repositories and enabled services. It lists an operation only when the real route would reach its own work. The gate for each operation is recorded in its entry (`requires_scope`, `requires_service`, `authority`). A service operation (`audits.submit`, `ci.submit`, `tasks.submit`, `deployments.submit`) appears only when a project of the tenant has that service enabled on at least one attached repository, which is what request admission checks. Dave's operations appear only when a model provider is configured. A browser's catalog holds the billing page and checkout. The owner's holds the recovery-key status, rotation, revocation and agent enrollment. An operation another audience alone could use is absent, not marked denied.

**Pinned Chord vocabulary.** The `chord` section comes from `melt-ui`'s embedded `runtimeVersion` 1 contract after its digest pin verifies. It carries the runtime and registry versions, the schema and capability digests, the component names, the surface classes, and every capability token with `privileged` and `offered`. Only `view.navigate` is offered, because Platform has no entity store or studio tooling behind `entity.save`, `surface.promote`, `studio.steer` or `studio.publish` yet. If the pin does not verify, the route answers `500 chord_pin_unverified`.

**Versioned, and fail closed.** `catalog_version` is the shape of the document. `policy_digest` is the SHA-256 of the rest of it, so any change of project, service, scope, role, contract or operation set changes it. `POST /v1/catalog/check` takes `{"catalog_version", "policy_digest", "chord": {"runtime_version", "registry_version"}, "capabilities": [..], "operations": [..]}` and answers `200` only when every version matches and every reference is held. A different catalog version (`catalog_version_drift`), Chord version (`chord_version_drift`) or policy digest (`policy_drift`) answers `409`. A capability the pinned registry does not name (`unknown_capability`), one it names and Platform does not offer (`capability_not_offered`), or an operation absent from this caller's catalog (`operation_not_in_catalog`) answers `422` with the first offender in `detail`. A body with an unknown field or a missing version answers `400`. `platform-surface-publication` binds a spec to a catalog through this check. It still verifies the spec itself.

**Never listed.** The first claim comes before any credential, so no catalog lists it. The discovery document describes it under `claim.recovery_key`: the claim proves the agent key and a fresh recovery key together, and creates the tenant with that key active ([Recovery-key protocol and provisioning](onboarding.md#organization-recovery-and-ownership)). No catalog lists a way to provision or revoke a recovery key, or a session renewal that makes a tenant, because none exists. The owner's catalog offers rotation as the only key change.

**Not listed yet.** Dataset and model operations (tenant-scoped since `platform-dataset-admit-tenant-scope`, not yet in the table), EULA acceptance and withdrawal, request artifact and snapshot transfer, usage posting, and anything only the executor calls. Absence is safe. A later feature adds an operation by adding a row to the table in `src/api_catalog.rs`.

**Evidence.** `tests/authorized_api_catalog.rs` reads the catalog as a member, a browser, an unrelated browser and the owner, compares each listed and omitted operation with the route, and sends forged capabilities, an edited catalog, a foreign tenant and stale digests. Its evidence is advisory: it runs against a real Platform binary and Postgres under the developer's uid, not under a protected runner.
