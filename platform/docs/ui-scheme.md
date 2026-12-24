# Agent-generated company interfaces

**Status:** integration contract, with the catalog and surface publication live. Platform serves the versioned, principal-scoped catalog described in [The implemented catalog](#the-implemented-catalog) (`src/api_catalog.rs`). It stores tenant-scoped surface versions, executes preview checks, publishes and revokes them on the owner's proof, and serves them to members and browsers, as [The implemented surfaces](#the-implemented-surfaces) describes (`src/surfaces.rs`). It does not host the Vamp harness, which is Studio's TypeScript. The tables below distinguish existing Studio protocol vocabulary from proposed Platform API operations.

## Ownership and publication

The local agent asks what the company's people need to see and operate. It receives a **versioned, principal-scoped catalog** from `GET /v1/catalog`: entity schemas, readable data bindings, named actions, role policy, allowed Chord components, and supported surface classes. It emits a Chord **domain spec** as data, not browser code. Platform validates it against the pinned Chord schema and capability registry, renders a preview, runs Vamp checks and an executed human journey, then publishes a versioned surface after the authorized actor approves publication.

The authoritative server remains the action boundary. A spec may reference a capability only when the agent's role and the company's policy permit it; editing the spec cannot widen those grants. Generated UI cannot contain arbitrary HTML, JavaScript, expressions, or direct secret values. A company can have distinct surfaces for operators, finance, developers, and executives. The same domain model can provide desktop and mobile layouts.

**Fixed forge pages first.** Owner decision, 22 December 2026: the forge prototype's pages are fixed pages built into Platform, and the end state is generated surfaces. Each page is drawn from a page model, `melt_ui::read_only_page`, that names the catalog operation behind every entity, so a generated surface can replace it. The pages hold no action, because a person reads and an agent acts. When the forge is on, the browser catalog of a project reader lists the forge's reads and no command. It is on the prototype branch only, compile only and untested. With the forge off, the browser catalog still holds no project data.

## Existing Studio vocabulary

The [Chord contract](https://github.com/superfield-ai/studio/tree/main/chord) currently defines `runtimeVersion: "1"`, entities, views, actions, roles, and desktop/mobile surfaces. Its bounded components include `container`, `stack`, `grid`, `text`, `heading`, `badge`, `key-value`, `list`, `data-table`, `form`, `field`, `markdown-editor`, `markdown-preview`, `outline`, `tree`, `timeline`, `chart`, `action`, and `placeholder`. The [capability registry](https://github.com/superfield-ai/studio/blob/main/chord/capabilities.json) names `entity.save`, `view.navigate`, `studio.steer`, and `studio.publish`; it describes required authority but grants none. Platform must pin a Chord release and negotiate extensions instead of treating these current names as a permanent list.

The [Vamp harness](https://github.com/superfield-ai/studio/tree/main/vamp) checks schema validity, resolved bindings, known components and actions, and browser console errors before quality ranking. Platform publication additionally needs executed role/action journeys and accessibility evidence for the requested surface.

[Wham](https://github.com/superfield-ai/wham) is a Rust/WebAssembly canvas forms library with its own widget and accessibility model. It is a possible renderer or component source for specialized forms; it is not the Chord wire contract. A Wham-backed surface must still obey Platform action authority and pass equivalent executed checks.

The demo renderer is plain HTML with Alpine.js, not Wham (owner, restated 2 November 2026). Platform's generated-surface acceptance (`platform/tests/stage5_surface.rs`) scopes the Chord surface to each role with Melt's UI service. It then draws that surface through the Alpine client of the Melt reference web app (`melt/examples/web-reference`) in a real headless Chromium, at a mobile and a desktop width, and checks the accessible labels, the touch targets, and the controls each role is shown. Platform no longer depends on Wham crates. The Wham path stays in `melt/examples/wham-demo` as research.

## Proposed Platform API catalog

These operation names describe the intended agent-visible catalog. The catalog route, the surface routes and the operations that [the implemented catalog](#the-implemented-catalog) lists are served. The others are **not implemented** in the current Git development server. Every operation requires a scoped principal, schema validation, idempotency for writes, tenant binding, and an auditable result.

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
| UI surfaces | `GET /v1/catalog` and `/v1/surfaces` (live, see [the implemented surfaces](#the-implemented-surfaces)) | create spec version, preview, publish, revoke (live) |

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

**One catalog is for one tenant and one audience.** The tenant comes from the credential and the database, never from a query, header or body. A request that names another tenant gets the caller's own catalog. A member's catalog lists the tenant's projects with their repositories and enabled services. It lists an operation only when the real route would reach its own work. The gate for each operation is recorded in its entry (`requires_scope`, `requires_service`, `authority`). A service operation (`audits.submit`, `ci.submit`, `tasks.submit`, `deployments.submit`) appears only when a project of the tenant has that service enabled on at least one attached repository, which is what request admission checks. Dave's operations appear only when a model provider is configured. A browser's catalog holds the billing page and checkout. The owner's holds recovery-key rotation and agent enrollment. A member reads the recovery-key status from `GET /v1/me`: no open route serves it. An operation another audience alone could use is absent, not marked denied.

**Pinned Chord vocabulary.** The `chord` section comes from `melt-ui`'s embedded `runtimeVersion` 1 contract after its digest pin verifies. It carries the runtime and registry versions, the schema and capability digests, the component names, the surface classes, and every capability token with `privileged` and `offered`. Only `view.navigate` is offered, because Platform has no entity store or studio tooling behind `entity.save`, `studio.steer` or `studio.publish` yet. If the pin does not verify, the route answers `500 chord_pin_unverified`.

**Versioned, and fail closed.** `catalog_version` is the shape of the document. `policy_digest` is the SHA-256 of the rest of it, so any change of project, service, scope, role, contract or operation set changes it. `POST /v1/catalog/check` takes `{"catalog_version", "policy_digest", "chord": {"runtime_version", "registry_version"}, "capabilities": [..], "operations": [..]}` and answers `200` only when every version matches and every reference is held. A different catalog version (`catalog_version_drift`), Chord version (`chord_version_drift`) or policy digest (`policy_drift`) answers `409`. A capability the pinned registry does not name (`unknown_capability`), one it names and Platform does not offer (`capability_not_offered`), or an operation absent from this caller's catalog (`operation_not_in_catalog`) answers `422` with the first offender in `detail`. A body with an unknown field or a missing version answers `400`. `platform-surface-publication` binds a spec to a catalog through this check. It still verifies the spec itself.

**Never listed.** The first claim comes before any credential, so no catalog lists it. The discovery document describes it under `claim.recovery_key`: the claim proves the agent key and a fresh recovery key together, and creates the tenant with that key active ([Recovery-key protocol and provisioning](onboarding.md#organization-recovery-and-ownership)). No catalog lists a way to provision or revoke a recovery key, or a session renewal that makes a tenant, because none exists. The owner's catalog offers rotation as the only key change.

**Not listed yet.** Dataset and model operations (tenant-scoped since `platform-dataset-admit-tenant-scope`, not yet in the table), EULA acceptance and withdrawal, request artifact and snapshot transfer, usage posting, and anything only the executor calls. Absence is safe. A later feature adds an operation by adding a row to the table in `src/api_catalog.rs`.

**Evidence.** `tests/authorized_api_catalog.rs` reads the catalog as a member, a browser, an unrelated browser and the owner, compares each listed and omitted operation with the route, and sends forged capabilities, an edited catalog, a foreign tenant and stale digests. Its evidence is advisory: it runs against a real Platform binary and Postgres under the developer's uid, not under a protected runner.

## The implemented surfaces

`platform-surface-publication`. A surface is a Chord domain spec stored as data. Platform renders a fixed set of components, escapes every string, and serves two scripts of its own. Nothing a spec says is run.

**Routes.** None needs a bearer at the auth layer. Each route identifies its caller itself and refuses what it cannot identify.

| Route | Credential | Does |
|---|---|---|
| `POST /v1/surfaces` with `{"spec", "catalog", "audience"?}` | A claimed agent's session bearer (`member`) | Stores a version, or returns the one already stored. |
| `GET /v1/surfaces`, `GET /v1/surfaces/:digest` | `member` | Lists the tenant's versions. Reads one with its spec, state, publication and latest evidence. |
| `GET /v1/surfaces/catalogs/browser` | `member` | The tenant's browser catalog, to author a browser surface against. |
| `POST /v1/surfaces/:digest/preview` | `member` | Executes the server checks, records them, and issues one browser proof URL per role and class. |
| `GET /v1/surfaces/:digest/preview?token=`, `POST .../preview/action`, `POST .../preview/report` | A proof token | The preview page, its action round trips, and its report. |
| `POST /v1/surfaces/:digest/publish` with `{"proof", "role"}`, `POST .../revoke` with `{"proof"}` | The owner's proof of possession | Publishes the version bound to a spec role, or revokes it. |
| `GET /v1/surfaces/:digest/page?class=desktop\|mobile`, `POST /v1/surfaces/:digest/actions/:name` | A `member` bearer, or a browser's session cookie | Serves the published page, or runs one action. |

**Versions are immutable and belong to one tenant.** The digest is the SHA-256 of the canonical spec, the catalog operations it binds and its audience. The same bytes in two tenants are two rows. A digest another tenant holds is `404 surface_not_found`. A database trigger refuses every update and delete of a version or of its evidence. A stored row is addressed by its digest, and a row that no longer hashes to it is not served.

**A version is catalog-bound.** Creating one runs `POST /v1/catalog/check` over the capabilities the spec actually names, so a declaration can add a reference and never hide one. An unknown capability, a capability Platform does not offer (today only `view.navigate`), a stale policy digest or Chord version, and an operation the audience's catalog lacks are refused. Every entity and field must be one the audience's catalog describes. `audience` is `member` (default) or `browser`. A surface for browsers is written against the browser catalog, which holds no project data.

**Executable content is refused.** A string with markup, a script or data scheme, a template expression, a control character or a backtick is `422 executable_content`. Any key or component outside the pinned contract is `422 spec_invalid`. A component the contract names and Platform cannot render (`form`, `chart`, `tree` and the rest) is `422 component_not_supported`. An unresolved binding, an unknown action, or a control with no label is `422 binding_unresolved`. A spec over 64 KB is `413`. A tenant holds at most 200 versions.

**The server executes these checks, and records each as evidence.** The order is Vamp's: schema, vocabulary, bindings (`vamp`). Then every role is run against every declared action through the server's authority and compared with the spec's grants (`role_journey`). Then each role and class is rendered, and the rendered model is checked for accessible control names, table headers and a surface that holds something the role may see (`accessibility`, `responsive`). The authority is checked by name and by capability: the pinned library checks the capability alone, so a role holding one action could run a sibling that shares its capability. Platform requires both.

**A real browser draws every role at its width.** A preview issues one single-use URL per role and class. The page carries a probe, Platform's own script, that clicks every control (each click is a server round trip that authorizes again under the token's role), tries every declared action the role lacks, measures its controls and reports. Platform compares the report with what it rendered and with the action calls it served for that token: controls and names, table headers, target size of at least 24 px, no sideways scroll, no script error, a viewport of at most 600 px for mobile and at least 900 px for desktop, and a refusal for each action the role lacks. A mismatch is recorded as a failed proof and spends the token. The report is the publisher's browser speaking. It is not an attestation by a protected runner, so the evidence is advisory.

**Only the owner publishes or revokes.** The proof is the recovery key's `prove` challenge, as the owner catalog read uses. The challenge is single use and the key must still be the tenant's active key. The gate then executes the server checks again, requires a current passing browser proof for the bound role at both widths whose render still matches, and rechecks the audience's catalog. A version binds its audience to one spec role. A failed gate publishes nothing and is audited with its failures. Revocation is final for that version. A new version is needed to publish again.

**Every serve and every action decides again.** A page or an action needs a published version, the caller's audience to be the version's audience, the caller's own catalog to still hold the version's references (`409 catalog_grant_stale` otherwise, and the surface returns with the grant), and a passing browser proof of the render. The role is the binding's. A tenant, role or audience in a path, query, header or body is never read. A revoked version is `410 surface_revoked`. The page's content security policy admits only Platform's script, by hash, and only requests to its own origin.

**Rows.** A table shows rows only for entities Platform holds data for. Today that is the tenant's `Project` rows for members. Another entity draws its header and an empty body.

**Audit.** `surface.create`, `surface.preview`, `surface.browser_proof`, `surface.publish`, `surface.revoke`, `surface.action` and a refused `surface.serve` write rows. A refused owner proof writes `surface.owner_proof`. No key material or signature is written.

**The ticket page.** Owner decision 20 of the forge prototype plan (23 December 2026): a request for `studio.publish` and `studio.steer` to show a ticket's fields is met by a fifth fixed page, `/projects/<project>/tickets/<ticket>`, drawn from the page model `forge::pages::TICKET`. The two operations stay unsupported, and the refusal `capability_not_offered` says so with what to call instead. Compile only, untested.

**Agent pages and the board.** Owner decision 22 of the forge prototype plan (23 December 2026): "include the ability for the agent to style the pages and extend components for the human to view and follow along." On the forge prototype branch, run on the development host's demo with no test, an agent sets one page document per project with the forge's `pages` operations. Everything in this paragraph but the quoted words is deduced, not decided by the owner. The document holds three style tokens with fixed words, and one Chord `runtimeVersion` 1 spec of eight read-only components. `forge::views::check` runs the rules of "The bounded Chord contract" on it, with the same string rule (`surface_text::executable_content`), and `melt_ui::read_only_page::ReadOnlyBoard` refuses every action, capability, session, view and control. It is not a published surface of this document. It holds no action, so it takes no browser proof and no owner proof, and `studio.publish` stays unoffered. That departs from "Only the owner publishes or revokes" above: an agent session of the project's tenant with the scope `git:write` publishes. The reason and the open question for the owner are in decision 22 of `docs/prototypes/forge-prototype-plan.md`. The Vamp, accessibility and two-width checks of this document were not run for a board. Off unless the forge's file has a `pages` block.

**Not here.** The Studio Vamp harness (TypeScript) does not run, so its judge and ranking stages are absent. Wham is not a renderer of these pages, and it is not the demo renderer. Entity writes, `studio.steer` and `studio.publish` stay unoffered. A browser audience is the paired browser that holds the `billing` role. No finer role exists yet.

**Evidence.** `tests/surface_publication.rs` runs the real binary against Postgres and drives a real headless Chromium. It authors, previews, publishes, operates and revokes desktop and mobile surfaces as a member, the owner and a paired browser, with a second tenant and unauthenticated callers beside them. It restarts Platform and reads the versions and evidence back. Its defeat runs publish with schema validation alone, publish after the server checks alone, send a forged browser report, and force an action the role lacks. `src/surfaces.rs` has the unit defeat run of the role gate against an executor that skips authorization. The evidence is advisory: it runs under the developer's uid, not under a protected runner.
