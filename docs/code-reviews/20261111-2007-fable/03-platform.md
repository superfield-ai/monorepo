# Platform

Reviewed revision: `d7a479d2` (main, 11 November 2026). Scope: `platform/src`, `platform/tests`, `platform/contracts`, `platform/docs`. Nothing was built or run. Every claim below comes from reading source. Paths are relative to the repository root.

## Verdict

1. Identity, Git ingress, the ledger and recovery are proven by tests that run the real binary against a real Postgres. Every execution milestone (M5, M6, M7), payment, the model and Vamp rest on fixtures, mocks or test keys.
2. The claim protocol is tight. The surface around it is not small: about 110 HTTP routes, about 95 worker operations, 12 challenge contexts, and a second result path that lets a customer act as its own executor.
3. Tenant isolation held on every route I traced. I found no cross-tenant read or write.
4. The new defects sit in billing and lifecycle: one P1, six P2, ten P3. The P1 is a customer publishing the result of its own running task.
5. All eight findings of 2 November are fixed at this revision.

## Strategic goals grading

Grades: **proven** means an executing test drives the real binary. **unproven** means the code exists and the test fakes the component the requirement names. **stubbed** means a refusal or a fixture stands in. **absent** means no code. `T/` is `platform/tests/`.

Facts that apply to every row:

- Tests start `superfield-platform` against a digest-pinned `postgres:16` on loopback (`melt/crates/melt-runtime/src/testpg.rs:3`).
- No `#[ignore]` exists under `platform/`. No Platform row is in `ci/not-run-in-ci.tsv`.
- The payment provider is a mock in shipped code. It is the only implementation (`platform/src/payments.rs:156`, `platform/src/main.rs:317`).
- The model provider in tests is a fake on loopback (`T/common/acceptance/fake_provider.rs:54`).
- The task and deploy executor in tests is a fixture in the test process (`T/task_requests.rs:5`, `T/deploy_requests.rs:6`).
- "Deployed" means `melt deploy` on the developer node, bound to `127.0.0.1` (`T/common/deployed.rs:681`, `platform/docs/architecture.md:579`).
- flowd receipts in tests are signed by a key the test makes (`T/ci_runs.rs:123`).

### Requirements

| ID  | Grade                          | Test                                                       | What is faked or missing                                                                                        |
| --- | ------------------------------ | ---------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------- |
| P1  | proven                         | `T/git_roundtrip.sh`, `T/tenants.rs:117`                   | Loopback only.                                                                                                  |
| P2  | proven for records             | `T/service_requests.rs:585`                                | No service runs in that file.                                                                                   |
| P3  | proven for deterministic half  | `T/blueprint_audit.rs:653`                                 | The model half is asserted unsupported (`:594`).                                                                |
| P4  | unproven                       | `T/eula_training_provenance.rs:309`                        | Grant and withdrawal run. Grounded advice has no test.                                                          |
| P5  | unproven                       | `T/ci_runs.rs:733`                                         | The test plays protected flowd with its own key. Real receipts are checked by a unit test on two JSON fixtures. |
| P6  | unproven for limits            | `T/task_requests.rs:561`                                   | The fixture enforces the limits. No container ran (`platform/docs/architecture.md:381`).                        |
| P7  | unproven                       | `T/deploy_requests.rs:1001`                                | The application is a thread in the test (`architecture.md:455`).                                                |
| P8  | proven with a synthetic sender | `T/customer_telemetry.rs:430`                              | No deployed workload emitted (`architecture.md:353`).                                                           |
| P9  | unproven                       | `T/task_requests.rs:994`                                   | A real credentialed job is never activated (`architecture.md:387`).                                             |
| P10 | proven for Git and admission   | `T/git_audit.rs`, `T/git_quotas.rs:360`                    | Project and service audit rows are best effort. See the audit finding (PLAT-N-15).                              |
| P11 | proven                         | `T/pairing.rs:147`                                         | The browser is played in Rust.                                                                                  |
| P12 | proven with a test key         | `T/release.rs:157`, `T/claims.rs:219`                      | No release is published. The key is made by the test.                                                           |
| P13 | proven                         | `T/discovery.rs:85`                                        | None.                                                                                                           |
| P14 | proven for the server gate     | `T/surface_publication.rs:1015`, `T/stage5_surface.rs:368` | The Vamp harness does not run (`platform/docs/ui-scheme.md:102`).                                               |
| P15 | proven                         | `T/browser_scripts.rs`, `T/billing_access.rs:80`           | Real Chromium.                                                                                                  |
| P16 | proven for the ledger          | `T/prices.rs`, `T/usage_redelivery.rs`                     | No money moves. See the price finding (PLAT-N-3).                                                               |
| P17 | unproven as Sybil resistance   | `T/credit_eligibility.rs:140`                              | The rule is tested. The signals cost nothing to forge. See the Sybil finding (PLAT-N-7).                        |
| P18 | proven with a fake model       | `T/dave.rs:336`                                            | No real provider call. Retention deletion is absent (`platform/docs/onboarding.md`, "Conversation retention").  |
| P19 | proven with a mock             | `T/checkout.rs:70`                                         | The mock page says no money moves.                                                                              |
| P20 | proven                         | `T/key_loss_recovery.rs:610`                               | Real `ccsd`, `sf` and git.                                                                                      |
| P21 | proven                         | `T/agent_enrollment.rs:425`, `T/recovery_keys.rs:292`      | None.                                                                                                           |
| P22 | stubbed                        | `T/deploy_requests.rs:1639`, `T/org_vm_acceptance.rs:634`  | The refusal is proven. The tier does not exist.                                                                 |

### Milestones

| ID  | Grade                         | Test                                                              | What is faked or missing                                                                                         |
| --- | ----------------------------- | ----------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| M0  | proven                        | `T/git_roundtrip.sh`                                              | None. The exit says loopback.                                                                                    |
| M0B | not a code milestone          | none                                                              | A process milestone. No test in `platform/` can prove it.                                                        |
| M1  | proven, advisory              | `T/onboarding_acceptance.rs:57`                                   | Release key made by the test. No published release. `sf` does not check a release before it runs.                |
| M1B | proven on a mock              | `T/stage3_acceptance.rs:155`, `T/checkout.rs:70`                  | Mock payment. Fake model.                                                                                        |
| M2  | unproven against its exit     | `T/stage3_acceptance.rs:142`, `T/hosted_ingress_acceptance.rs:31` | The exit says "abuse/size tests on deployed infrastructure". The quota tests run on a local process only.        |
| M3  | proven for records            | `T/service_requests.rs`                                           | The exit says every result resolves to exact source. The caller-result finding (PLAT-N-1) breaks that for tasks. |
| M4  | proven for deterministic half | `T/blueprint_audit.rs:653`                                        | No deployed Platform runs audits (`architecture.md:309`). The model half is absent.                              |
| M5  | unproven                      | `T/ci_runs.rs:733`                                                | No flowd ran in a Platform test. The docs say "not proven yet" (`architecture.md:283`).                          |
| M6  | unproven                      | `T/task_requests.rs:561`                                          | No FastEnv ran.                                                                                                  |
| M7  | unproven for customer apps    | `T/stage5_hosting.rs:59`                                          | The test deploys Platform itself. Telemetry is driven in process.                                                |
| M8  | proven without Vamp           | `T/stage5_surface.rs`, `T/surface_publication.rs:1015`            | Alpine renderer. No Vamp run.                                                                                    |
| M9  | absent                        | `T/dave.rs:995`                                                   | The one real evaluation refuses the engine.                                                                      |

### Where "exit met" claims overreach

- **Stage 3.** `platform/docs/architecture.md:579` calls a `melt deploy` on the developer node "the deployed environment that the Stage 3 exit names". The edge binds loopback. The certificate authority is made by the run. No abuse or size case runs there.
- **Product acceptance.** `T/tasks_ci_product_acceptance.rs:381` sets `via_public_api: true` as a constant. It fills `observed_processes` from a table. The contract check then judges declared values, not observations. `T/hosting_ui_product_acceptance.rs:392` does the same.
- **CI.** A green CI result in every HTTP test is signed by the test. Verification of a real flowd receipt is a pure function over two fixture files (`platform/src/ci_runs.rs:642`).

## Protocol simplicity

### Counts

- **HTTP routes:** 104 in `platform/src/edge.rs:349-664`, plus the application and operator routes. About 110 in all.
- **Worker operations:** about 95 names in the dispatch at `platform/src/worker.rs:98-184`.
- **Open onboarding routes:** 16 (`platform/src/edge.rs:198-218`).
- **Challenge contexts:** 12. Claim, recovery-key claim, session, browser recovery, browser session, four recovery-key actions, agent enrollment, organization restore, device.
- **Challenge record tables:** 6 beside melt-auth's own table.
- **Round trips:** a first claim is two POSTs with two signatures. An enrollment or a restoration is three POSTs with two signatures. Neither can lose a round trip without losing a binding.

The claim core is close to minimal. Each proof binds the origin, the protocol, the address, the key and the purpose. Bindings are checked before signatures. Single use rests on one conditional update (`melt/crates/melt-auth/src/challenge.rs:217`).

### What can be deleted or merged without losing a guarantee

1. **The caller-as-executor path, seven routes.** `PUT` and `POST /v1/requests/:id/artifacts`, `POST .../publish`, `POST .../results`, `POST .../usage`, `POST .../execute`, `POST .../dispatch`. The dispatcher already owns status, artifacts, results and usage (`platform/src/dispatch.rs:690-811`). These routes are a second mechanism for the same state. Deleting them removes the P1 below.
2. **Three worker operations with no caller.** `usage.enqueue`, `ledger.totals` and `billing.admit` (`platform/src/worker.rs:105-106`). No edge handler names them. `payments::billable` is marked dead code (`platform/src/payments.rs:393-406`).
3. **Dead recovery-key branches.** `provision` and `revoke` are still parsed, stored and refused (`platform/src/claims.rs:687`, `:791-796`, `platform/src/seed.rs:137`). A challenge lives 120 seconds. The owner said there is no legacy. No such challenge can exist.
4. **Six route aliases.** `publish` and `results`. `artifacts/:digest` and `artifacts/by-digest/:digest`, which both answer 403 in every shipped build (`platform/src/requests.rs:845`). `projects/:id/repos` and `attach`. Two spellings each of service enable and disable. `eula/status` and `eula/rights`.
5. **Enrollment and restoration.** Four routes and four operations share one function with a purpose flag (`platform/src/claims.rs:1049`). The signed context already names the purpose. Two routes with a `purpose` field keep every binding.
6. **`GET /v1/recovery-keys/status`.** `GET /v1/me` answers the same two fields to an authenticated caller. The open route only adds an oracle. See the oracle finding (PLAT-N-12).
7. **Body tenant fields.** `tenant`, `tenant_id` and `owner` are accepted by shipped project routes, then compared with the real tenant (`platform/src/projects.rs:60-78`, `:292-307`). The edge also forwards `x-telemetry-tenant` headers (`platform/src/telemetry.rs:303`). They exist for the defeat build. Gate them behind the same feature.
8. **Two wire encodings.** About 25 operations use typed records with `deny_unknown_fields` (`platform/src/wire.rs`). The rest pass untyped `serde_json::Value`. Credit and checkout wrap the caller's raw body as a string inside a record (`platform/src/wire.rs:313-339`). One typed record per operation is enough.
9. **Artifact bytes as base64 inside JSON over QUIC** (`platform/src/requests.rs:715`). The Git path already streams bytes on the same link (`platform/src/worker.rs:609`). One streaming shape serves both.
10. **The no-database mode.** Pairing on disk and unregistered repositories (`platform/src/worker.rs:225-229`, `:524-527`) are a second implementation that serves only M0. Claims, tenants and billing all answer 503 in it.

### Over-specified against the code

- `platform/docs/prd.md:112` says services are enabled "with owner-authorized verification". The code takes any member session (`platform/src/projects.rs:180`, `:597-638`).
- `platform/docs/onboarding.md` section 2 asks for rate limits on the pairing address. None exists outside Git push. See the open-write finding (PLAT-N-6).
- Conversation retention is specified to the day. The window and the job are "separate work".
- The browser audience role is specified as organization-assigned. One role exists: `billing`.
- `platform/contracts/agent-discovery.example.json` describes URLs that the docs call not live.

## Security findings

Severity: **P1** breaks a guarantee on a live or next-step path. **P2** is narrower or behind a capability not yet on. **P3** is hygiene. **CONFIRMED** means I traced the whole path. **PLAUSIBLE** means a guard elsewhere was not ruled out.

### PLAT-N-1: A customer publishes the result of its own running task (P1, CONFIRMED)

**Evidence.** `POST /v1/requests/:id/publish` takes any member session (`platform/src/requests.rs:783-802`). The worker refuses only Blueprint audits and CI (`platform/src/requests.rs:2066-2068`). It then records the caller's status, logs and artifacts as the request's result (`:2109-2120`, `:2210-2221`). The dispatcher sees the ended request and closes its record as `request_ended_elsewhere` (`platform/src/dispatch.rs:409-424`). It sends the executor nothing. A later executor report is dropped (`platform/src/dispatch.rs:725-731`). Usage is recorded only inside that dropped branch (`:773-776`).

**Scenario.** A tenant files a task. The dispatcher submits it. The tenant posts `{"status":"failed","logs":""}` to `/publish`. The executor keeps running the job to its deadline. No usage row is written. No cancel reaches the executor, unlike a real cancel, which waits until no child or credential grant survives. The tenant may also post `succeeded` with its own artifacts. The record then shows the pinned `task-tool/1` beside content no executor produced.

**Broken guarantees.** P6 auditable cleanup. P16 one usage event per billable operation. The M3 exit, "every result resolves to exact source and policy versions".

**Remedy.** Refuse caller results for every kind, as CI and Blueprint already do. Then delete the seven caller-as-executor routes.

### PLAT-N-2: Recovery-key rotation is not atomic (P2, CONFIRMED)

**Evidence.** `complete_recovery_key_rotate` runs three statements through `Registry::with` (`platform/src/registry.rs:1004-1027`). `with` hands out a bare connection (`:179-185`). No `begin` exists in that function. The restoration beside it uses `c.transaction` (`:909`). The first statement's `for update` lock ends at once. The update that supersedes the old key commits before the insert of the new key runs.

**Scenario.** The owner rotates. The worker is killed, the connection drops, or the statement timeout fires after the update. The tenant now has no active recovery key. Enrollment, restoration and rotation all answer `recovery_not_provisioned`. Provisioning is refused for everyone (`platform/src/claims.rs:687`). Owner authority is gone for good.

**Docs.** `platform/docs/onboarding.md` says "in one transaction". It also says a tenant "always has exactly one active recovery key".

**Remedy.** Wrap the three statements in `c.transaction`, as `complete_restore` does.

### PLAT-N-3: Service requests run free when no price version is loaded (P2, CONFIRMED)

**Evidence.** Admission reads `max(version)` from `price_versions`. With no row it skips the payment gate and pins no price (`platform/src/requests.rs:1437-1446`, `:1498-1500`). Completion then records no usage, because the price version is null (`:1763-1771`). Dave fails closed in the same state with `503 dave_not_priced` (`platform/src/dave.rs:1378-1380`). A loaded version that lacks the service also fails closed (`platform/src/requests.rs:1460-1468`).

**Scenario.** An operator starts a new host and forgets `superfield-platform prices load`. Every audit, CI run, task and deployment is admitted with no `402` and no ledger row. P19 says every billable service answers `402`.

**Remedy.** Answer `503 service_not_priced` when no version exists.

### PLAT-N-4: A canceled request keeps its source snapshot forever (P2, CONFIRMED)

**Evidence.** Admission writes a new snapshot directory of up to 25 MiB and a pin ref for every new request (`platform/src/requests.rs:1523-1529`, `platform/src/snapshot_admit.rs:39`, `:129-151`). A snapshot gets an expiry only when a result is recorded (`platform/src/requests.rs:2210-2228`). The cleanup releases only rows with an expiry (`:2616-2626`). `platform/src/cancellation.rs` writes no `expires_at` and touches no snapshot. A cancel also frees the concurrency slot (`platform/src/requests.rs:1408-1421`). No route limits the submit rate.

**Scenario.** A tenant with one cent of balance or an open advance loops: submit a task with a fresh idempotency key, cancel it, repeat. A cancel is never billed. Each turn leaves 25 MiB on disk and one ref in the repository. Nothing ever removes them. The host disk fills for every tenant.

**Also.** A request that loses the idempotency race leaves an orphan snapshot directory with no row (`platform/src/requests.rs:1586-1588`).

**Remedy.** Set the expiry at cancel and at admission. Count snapshot bytes against a tenant cap before materializing.

### PLAT-N-5: Admission is a check, not a reservation (P2, CONFIRMED)

**Evidence.** `payments::admit` reads the balance and returns (`platform/src/payments.rs:371-381`). Dave calls it, then calls the provider, then records usage (`platform/src/dave.rs:1375`, `:1404`, `:1465`). Nothing holds a lock or a reservation between those steps. Dave has no per-tenant concurrency limit. The service-request limit is a count followed by an insert with no lock (`platform/src/requests.rs:1408-1429`).

**Scenario.** A tenant holds one cent. It sends 1,000 Dave messages at once, each with its own `Idempotency-Key`. All 1,000 pass admission. Platform pays the rented model for 1,000 replies. `platform/docs/billing.md` says "the request that crosses zero completes". The code lets every in-flight request cross.

**Remedy.** Take a per-tenant advisory lock around admission and a pending-usage row. Or cap in-flight billable work per tenant.

### PLAT-N-6: Open routes write rows with no rate limit and no purge (P2, CONFIRMED)

**Evidence.** Sixteen onboarding routes need no credential (`platform/src/edge.rs:198-218`). `POST /v1/pairings` inserts a row per key (`platform/src/registry.rs:219`). Each challenge route inserts into `auth_challenges` (`melt/crates/melt-auth/src/challenge.rs:168`) and into a record table (`platform/src/registry.rs:273`, `:463`, `:516`). The only limiter in the process is the push limiter (`platform/src/main.rs:361`, `:527`). `purge_expired` has no caller in `platform/` (`rg purge_expired` finds only melt-auth tests). `platform/src/registry.rs` deletes only from `repos`.

**Scenario.** An anonymous client loops key generation and `POST /v1/pairings`, then `POST /v1/claims/challenges` on its own addresses. Each call writes three or four rows. The shared Postgres grows without bound. Every tenant on the host shares that database.

**Remedy.** Rate-limit the open routes by peer address with melt-auth's limiter. Run `purge_expired` and prune the record tables on the worker's sweep.

### PLAT-N-7: The anti-Sybil signals cost nothing to forge (P2, PLAUSIBLE)

**Evidence.** The browser signal is a fresh P-256 key (`platform/src/credit.rs:198-222`). The device signal is any second fresh key that is not an agent key (`:225-285`). The harness signal is a reported name plus any 16-character string (`:295-323`). One tenant per signal is enforced (`:391-413`). Each new identity brings three new values.

**Scenario.** A script makes three keys and one random string per identity. Each identity passes the threshold and takes a $10 advance. `platform/docs/billing.md` lists two of the three weaknesses as open items. It still states that a second identity from the same device "is refused credit". That holds only for an honest client.

**What I did not check.** Whether any deployment plan pairs the advance with a real payment instrument first.

**Remedy.** Do not extend an advance until one signal carries a cost: a verified payment method, or a harness attestation.

### PLAT-N-8: A repository named `x.git` is checked as repository `x` (P3, CONFIRMED)

**Evidence.** Creation accepts any safe component, dots included (`platform/src/worker.rs:502`). The path check strips one `.git` suffix (`:1093`). The handler strips every one (`:640`, `:1038`). For `/git/<tenant>/x.git.git/...` the registry lookup, the named protected refs and the size room are read for `x`. Git serves `x.git.git`.

**Scenario.** A tenant holds `x` and `x.git`. Named protected refs set on `x.git` are never enforced. Its per-repository size cap is measured on `x`. Without `x`, the repository `x.git` answers 404 to every push and fetch. The effect stays inside one tenant.

**Remedy.** Refuse a name that ends in `.git` at creation. Use `strip_suffix` in both places.

### PLAT-N-9: Owner-key rules hold at the claim, not at rotation or enrollment (P3, CONFIRMED)

**Evidence.** The claim refuses a recovery key that is any agent's key (`platform/src/claims.rs:259`). A rotation target is checked only against the current recovery key (`:716`). An enrollment checks the owner key is active, then verifies two signatures, then inserts with no recheck (`:1091-1093`, `platform/src/registry.rs:831-847`). The restoration rechecks under a lock (`platform/src/registry.rs:909-921`).

**Scenario.** An owner rotates to a key an agent already holds. That agent now holds owner authority, which the code comment at `platform/src/claims.rs:736` says must never happen. Separately, an enrollment approved by the old key can commit in the moment after a rotation.

**Remedy.** Refuse a rotation target that any agent holds. Run the enrollment insert in a transaction that locks the tenant and rechecks the active key.

### PLAT-N-10: An incarnation of `..` leaves the request directory (P3, CONFIRMED)

**Evidence.** `valid_incarnation` allows any 1 to 64 characters of letters, digits, `.`, `_` and `-` (`platform/src/requests.rs:369-374`). The caller supplies it in `X-Incarnation` (`:699`). The file is written at `artifacts/<tenant>/<request>/<incarnation>/<name>` (`:1963-1970`).

**Scenario.** A caller uploads with incarnation `..` and a name equal to another of its own request IDs. A file now sits where that request's directory belongs. Later artifact writes for that request fail with `storage_failed`. The path cannot leave the tenant's directory, because no slash is allowed.

**Remedy.** Refuse `.` and `..`. This route goes away with the caller-result fix.

### PLAT-N-11: `session.submit` accepts every challenge type but one (P3, CONFIRMED)

**Evidence.** The handler refuses a claim challenge by lookup (`platform/src/claims.rs:549-552`). It then verifies any other challenge issued to the key. A recovery challenge signed by an agent key yields a session. Every other sink checks its own record table first (`:479`, `:615`, `:778`, `:1073`).

**Scenario.** None that escalates today. The signer of a recovery challenge already holds the agent key. The risk is the next challenge type issued to an agent key.

**Remedy.** Record session challenges in a table, or check the context prefix, as the other sinks do.

### PLAT-N-12: Open routes answer whether a key or a tenant exists (P3, CONFIRMED)

**Evidence.** `POST /v1/sessions/challenges` answers 404 or 201 by whether the key is an agent (`platform/src/claims.rs:521`). `POST /v1/recoveries/challenges` answers `404 agent` (`:582`). `POST /v1/claims/challenges` answers `invalid_recovery_public_key` for an agent's key (`:259`). `POST /v1/recovery-keys/challenges` answers `unknown_tenant` or `key_mismatch` (`:690`, `:698`). `GET /v1/recovery-keys/status` returns the active key's fingerprint for any tenant ID with no credential (`platform/src/edge.rs:211`, `platform/src/claims.rs:905`). The tenant ID is the owner segment of every Git URL.

**Scenario.** Anyone who has seen a clone URL learns the tenant's recovery-key fingerprint. Anyone can test whether a public key is enrolled.

**Remedy.** Put the status behind an agent session. Answer one refusal for unknown and mismatched keys.

### PLAT-N-13: The customer edge keeps client forwarding headers (P3, CONFIRMED)

**Evidence.** The edge copies every request header that is not hop-by-hop (`platform/src/live_traffic.rs:126-130`). It then adds its own `x-forwarded-host` and `x-forwarded-for` (`:132-135`). `http::request::Builder::header` appends. The client's values stay first.

**Scenario.** A client sends `X-Forwarded-For: 10.0.0.1`. A customer application that trusts the first value sees an internal address.

**Remedy.** Drop the incoming `x-forwarded-*` and `forwarded` headers before adding the edge's own.

### PLAT-N-14: Artifact upload buffers 32 MiB several times before any quota check (P3, CONFIRMED)

**Evidence.** The edge collects up to 32 MiB (`platform/src/requests.rs:708-714`). It base64-encodes the bytes and builds a JSON string (`:715-726`). The worker reads the body, parses it to a `Value`, and decodes it (`:1253-1259`, `:1857`). The 10 MiB artifact cap is checked after all of that (`:1903`). No limit bounds concurrent uploads.

**Scenario.** One tenant opens 50 uploads of 30 MiB. The edge and the worker each hold several copies of each body. Both processes serve every tenant.

**Remedy.** Cap the edge read at the artifact limit. Stream the bytes on the link as the Git path does.

### PLAT-N-15: Project and service audit rows are best effort (P3, CONFIRMED)

**Evidence.** Project create, repository attach and service enable commit first. The audit write follows with its error discarded (`platform/src/projects.rs:366-380`, `:571-585`, `:654-668`). Claim, rotation and enrollment audits discard errors the same way (`platform/src/claims.rs:426`, `:882`, `:1032`). Git push does the opposite: it refuses when the audit cannot be written (`platform/src/worker.rs:704-711`).

**Scenario.** The audit store is down. A service is enabled and a recovery key is rotated. Neither leaves an audit row. P10 asks for attributable audit events on these operations.

**Remedy.** Write the audit row in the same transaction, or refuse the change.

### PLAT-N-16: One database connection serves every identity and Git check (P3, CONFIRMED)

**Evidence.** `Registry` holds one connection behind a mutex (`platform/src/registry.rs:152-185`). Every Git request resolves its tenant and repository through it (`platform/src/worker.rs:365`, `:386`, `:663`). So does every claim, session and enrollment.

**Scenario.** One statement runs to its timeout. Every push, fetch and login on the host waits behind it.

**Remedy.** Use the pool the ledger already has.

### PLAT-N-17: The backup omits snapshots and artifacts, and nothing authenticates its manifest (P3, CONFIRMED)

**Evidence.** The backup holds one bundle per repository and a manifest of SHA-256 digests in the same directory (`platform/src/backup.rs:213-283`, `:356`). The bundles carry the `refs/superfield/snapshots/*` pin refs. The `snapshots/` and `artifacts/` directories are not copied. `platform/docs/architecture.md:207` names the database and the keys as out of scope. It does not name snapshots or artifacts.

**Scenario.** An operator restores the repositories and the database. Every queued or running request then fails with `snapshot_storage_missing` (`platform/src/requests.rs:2914`). Every artifact download answers 404. Separately, anyone who can write the backup directory can replace a bundle and its digest together.

**Remedy.** State the gap in the scope paragraph, or copy both directories. Sign the manifest with a key outside the backup.

### Checked and found sound

- **Tenant resolution.** Every worker operation I read takes the tenant from the agent row, never from the body or the path (`platform/src/worker.rs:354-369`, `platform/src/dave.rs:1070`).
- **Token kinds.** A browser cookie presented as a bearer reaches no agent route. Its subject fails `valid_component` and it holds no `agent:self` scope (`platform/src/edge.rs:299-310`, `platform/src/dave.rs:875-883`).
- **Bootstrap token.** Compared in constant time. It mints no `agent:self` (`platform/src/edge.rs:120-123`, `:74-79`).
- **Git path input.** One owner, one repository, three endpoints, no dot segments (`platform/src/worker.rs:1078-1105`). CGI headers are filtered to four names (`:1115-1131`).
- **Settlement.** Signature, low S, amount, currency and a unique settlement key are all checked (`platform/src/payments.rs:231-263`, `:617-665`).
- **Defeat hooks.** Compiled out without the feature. The feature refuses a release profile (`platform/src/defeat.rs:13-16`, `:84-88`).
- **Dave's provider client.** Redirects are off (`platform/src/dave.rs:394-396`).
- **Snapshot file serving.** Dot segments are refused. Snapshots hold no symlinks (`platform/src/requests.rs:2800-2803`, `platform/src/snapshot_admit.rs:245`).

## Status of the 2 November findings

| Finding                                      | Status at `d7a479d2` | Evidence                                                                                                                                            |
| -------------------------------------------- | -------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| The plaintext proxy finding (PLAT-01)        | Fixed                | TLS is chosen by scheme (`ccsd/crates/core/src/proxy.rs:796`, commit `5fb63ef8`).                                                                   |
| The snapshot buffering finding (PLAT-02)     | Fixed                | A preflight sums `ls-tree -l` sizes before any blob is read (`platform/src/snapshot_admit.rs:200-285`). Blobs stream with a running bound (`:396`). |
| The single-read proxy finding (PLAT-03)      | Fixed                | A bounded `httparse` head reader (`ccsd/crates/core/src/proxy.rs:294-301`).                                                                         |
| The lost file mode finding (PLAT-04)         | Fixed                | The executable bit is kept (`platform/src/snapshot_admit.rs:425`). Symlinks are refused (`:245`).                                                   |
| The early capacity release finding (PLAT-05) | Fixed                | Release waits for `Ok(true)` and an empty cgroup (`crates/fastenv/src/recovery.rs:138-142`). I did not reread the four call sites.                  |
| The span key finding (PLAT-06)               | Fixed                | The conflict target includes the tenant (`anomaly/crates/anomaly/src/store.rs:597`).                                                                |
| The severity text finding (PLAT-07)          | Fixed                | `severity_text` is scrubbed (`anomaly/crates/anomaly/src/scrub.rs:603`).                                                                            |
| The named-action finding (PROD-01)           | Fixed                | `execute_action` requires `is_action_granted` (`melt/crates/melt-ui/src/action.rs:93`). Platform's wrapper is gone from `surfaces.rs`.              |

The plan records all five remediation features as merged.

## What I did not check

- **Nothing was executed.** No build, no test, no reproduction. Every finding is a source trace.
- **The goals tables** come from a delegated read of the tests. I spot-checked two of its claims: the constant `via_public_api` (`T/tasks_ci_product_acceptance.rs:381`) and the Stage 3 wording (`architecture.md:579`). I did not open every cited test.
- **Not read:** `surfaces.rs`, `deploy_executor.rs` beyond domain and volume claims, `task_executor.rs`, `eula.rs` worker side, `reviewed_dataset.rs`, `engine_promotion.rs`, `blueprint.rs` executor, `cancellation.rs` beyond a search for expiry writes, `release.rs`, `moves.rs`, `seed.rs` beyond two tables, and `src/bin/sf/`.
- **Read in part:** `git_audit.rs` (call sites only), `ci_runs.rs` (the caller refusal only), `telemetry.rs` (ingest authentication only), `api_catalog.rs` (caller identification only).
- **Not verified:** unique constraints I assumed on `agents.public_key` and `advances.tenant_id` beyond one line of the seed. melt-http's own request limits and timeouts. melt-quic's peer name check on the worker link. Whether `http::request::Builder::header` behaviour differs in the vendored version.
- **Not assessed:** cryptographic internals of melt-auth, the browser scripts, and the `sf` CLI's checks before it signs.
