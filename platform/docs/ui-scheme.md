# Agent-generated company interfaces

**Status:** integration contract. Platform does not yet host Chord or Vamp. The catalog below distinguishes existing Studio protocol vocabulary from proposed Platform API operations.

## Ownership and publication

The local agent asks what the company's people need to see and operate. It receives a **versioned, principal-scoped catalog** from `GET /v1/catalog`: entity schemas, readable data bindings, named actions, role policy, allowed Chord components, and supported surface classes. It emits a Chord **domain spec** as data, not browser code. Platform validates it against the pinned Chord schema and capability registry, renders a preview, runs Vamp checks and an executed human journey, then publishes a versioned surface after the authorized actor approves publication.

The authoritative server remains the action boundary. A spec may reference a capability only when the agent's role and the company's policy permit it; editing the spec cannot widen those grants. Generated UI cannot contain arbitrary HTML, JavaScript, expressions, or direct secret values. A company can have distinct surfaces for operators, finance, developers, and executives. The same domain model can provide desktop and mobile layouts.

## Existing Studio vocabulary

The [Chord contract](https://github.com/superfield-ai/studio/tree/main/chord) currently defines `runtimeVersion: "1"`, entities, views, actions, roles, and desktop/mobile surfaces. Its bounded components include `container`, `stack`, `grid`, `text`, `heading`, `badge`, `key-value`, `list`, `data-table`, `form`, `field`, `markdown-editor`, `markdown-preview`, `outline`, `tree`, `timeline`, `chart`, `action`, and `placeholder`. The [capability registry](https://github.com/superfield-ai/studio/blob/main/chord/capabilities.json) names `entity.save`, `view.navigate`, `surface.promote`, `studio.steer`, and `studio.publish`; it describes required authority but grants none. Platform must pin a Chord release and negotiate extensions instead of treating these current names as a permanent list.

The [Vamp harness](https://github.com/superfield-ai/studio/tree/main/vamp) checks schema validity, resolved bindings, known components and actions, and browser console errors before quality ranking. Platform publication additionally needs executed role/action journeys and accessibility evidence for the requested surface.

[Wham](https://github.com/superfield-ai/wham) is a Rust/WebAssembly canvas forms library with its own widget and accessibility model. It is a possible renderer or component source for specialized forms; it is not the Chord wire contract. A Wham-backed surface must still obey Platform action authority and pass equivalent executed checks.

## Proposed Platform API catalog

These operation names describe the intended agent-visible catalog. The catalog itself, `GET /v1/catalog`, is **not implemented**: the discovery document names its path, and no route serves it. Of the operations below, the development server today serves `GET /v1/me`; `GET`/`POST /v1/projects` and `GET /v1/projects/{id}`; `POST /v1/conversations`, `GET /v1/conversations/{id}`, and `POST /v1/conversations/{id}/messages`; `POST /v1/audits`, `/v1/ci/runs`, `/v1/tasks`, and `/v1/deployments` with `GET /v1/requests/{id}` and `POST /v1/requests/{id}/cancel` in place of the per-kind reads; `GET /v1/billing/ledger`; and the EULA routes. Nothing else in the table exists, and no surface, telemetry, database, or app route exists (`src/edge.rs`, `router`). Every operation requires a scoped principal, schema validation, idempotency for writes, tenant binding, and an auditable result.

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
