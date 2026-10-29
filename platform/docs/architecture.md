# Platform architecture

## Ownership

`platform` owns agent onboarding, Dave (the Superfield agent and his skills), hosted identity, tenants, projects, Git ingress, service requests, public APIs, generated surface publication, and billing/quotas. Each downstream system retains its own authority: `forgectl` for work plans and gates, `flowd` for protected effects and evidence, FastEnv for execution isolation, CCSD for agent keys and secrets, Blueprint for audit rules, Melt for first-class application packaging, and Chord/Vamp for the generated UI contract and its evaluation.

Platform's target implementation is a Melt application. Reusable application behavior is added to Melt as features in the monorepo plan; lower-level Superfield capabilities are changed in their owning repositories and integrated through Melt. The [engineering strategy](../../docs/engineering-strategy.md) defines this development loop and the transition from the current prototype.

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

Dave sits beside the control plane. He reaches a third-party model provider through an OpenAI-compatible API and files requests only through the operations behind Platform's public API, as the customer and under the customer's grants. No repository content or secret crosses to the provider. The edge checks the caller and screens each message. The worker holds the conversations, admits and bills each reply, and calls the provider. The provider client is Platform's own thin layer over `ureq` and `serde_json`. Platform links no vendor SDK, because a vendor SDK changes on the vendor's strategy ("Buy versus build" step 4 in the [engineering strategy](../../docs/engineering-strategy.md)). [Onboarding](onboarding.md#3-dave) section 3 has the rules. The Superfield Git remote is the first service every customer uses, because every later service reads source from it.

The local server in `src/main.rs` implements only a small portion of the Git ingress box. It serves TLS on a network address, or plain HTTP on loopback, under the [edge listener rules](#edge-listener-and-tls) below. It delegates Git smart HTTP to the installed `git-http-backend`. With a database, a claimed agent reaches only its own tenant's repositories, under the [tenant policy](#tenants-and-git-ingress) below. A process-wide bootstrap token still mints development tokens for the development space. With a database, every push and fetch is recorded under the [Git audit policy](#git-audit-records) below. The [Git quotas](#git-quotas) cap repository size and push rate. The worker enforces [protected refs](#protected-refs).

The browser URL is derived from a persistent browser installation public key, not from ambient device attributes. The URL is a short-lived pairing rendezvous. The CLI signs a fresh claim challenge with a CCSD-held agent key; subsequent authorization uses the enrolled principal and scoped sessions, not the route hash. See [onboarding](onboarding.md) for recovery and one-time claim semantics.
After claim, the browser must also prove possession of its installation key and receive an audience role before Platform serves a company surface or data.

## Durable identifiers and authority

- `tenant_id` owns one or more `project_id` values.
- `agent_id` binds a verified public key to a tenant and grants; a browser installation key identifies a pairing address only.
- A project contains `repo_id` values. Every source-driven request carries `repo_id`, immutable commit SHA, and requestor identity.
- A `run_id` identifies a single audit, CI run, or task. It pins the tool version, policy version, input digest, and output artifact manifest.
- A `deployment_id` points at an immutable build artifact digest and the runtime configuration digest; promotion changes a route pointer only after health checks.
- Git ref updates are treated as untrusted events until the identity, authorization, and source SHA are recorded. A mirror never gets to claim the protected merge gate's authority.

### Protected refs

Version 1, decided 11 October 2026 from the canon. The owner may widen it.

1. **Lifting a protection is a role on the paired browser.** It follows the pattern of "Browser roles" in [onboarding](onboarding.md#browser-roles). The browser whose key registered the agent's pairing address holds the role for that agent's tenant. Recovery moves the role with the address.
2. **It is never an agent scope.** An agent session never carries a scope that lifts a protection. A push never lifts one. Reason: an agent asserting a role is the failure that "Browser roles" already refuses.
3. **Every lift is audited.** The audit entry names the tenant, the repository, the ref, the browser key, and the commit SHA before and after. A lift that cannot be audited is refused.

The code that enforces this is separate work.

### Tenants and Git ingress

This is Platform policy, decided for the `platform-tenant-git-ingress` and `platform-projects-service-enablement` features. Projects provide tenant-scoped identity between tenants and repositories, while preserving Git URLs.

1. **The first claim creates the tenant.** The statement that binds a pairing address to a new agent also creates one new tenant and places the agent in it. The tenant ID is a random UUID. Owner decision, 28 October 2026: the recovery key is bound at the first claim, in the same step that creates the tenant, so a tenant is never without one. The same statement records the tenant's active recovery key, whose possession the claim proves, and a claim without that proof creates nothing. No route provisions a recovery key later. Owner decision, 28 October 2026: "We are not in production; there's no legacy to migrate." So no tenant without an active recovery key exists, and there is no migration path for one. Owner decision, 28 October 2026: revocation is removed, and the owner changes the key only by rotation, so a tenant always has exactly one active recovery key. The protocol is in [Recovery-key protocol and provisioning](onboarding.md#organization-recovery-and-ownership). Owner decision, 26 October 2026: adding another agent requires authorization from the person holding the organization's recovery keys, its owner. An additional agent joins an existing tenant through enrollment: the owner's recovery key approves the new agent's exact key, and the new agent proves possession of it. Every agent is a `member` with recorded grants and no recovery authority. The protocol is in [Organization recovery and ownership](onboarding.md#organization-recovery-and-ownership). After every agent key is lost, the recovery key approves one replacement agent, which keeps the tenant and everything in it while every earlier agent is retired: [Recovery after losing every agent key](onboarding.md#recovery-after-losing-every-agent-key).
2. **Recovery keeps the tenant.** A recovery moves the agent's pairing address only. The agent keeps its ID, its key, its tenant, and so every repository in that tenant.
3. **No tenant is made outside a claim.** Owner decision, 28 October 2026: a session renewal never creates a tenant, because a tenant without a recovery key must not exist. An agent with no tenant is refused a session with `403 agent_has_no_tenant`, and `sf` tells it to make a fresh first claim (`sf pair <pairing-url> --recovery-key <PATH>`) with a new state file. No route makes such an agent: a claim and an enrollment both place the agent in a tenant in the statement that creates it. Platform is not in production, so no agent from before tenants existed remains to migrate.
4. **A repository belongs to one tenant.** Its Git URL is `/git/<tenant_id>/<name>.git`. The owner path component is the tenant ID, in its lowercase canonical form. The name is unique within the tenant.
5. **The tenant comes from the principal, never from the path.** An agent session carries `agent:self`, `repo:create`, `git:read`, and `git:write`. The scopes name what the agent may do. The tenant is looked up from the agent ID on every request, so a change to the agent takes effect at once. `POST /v1/repos` may omit `owner`; the server then supplies the caller's tenant. An `owner` that is not the caller's tenant ID is refused.
6. **The Git worker is the authority.** The edge passes the verified principal to the worker with every `repo.create` and `git.backend` call. The worker resolves the principal's tenant and checks the owner component itself. The edge checks only the scope.
7. **A refusal reveals nothing.** A request for a repository outside the caller's tenant answers `404 not found`, byte for byte the same answer as a repository that does not exist. A create under another tenant's ID answers `404` too, before any lookup.
8. **The development space.** A token minted with the bootstrap token (`POST /v1/tokens`) has no tenant. It reaches only repositories that have no tenant, whose owner is any safe name that is not shaped like a UUID. UUID-shaped owners are reserved for tenants. An agent session never reaches the development space, and a development token never reaches a tenant. Repositories created through the bootstrap path before tenants existed stay in the development space. `tests/git_roundtrip.sh` runs entirely there. Without a database there are no tenants, so only the development space exists.
9. **A token lives its whole lifetime.** Expiry is counted in whole seconds, and the edge checks it against the clock rounded down. The edge rounds the issue time of every token it signs up to the next whole second, so a token lives at least its `ttl_secs` and at most one second more. Rounding the issue time down let a 1-second token minted late in a second live only milliseconds (the `platform-auth-expired-token-test-race` feature). The issue time is then under a second ahead of the clock, inside melt-auth's 30-second skew allowance.

### Projects and service enablement

This is Platform policy, decided for the `platform-projects-service-enablement` feature.

1. **Tenant-scoped project identity.** A project belongs to one tenant. `POST /v1/projects` creates a project with `{"name": "..."}` and returns its `project_id`. Name is unique per tenant. `GET /v1/projects` lists the tenant's projects, and `GET /v1/projects/:id` inspects a project, its attached repositories, and its service status. Cross-tenant queries answer 404.
2. **Repository association.** Repositories in a tenant attach to a project via `POST /v1/projects/:id/repos` or `POST /v1/projects/:id/attach` with `{"repository": "<name>"}`. Attaching across tenants answers 404.
3. **Preservation of Git ingress.** Old Git URLs (`/git/<tenant_id>/<name>.git`) and source identity are preserved: the repository owner component remains the canonical tenant ID, and repository files remain in `<data_dir>/repos/<tenant_id>/<name>.git`.
4. **Service enablement.** Services (`audit`, `ci`, `task`, `app`) are disabled by default. An authorized tenant caller enables a service via `POST /v1/projects/:id/enable` (or `POST /v1/projects/:id/services/:service/enable`) and disables it via `POST /v1/projects/:id/disable`.
5. **Early refusal before expensive work.** When filing service requests (`POST /v1/audits`, `/v1/ci/runs`, `/v1/tasks`, `/v1/deployments`), Platform verifies tenant repository ownership and service enablement before inspecting commits, touching Git processes, or queuing work. Requests for disabled services answer `403 service_disabled`, and foreign tenant requests answer 404. Body-supplied tenants are never trusted over authenticated credentials.
6. **Owner-authorized changes and attributable audit.** All project lifecycle and service enablement mutations require verified caller credentials for that tenant and produce append-only audit entries in `audit_log` (`project.create`, `project.attach_repo`, `project.enable_service`, `project.disable_service`) identifying the actor, project, action, and attributes.
7. **Convergence of existing repositories.** Pre-existing unassociated repositories converge into default projects via background data move `005_repos_by_project` under the master-seed/data-move policy, running idempotently and without modifying Git URLs.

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

### Edge listener and TLS

This is Platform policy, decided for the `platform-git-tls-edge` feature. One listener serves the API edge and Git ingress together. Platform writes no TLS. melt-http serves it through rustls.

| Setting | Meaning |
|---|---|
| `PLATFORM_BIND` | The address and port to listen on. The default is `127.0.0.1:8080`. Port `0` lets the kernel pick a port. |
| `PLATFORM_TLS_CERT` | A PEM file. It holds the server certificate first, then any intermediate certificates. |
| `PLATFORM_TLS_KEY` | A PEM file. It holds the private key for that certificate. |
| `PLATFORM_PUBLIC_ORIGIN` | The origin that pairing URLs use. The default is the scheme plus the bound address. |

1. **TLS comes from configuration.** Set both TLS paths to serve TLS. Setting only one is refused at startup. A key file that other users can read is refused, as `signing.key` is. A bad certificate or key is refused before the server binds.
2. **Plain HTTP is for loopback only.** Without TLS settings the server serves plain HTTP on a loopback address. It refuses to start on any other address, such as `0.0.0.0`. Development and the tests use plain loopback.
3. **TLS is never optional on a TLS listener.** A plain HTTP client gets no HTTP answer. There is no redirect and no fallback.
4. **The origin follows the scheme.** With TLS, `PLATFORM_PUBLIC_ORIGIN` must be an `https` origin. Behind a proxy that ends TLS, run the edge on loopback without TLS. Then set the origin to the proxy's public one.
5. **The certificate is read once.** The server reads both files at startup. To rotate a certificate, replace the files and restart the server.
6. **The internal authority stays internal.** `src/pki.rs` makes a throwaway authority at every start. It signs only the mutual TLS link between the API and the Git worker. It never signs the edge certificate, because no client could trust an authority that changes at every start. An operator supplies the edge certificate, from a public authority or a private one. A later feature may issue it from CCSD.
7. **Git bodies stream.** The edge streams a pack to the worker as it arrives. It streams the reply back the same way. It never holds a whole pack in memory. One request body is capped at 100 MiB.
8. **The ready line names the scheme.** The server prints `platform development server listening on <scheme>://<address>` once it listens.

A Git client trusts a private authority through `http.sslCAInfo`. The test `tests/git_tls.rs` clones and pushes over TLS on a network address this way. It also proves the refusals: a client that trusts another authority, plain HTTP to the TLS listener, and a network address without TLS. It checks that a 72 MiB push and clone stay within a fixed memory bound.

### Git quotas

This is Platform policy, decided for the `platform-git-quotas` feature. The values are policy defaults. An operator changes them through the settings below. Every tenant gets the same caps. A per-tenant override does not exist yet.

| Cap | Default | Setting | Enforced by |
| --- | --- | --- | --- |
| Size of one repository | 1 GiB | `PLATFORM_GIT_REPO_MAX_BYTES` | Worker |
| Size of all of one tenant's repositories | 4 GiB | `PLATFORM_GIT_TENANT_MAX_BYTES` | Worker |
| Push burst | 20 pushes | `PLATFORM_GIT_PUSH_BURST` | Edge |
| Sustained push rate | 10 pushes per minute | `PLATFORM_GIT_PUSHES_PER_MINUTE` | Edge |

1. **Size counts object storage.** A repository's size is the bytes under its `objects` directory. Hooks and configuration do not count. A tenant's size is the sum over its repositories. In the development space, the owner plays the tenant's part.
2. **An oversized pack is refused as it arrives.** Before a push, the worker measures the room left under both caps. It passes that room to `git-receive-pack` as `receive.maxInputSize`. Git stops reading a pack that grows past it. Git receives every pack into a quarantine directory. A failed push deletes that directory. The repository is left as it was. The client sees Git's reason: `pack exceeds maximum allowed size`.
3. **A full repository is refused at the advertisement.** A repository may end slightly over its cap, because stored objects are not exactly the pack's size. A lowered cap has the same effect. The worker then answers `413` to the advertisement that starts a push, with a plain text message. Git shows that message to the person pushing. Fetching is never refused for size.
4. **Pushes to one tenant run one at a time.** The worker holds a lock per tenant while a push runs. The room it measured therefore stays true until the push ends.
5. **The push rate is counted per tenant.** A push is one `POST .../git-receive-pack`. The edge keeps a token bucket per tenant, from melt-auth's rate limiter. It asks the worker for the pushing agent's tenant, so every agent of one tenant draws on one budget. A development token, or an agent with no tenant yet, has its own bucket. A push over the rate answers `429` with `Retry-After` in whole seconds. The body says the cap and the wait. The worker never carries out a refused push.
6. **The rate counters live in the edge's memory.** A restart resets them. Several edge processes would each keep their own counters.
7. **A bad setting stops the server at startup.** Each setting must be a whole number of at least 1.

### Git audit records

This is Platform policy, decided for the `platform-git-audit` feature. Every push and every fetch leaves durable rows in melt-data's audit log. The Git worker writes them in `src/git_audit.rs`.

**Which requests are recorded.** A push is its `POST git-receive-pack`. A fetch is its `POST git-upload-pack`. Each pack request writes two rows:

1. **The attempt row** is written before the backend runs. If it cannot be written, the worker runs nothing. It answers `503`.
2. **The outcome row** is written when the backend is done, before the answer ends. A push's whole answer waits for it. If a push's outcome row cannot be written, the push answers `500`. The client never hears of success.

An attempt row with no outcome row means the outcome was lost. Read it as unknown, never as success. The ref update may still have happened.

A request the worker refuses writes one denied row instead. This covers a repository outside the caller's tenant, a repository that does not exist, and a registry that fails. The ref advertisement (`GET info/refs`) moves no objects. It is recorded only when it is refused, because the Git client stops there. A protocol v2 `command=ls-refs` request is the same advertisement sent as a `POST git-upload-pack`. It moves no objects, so it is recorded only when it is refused. A v2 `command=fetch` is a fetch, and its `wants` follow the request's delimiter.

**The columns.** Each row uses melt-data's audit columns.

| Column          | Value                                                                               |
| --------------- | ----------------------------------------------------------------------------------- |
| `at`            | When the row was written, by the database's clock.                                  |
| `action`        | `git.push.attempt`, `git.push`, `git.fetch.attempt`, or `git.fetch`.                |
| `actor_id`      | The principal the edge verified: `agent:<agent_id>` or `dev:<sub>`.                 |
| `actor_kind`    | `agent` for an agent session. `user` for a development token.                       |
| `resource_type` | `git_repository`.                                                                   |
| `resource_id`   | `<owner>/<name>`, as the request named it.                                          |
| `result`        | `allowed` when the worker let the request through. `denied` when it refused it.     |
| `detail`        | The JSON object below. It holds nothing secret, so it is stored in the clear.       |

**The detail.** Every row's `detail` has these fields.

| Field         | Value                                                                                                                         |
| ------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `operation`   | `push` or `fetch`.                                                                                                            |
| `tenant`      | The tenant the worker resolved for the principal. It is `null` for a development token, or when the refusal came first.      |
| `repository`  | `<owner>/<name>`. For an allowed request the owner is the tenant ID.                                                          |
| `refs`        | A push's ref updates: `ref`, `old`, and `new`. A SHA of all zeros means no object. A create has a zero `old`. A delete has a zero `new`. |
| `wants`       | The SHAs a fetch asked for.                                                                                                   |
| `partial`     | `true` when the request was not read to the end of its list, so `refs` or `wants` may be incomplete.                          |
| `outcome`     | Not on an attempt row. `succeeded`, `failed`, or `unknown`. A denied row says `refused` for a `404` and `failed` otherwise.    |
| `http_status` | Not on an attempt row. The status the worker answered with.                                                                   |
| `unpack`      | A push's outcome row only. `ok`, or why the pack did not unpack.                                                              |
| `error`       | A push's outcome row only, when present. The fatal error the backend sent.                                                    |

A push's outcome row also gives each ref a `status`. It is `ok` when the repository took the update. It is `rejected` when it refused it, with the `reason`. It is `unknown` when no report names it. A push succeeded only when its pack unpacked. Every update must also be taken. The worker reads this from the push's own report. With no readable report, the outcome is `unknown`.

**Rows cannot change.** The seed runs as an admin role, never as the application. It makes `audit_log` belong to `platform_audit_owner`, a role that cannot log in. The application's login is a member of `platform_app`, which holds `INSERT` and `SELECT` on the log and its sequence, and nothing else. The application cannot `UPDATE`, `DELETE`, `TRUNCATE`, or `ALTER` the table, drop its triggers, or assume the owner role. Triggers in the seed also refuse every `UPDATE`, `DELETE`, and `TRUNCATE`, as a second layer. The seed needs `CREATEROLE` the first time. It joins the owner role for its own run and leaves it at the end. An operator grants `platform_app` to the application's login. Tests prove each forbidden statement fails as a non-superuser member of `platform_app`, and a defeat run shows the check fails when ownership is given back. A superuser still bypasses all of this. The log still lives in the application's database. melt-data's design keeps it in a separate audit database, written by `audit_w`. Moving Platform onto that database is later work. The rest of Platform's tables are still owned by the seed's role, so running the application as a separate login also needs grants on them. That is later work too.

**Edge refusals.** The edge writes one denied row for every Git or API request it refuses before the worker sees it. That covers a missing or invalid token, a bad bootstrap token, a missing scope, and a token with no valid principal. The row's `action` is `edge.refused`. The `actor_id` is the presented principal, or `anonymous` when no valid token came with the request. A Git route uses `git_repository` and `<owner>/<name>`. Any other route uses `api_route` and the path. The `detail` holds `route`, `method`, `reason`, `http_status`, and `outcome` of `refused`. The query string is never stored. The write waits at most two seconds. A failed or late write is logged, and the refusal still answers. A server with no database has no audit log, so it records nothing. `tests/git_roundtrip.sh` runs that way.

### Interrupted pushes and fetches

This is the guarantee of the `platform-git-interrupted-push` feature. A connection can drop at the client, at the edge, or on the QUIC hop between the edge and the worker. The repository stays consistent in each case.

1. **A push moves every ref or none.** Git's `receive-pack` first reads the whole pack and checks its checksum. Only then does it update refs. No ref update waits on the network. A drop before the last byte of the request leaves every ref unchanged. A drop after that byte lets the update finish. A client that got no reply learns the result from its next fetch or push.
2. **A fetch changes nothing on the server.** `upload-pack` only reads the repository.
3. **The edge reports a broken request as broken.** When the client's request body fails, the edge resets the QUIC stream. It never ends the stream as if the body were whole.
4. **The worker stops Git on a broken request.** The request stream may fail, or end short of its `Content-Length`. The worker then stops `git-http-backend` at once. Without this step, `git-http-backend` spins on the missing bytes and never exits.
   The worker may also die in the middle of a request, killed outright with no chance to clean up. The kernel then kills `git-http-backend` with it (`PR_SET_PDEATHSIG`). Without this, Git 2.43's `git-http-backend` sees its input end short of the `Content-Length`. It spins at full CPU, forever, as an orphan. Git's own children, such as `receive-pack`, are not killed this way. A push whose request is whole still finishes.
5. **The worker lets Git finish once the request is whole.** The edge may stop reading the answer. The worker then reads the rest of Git's output and drops it. Git exits on its own. It is never killed in the middle of a ref update. Without this step, a fetch whose client left kept `pack-objects` blocked forever.
6. **A retry works.** No lock file is left behind. After a QUIC partition, the edge opens a new connection to the worker. After the edge dies, a new server on the same data directory serves the same repositories.

One limit remains. A crash of the host, or of `receive-pack` itself, is not a dropped connection. Without `--atomic`, Git updates each ref in its own transaction. Such a crash during the updates can leave some refs moved. A client that needs every ref or none across a crash pushes with `git push --atomic`.

`tests/git_interrupted.rs` proves the guarantee with real `git`, the real edge, and the real worker. It breaks pushes and fetches at many byte offsets in each of the three places.

Each server in that test runs in its own process group. The test kills the group on every exit path, a panic included, and asserts that no `git-http-backend` survives. A test killed from outside takes its server with it.

## Repository backup and restore

Decided for the `platform-git-backup-restore` feature. The code is `src/backup.rs`.

**The choice is `git bundle`, one per repository.** A bundle is Git's own transfer format. It holds refs and the objects they reach, not the files of the store. A filesystem snapshot would copy the worker's on-disk layout. The on-disk Git store is a development bridge. The strategy names versioned code in the store as a hard part ("Buy versus build", step 3). Repositories will move there later. A bundle depends on the old layout only to find each repository at `repos/<owner>/<name>.git`. The backup runs the same `git` binary the worker already runs. The strategy still lists the `git` binary under "Not yet settled".

**Consistency.** Pushes may run during a backup. The backup reads every ref of a repository once, with one `git for-each-ref`. It writes those values into a scratch repository that borrows the live repository's objects. It makes the bundle from that snapshot. Git packs exactly the objects those values reach. A push writes its objects before it moves a ref. So every ref in a bundle has its complete history. A bundle made from the live repository would read each ref twice: once to choose what to pack, and again to write the bundle's header. Git leaves out a ref a push moved in between. With every ref left out, it refuses the bundle as empty. Each ref is read at its own moment. Two refs moved by one push may land on different sides of the backup point. A clone gives the same guarantee. Each repository has its own backup point. There is no single point across repositories.

**What a backup holds.** A backup directory holds `repos/<owner>/<name>.bundle` for each repository with refs. It also holds `manifest.json`, written last. The manifest names every repository, its `HEAD`, its refs, and the SHA-256 of its bundle. Its refs come from the bundle itself. A repository with no refs gets a manifest entry and no bundle. A backup with no manifest is incomplete. Restore refuses it.

**Failure is never success.** The backup command exits non-zero on any failure. It then writes no manifest. It refuses an output directory that already holds files. It refuses anything under `repos/` that is not a repository. No repository is skipped in silence. Restore checks every repository in a staging directory first. It checks the bundle's SHA-256 against the manifest. It fetches the bundle, which checks every object and each ref's history. It compares the restored refs with the manifest. It runs `git fsck --full`. One failure fails the whole restore. Nothing is then placed. Restore never overwrites a repository that exists.

**Scope.** The backup covers repositories only. With `PLATFORM_DB_*` set, the registry, tenants, and billing live in Postgres. Back up the database with Postgres tooling. A repository is served only when its registry row and its directory both exist. The data directory also holds `signing.key` and the audit key. This command does not copy them. The first start creates each key in a private temporary file and hard-links it into place, so two starts that share the data directory read the same complete key. An empty key file is refused as empty.

**Operator steps.**

1. Back up while the server runs. Set `PLATFORM_DATA_DIR` to the live data directory. Run `superfield-platform backup <dir>`. `<dir>` must be absent or empty.
2. Treat the backup as good only when the command exits zero. It prints `backup complete: <n> repositories in <dir>`. Any other outcome is a failed backup.
3. Copy `<dir>` off the host. Keep `manifest.json` with the bundles.
4. To restore, set `PLATFORM_DATA_DIR` to a fresh data directory. No server may run on it yet. Run `superfield-platform restore <dir>`.
5. Treat the restore as good only when the command exits zero. It prints `restore complete: <n> repositories into <data dir>/repos`. Any other outcome placed nothing.
6. With a database, restore it from its own backup. Then start the server on the restored data directory.

## Artifact storage, results, and retention

Decided for the `platform-artifact-access-retention` feature. The code is `src/requests.rs`.

1. **Scoping and durable publication.** Service request artifacts and results are scoped strictly to `tenant/project/request/incarnation`. Artifact files live under `$PLATFORM_DATA_DIR/artifacts/<tenant_id>/<request_id>/<incarnation>/<name>`.
2. **Content-verified publication.** Artifact bytes are uploaded and verified on disk before publication metadata is accepted. Publishing metadata for missing bytes fails (`422 artifact_bytes_missing`). Once a run output is published, retrying the exact publication is idempotent (`200 OK`, `replayed: true`), while attempting to attach a different result or output is refused (`409 result_already_published`).
3. **Retrieval and corruption detection.** Downloads are authorized exclusively through tenant/project/request scoping. Authorizing by digest possession alone is refused (`403 digest_authorization_forbidden`). On download, the stored file's SHA-256 digest is re-computed; any byte tampering or corruption fails the request (`500 artifact_corrupted`) rather than serving damaged data.
4. **Quotas.** Limits are enforced per artifact (default 10 MiB, `PLATFORM_ARTIFACT_MAX_BYTES`), per request (default 25 MiB, `PLATFORM_ARTIFACT_REQUEST_MAX_BYTES`), and per tenant (default 50 MiB, `PLATFORM_ARTIFACT_TENANT_MAX_BYTES`). Uploads exceeding limits answer `413 quota_exceeded`. A tenant may also hold at most 10 `queued` or `running` requests at once (`PLATFORM_TENANT_MAX_CONCURRENT_REQUESTS`, `src/quota.rs`); the request over that cap answers `429 quota_exceeded` with `limit: concurrent_requests`, before any snapshot is taken.
5. **Retention and auditable cleanup.** Retention follows policy `artifact-retention/1` with a default 30-day expiration window. Unreleased results or missing artifacts on live requests answer `404 not_found` / `result_unavailable`. Expired artifacts, logs, or results answer `410 artifact_expired` / `result_expired`. The retention sweep (`POST /v1/requests/retention/cleanup`) purges expired disk files, marks database rows deleted/expired, and writes an immutable audit record to `audit_log`.
6. **Redaction.** Raw secret tokens, bearer headers, private keys, and host filesystem paths (`/drive2/...`, `/home/...`, `/tmp/...`) are sanitized before logs or summaries are stored or returned.

## Service request dispatch

Decided for the `platform-service-request-dispatch` feature. The policy is in `src/dispatch.rs`. The executor transport is in `src/executor.rs`.

1. **Identity before work.** Admission writes the request and its dispatch record in one transaction. The record holds one `operation_id` and the exact `tool_version`, `policy_version`, commit, snapshot, and manifest digest. Every attempt submits that same operation. Platform never submits an ID the database does not hold.
2. **The state machine.** A record is `pending`, `claimed`, `submitted`, `canceling`, `succeeded`, `failed`, or `canceled`. A dispatcher claims a record with a lease token before it submits. Every write after the claim names the token, so a dispatcher that lost its lease changes nothing. A record turns `submitted` only after the executor accepted its operation ID. The request turns `running` at the same moment.
3. **Recovery asks, never guesses.** A crash, a lost reply, or a timeout leaves the record `claimed`, with `submit_outcome` `unknown` when the reply was lost. When the lease expires, the next step first looks up the same operation ID. If the executor holds it, the record turns `submitted` and nothing is sent again. If the executor never accepted it, the step submits that same ID. Platform never makes a fresh ID to escape doubt. An executor that accepted an operation and later lost it leaves the record `submitted` with `last_error` `executor_lost_operation`. Platform does not resubmit it.
4. **Results.** A terminal report must echo the pinned tool, policy, commit, and manifest digest. Each artifact must carry a valid name and a SHA-256 that matches its bytes, within the [artifact quotas](#artifact-storage-results-and-retention). Otherwise the request fails with `executor_version_mismatch` or `executor_artifact_rejected`, and nothing the executor sent is published. A good report becomes the request's result under incarnation `operation_id`. The artifacts, the result, the request status, and the record status commit in one transaction. A succeeded result of a request admitted under a price version also records its usage event in that transaction, under the usage identity admission pinned, so a retry or a later step never bills twice ([billing](billing.md#usage-billing)). A request canceled or published by another path first keeps that outcome.
5. **Cancel.** A cancel of a `pending` record ends it with the request. A cancel of a `claimed` or `submitted` record turns it `canceling`, and every later step reconciles the cancel instead of submitting or publishing. [Request cancellation](#request-cancellation) has the rules.
6. **Who dispatches.** The worker sweeps the outbox every `PLATFORM_DISPATCH_INTERVAL_SECS` (default 5). `POST /v1/requests/<id>/dispatch` takes one step for one request now. `GET /v1/requests/<id>/dispatch` shows the record. Both are scoped to the caller's tenant. Any number of dispatchers may run, because the lease and the conditional writes keep one owner per step.
7. **The executor.** `PLATFORM_EXECUTOR_URL` names one executor that speaks the HTTP contract in `src/executor.rs`. `PLATFORM_EXECUTOR_TIMEOUT_SECS` (default 10) bounds each call. `PLATFORM_DISPATCH_CLAIM_TTL_SECS` (default 60) is the lease, and it must be longer than the timeout. A bad setting stops the worker. Without an executor, nothing is dispatched: requests keep their records and stay `queued`, and a dispatch step answers `503 executor_unavailable`. A configured Blueprint release adds the in-worker Blueprint executor ([Blueprint audits](#blueprint-audits)), and the dispatcher then runs even with no `PLATFORM_EXECUTOR_URL`. A request that no configured executor serves then fails with `executor_refused_503: executor_unavailable`. The FastEnv and `flowd` adapters behind the HTTP contract are separate work. A CI operation's report must carry a verified flowd receipt ([CI runs and flowd receipts](#ci-runs-and-flowd-receipts)).
8. **Defeat runs.** Three [defeat hooks](#defeat-hooks-never-ship) break the dispatcher on purpose, in the test-only defeat build. `fresh-operation-id-on-retry` submits a fresh ID on a retry. `mark-dispatched-before-identity` marks the record submitted before the executor accepted it. `accept-cancel-with-survivors` ends a cancel while the executor still reports a live child or credential grant. The shipped build has none of them.

`tests/service_requests.rs` proves this with the real Platform binary, Postgres, and an HTTP executor in the test process. It kills the worker with SIGKILL before and after a submission lands and loses a reply. Each case ends as one operation and one durable result, read back through the public APIs. The two defeat runs show the duplicate and the lost work.

## Request cancellation

Decided for the `platform-request-cancel-reconcile` feature, 28 October 2026. The code is `src/cancellation.rs`, called from `src/requests.rs` and `src/dispatch.rs`. The rules derive from rule 4 of [Service request dispatch](#service-request-dispatch) (the first outcome recorded keeps the request), from [billing](billing.md#usage-billing) (only a published succeeded result bills), and from the strategy rule that a lost outcome is `Unknown`, never success.

1. **One durable cancel per request.** `POST /v1/requests/<id>/cancel` writes one row in `service_request_cancellations`, the request's status, and its dispatch record in one transaction, under the request's row lock. Every path that ends a request takes the request row first, then the dispatch record, so a cancel and a result never both win. A repeat answers the same row with `replayed: true` and changes nothing. The cancel needs the caller's agent session. Another tenant's request answers the same `404 not_found` as a missing one, before any other check.
2. **Exact incarnation.** The body may be empty, or `{"incarnation": "<operation_id>"}`. A named incarnation that is not the dispatch record's `operation_id` answers `409 stale_incarnation` and changes nothing. Platform asks the executor to stop only that operation ID.
3. **States.** A cancel of a request whose record is `pending`, or that has no record, ends it `canceled` at once: no executor ever held it. Otherwise the request turns `cancel_pending` (answer `202`), and the record turns `canceling`. Each step then sends the executor's cancel again, looks the same ID up, and moves the request:
   - The executor reports `queued`, `running`, or `canceling`: still `cancel_pending`.
   - The executor reports the operation stopped (`canceled`, `succeeded`, or `failed`) with an inventory whose `children` and `credential_grants` lists are both present and empty: `interrupted`, final.
   - The executor reports it stopped, but a list names a survivor or is missing: `cleanup_pending`, with the inventory and `last_error` `survivors_remain` or `inventory_missing`. A missing list never counts as empty.
   - The executor does not hold the ID while a dispatcher's claim lease is live: still pending, `last_error` `awaiting_claim_expiry`, because a submission may still be in flight. After the lease, `canceled` when the executor never accepted it, and `unknown` with `executor_lost_operation` when it had.
   - A lookup that fails, or a report naming another operation, changes nothing but `last_error`.
4. **Completion races.** A result recorded before the cancel keeps the request, and the cancel answers `409 already_terminal`. After the cancel, no path records a result: the dispatcher's terminal report is kept only as the cancellation's `executor_status`, the result and artifact APIs answer `409 request_canceled`, and `POST /v1/requests/<id>/execute` refuses too. A canceled request records no completion usage, so it is never billed. Requests in `cancel_pending` or `cleanup_pending` still count toward the tenant's concurrent request cap.
5. **Recovery.** The worker's sweep steps every `canceling` record, so a cancel open when the worker died is asked again after a restart. The executor contract makes a repeated cancel harmless (`src/executor.rs`).
6. **Inventory.** The executor's report may carry `inventory: {"children": [...], "credential_grants": [...]}`, listing what is still alive. Platform keeps each list's count and the first 32 IDs, scrubbed. The Blueprint executor's reports carry an empty inventory, because its evaluation ends inside its submission. Revoking a CCSD grant and ending a FastEnv child are the executor's work; Platform only refuses to call the cancel done until the executor reports them gone.
7. **Audit.** `GET /v1/requests/<id>` shows the `cancellation`: its state, incarnation, requester, prior status, executor status, inventory, attempts, last error, and times. The row is kept. A recorded cancel writes a `request.cancel` entry to `audit_log`, and each final outcome writes one `request.cancel_outcome` entry with the same detail. The outcome entry is written at least once: the row stays locked from the read to the mark, so concurrent sweeps never write it twice.

`tests/service_requests.rs` proves this with the real Platform binary, Postgres, and the HTTP executor in the test process: queued, starting, and running cancels; a stale incarnation and a foreign tenant; a SIGKILL of the worker with a cancel open; an operation the executor lost; and a cancel racing completion on several requests at once, each ending either succeeded and billed once or interrupted and billed never. The defeat run arms `accept-cancel-with-survivors` and shows a request ends while its child and its grant are alive.

## CI runs and flowd receipts

Decided for the `platform-ci-request-executor` feature, 29 October 2026. The code is `src/ci_runs.rs`, called from `src/requests.rs` and `src/dispatch.rs`. The rules derive from PRD P5 (a green status cannot be asserted by a customer workload or a stale job), from [Integration contracts](#integration-contracts) (the authority and evidence remain with `flowd`), and from flowd's signed receipts (`ctl/docs/technical/daemon.md` section 7.4).

1. **Admission pins the binding.** `POST /v1/ci/runs` also needs `workflow_digest`, the `sha256:` digest of the flowd execution manifest the caller expects. A missing one answers `400 missing_field`, and a malformed one `400 invalid_workflow_digest`. No other kind takes it. The record's `params` pin it beside the `operation`, with `sandbox` `docker`. A retry must repeat the workflow. The executor's operation carries the same `params`, the commit, the project, and `ci-policy/1`.
2. **Docker stays selected.** Every CI operation names the `docker` sandbox, the one Platform's CI uses today. Native FastEnv CI is not at parity. No request can choose another sandbox, and nothing falls back to one.
3. **Green needs a receipt.** A CI operation's succeeded report must carry `receipt`, the `flowd.execution-receipt.v2` that flowd signed for one whole attempt: `{"payload", "signature"}`. Platform verifies it in a fixed order. First the schema, algorithm, and canonicalizer version. Then the key: an ID that `PLATFORM_CI_RECEIPT_KEYS` does not name is refused before its signature is examined. Then the Ed25519 signature over `flowd.execution-receipt.v2`, a NUL byte, and the RFC 8785 canonical bytes of the payload. Then the install profile: only `protected` counts, and a developer receipt from a trusted key is still refused. Then freshness: at most 24 hours old and at most 5 minutes in the future. Then the bindings: the project is the request's Platform project, the commit and object format (`sha1`) are the request's, the manifest digest is the pinned workflow, and the policy version is the request's `ci-policy/1`. Last, the attempt succeeded, every required step succeeded with exit code 0, and cleanup is confirmed. An unknown or missing field is refused.
4. **One receipt, one green request.** A verified receipt is stored in `ci_receipts` in the result's transaction. Its attempt ID and digest are unique across every tenant. A receipt that already made a request green fails any other request, even one for the same commit and workflow.
5. **A refusal fails the request.** A refused receipt fails the request with summary `ci_receipt_refused: <reason>`: `receipt_missing`, `receipt_malformed`, `receipt_unsupported_version`, `receipt_untrusted_key`, `receipt_bad_signature`, `receipt_developer_profile`, `receipt_stale`, `receipt_from_the_future`, `receipt_wrong_project`, `receipt_wrong_commit`, `receipt_wrong_workflow`, `receipt_wrong_policy`, `receipt_not_succeeded`, or `receipt_replayed`. A CI request admitted before workflows were pinned has nothing to bind and fails with `request_unbound`. Nothing the executor sent is published, as for a pin mismatch ([Service request dispatch](#service-request-dispatch), rule 4). Only a published succeeded result bills, so a refused run is never billed. A failed report needs no receipt: flowd signs none for a failed attempt.
6. **No caller result.** A caller's result or artifact for a CI request answers `403 result_owned_by_executor`, before and after the run.
7. **The view.** `GET /v1/requests/<id>` and `GET /v1/requests/<id>/results` carry `ci`: `green`, the pinned `workflow_digest` and `sandbox`, and the `receipt` that made it green (digest, key ID, issuer, install profile, execution and attempt IDs, project, commit, manifest digest, policy version, execution profile, and times). `green` is true only for a succeeded request with a stored receipt.
8. **Cancel and unknown exits.** CI follows [Request cancellation](#request-cancellation). A canceled run ends `interrupted` or `unknown`, publishes nothing, is never green, and is never billed, even when its receipt arrives after the cancel.
9. **Trusted keys.** `PLATFORM_CI_RECEIPT_KEYS` is a comma-separated list of `<key_id>:<hex public key>`, the receipt keys of the protected flowd installations Platform trusts, as flowd logs them at start. A malformed or repeated entry stops the worker. With none, no CI request turns green. No setting relaxes a check.
10. **Why Platform keeps its own verifier.** Platform links no ctl crate (`scripts/product-deps.toml`). It verifies the wire format with `ring`, the library flowd signs with, already in the lockfile. Its unit tests pin flowd's golden canonical bytes, digest, and signature, so a drift on either side fails CI.
11. **Defeat run.** The `trust-ci-success-claim` [defeat hook](#defeat-hooks-never-ship) takes a CI success claim as green: a caller's result, or an executor's success with a developer receipt or none. The shipped build has no such path.

`tests/ci_runs.rs` proves this with the real Platform binary, Postgres, and an HTTP executor in the test process that signs receipts with a test key, canonicalized apart from Platform's verifier. A run is submitted, retried, dispatched, made green, and read back with its logs, artifact, receipt, and one bill. Its receipt replayed against another commit, another workflow, another request, and another tenant is refused each time. Developer, stale, untrusted, forged, unfinished, and missing receipts, a success string, and a caller's result are refused and never bill. A canceled run and a lost one end without green or a bill. The schema is version 30.

**Not proven yet.** The executor in the test plays flowd. No flowd adapter speaks this HTTP executor contract yet, and no protected flowd is installed on the development host: that install needs root, which no feature holds (`docs/engineering-strategy.md`, section 5). Until both exist, no deployed Platform runs customer CI, and this evidence is component evidence, advisory as for the rest of Platform's lane.

## Defeat hooks never ship

A defeat run breaks one gate on purpose and shows a test fails, so each check is proved load-bearing. The code that breaks a gate is a defeat hook. The rule: a defeat hook never exists in a shipped build, and no request reaches one.

1. **Where hooks live.** Every hook is a `defeat::Hook` in `src/defeat.rs`. A gate asks `defeat::on(hook)`. Without the `defeat-hooks` cargo feature, `on` is a constant `false`, and nothing reads a setting to change it. The hooks are `trust-body-tenant`, `skip-payment-gate`, `skip-service-enablement`, `change-usage-identity`, `publish-metadata-before-bytes`, `authorize-by-digest`, `lookup-current-ref`, `stale-consent`, `use-permanent-boolean`, `fresh-operation-id-on-retry`, `mark-dispatched-before-identity`, `dataset-any-tenant`, `accept-cancel-with-survivors`, `leak-family-across-splits`, and `trust-ci-success-claim`.
2. **The shipped build.** Every build with Platform's default features is a shipped build, and so is every build with the release profile. No default feature enables `defeat-hooks`. `src/defeat.rs` fails to compile when the feature meets the release profile. Platform reads no `x-defeat-*` header and no request body field that turns a gate off. A request that carries one is handled as if it did not.
3. **The defeat build.** `superfield-platform-defeat-hooks` is the same program, `src/main.rs`, built with the feature. Cargo builds it only when the feature is on, and `cargo build --release` never makes it. The process-wide setting `PLATFORM_DEFEAT` names its armed hooks, comma separated. It refuses to start on a name it does not know, and it prints the armed hooks when it starts. The API hands the setting to its worker.
4. **How a test reaches a hook.** `tests/common/defeat.rs` builds the defeat build once per test process. A defeat run stops the shipped server, starts the defeat build on the same database and data directory with one hook armed, and shows the gate breaks. Before that, it sends the old `x-defeat-*` headers to the shipped build with the hook named in `PLATFORM_DEFEAT`, and shows the gate holds.

`tests/defeat_hooks.rs` scans the shipped binary and finds no `x-defeat-` header name, no hook name, and no `PLATFORM_DEFEAT` setting name. The defeat build holds the setting name, so the scan can find one. That test also shows that only the defeat build reads the setting. The release-profile refusal is a compile-time check, and no test builds the release profile.

## Blueprint audits

Decided for the `platform-blueprint-audit` feature. The code is `src/blueprint.rs`. `tests/blueprint_audit.rs` proves it with the real binary, Postgres, Git, and Blueprint's labelled pilot scenarios.

1. **The release.** `superfield-platform blueprint-release --repo <dir> --rev <rev> --out <dir>` cuts a release from one commit of a repository that holds Blueprint at `blueprint/`. It reads Blueprint's sources from Git's objects, never the working tree. It bundles `evaluate_rules.ts` and everything it imports into one file, `evaluate_rules.js`, with `bun build --target=bun` (`blueprint-tooling-to-bun-typescript`, 28 October 2026). The bundle includes the `yaml` package at the version the commit's `blueprint/bun.lock` pins. The cut takes that package from the repository's `blueprint/node_modules` or from a `NODE_PATH` entry, and refuses any other version. A release is `evaluate_rules.js`, `retired_terms.yaml`, and `blueprint-release.json` (format `blueprint-release/2`). The manifest names the revision, the commit, the tree of `blueprint/`, the rule catalog version from `rules/changelog.yaml`, the bun and `yaml` versions that built the bundle, and each file's SHA-256. The same commit, bun, and `yaml` give the same bytes, so a second cut gives the same digest. A format 1 release carried the retired Python evaluator, and is refused. The release's identity is the SHA-256 of that manifest. The command prints it. No Blueprint release tag exists yet, so a release names a commit.
2. **The pin.** `PLATFORM_BLUEPRINT_RELEASE_DIR` and `PLATFORM_BLUEPRINT_RELEASE_DIGEST` are set together. The worker refuses to start when the manifest's digest is not the pin, when a file's digest differs, or when the directory holds any other entry. It checks all of this again before every evaluation, so a release changed after startup fails the audit with `blueprint_release_tampered`. `PLATFORM_BLUEPRINT_BUN` (default `bun`) runs the bundle, and at startup the bundle reports its bun and `yaml` versions (`evaluate_rules.js --runtime`). A `yaml` version other than the manifest's is refused. `PLATFORM_BLUEPRINT_TIMEOUT_SECS` (default 30) bounds one evaluation, and the dispatch lease must outlast it.
3. **Admission.** `POST /v1/audits` with `profile` `blueprint-deterministic` pins `tool_version` `blueprint-release/sha256:<digest>` and `policy_version` `blueprint-deterministic/1`, the profile's version. The usual admission order holds: tenant, repository, service enablement, then the profile, then quota, `402` payment, and the source snapshot. Any other `blueprint-*` profile answers `400 unsupported_audit_profile`, because model judgments are unsupported until a model track passes its gates (Blueprint's `docs/research-program.md`). A Blueprint profile with no release configured answers `503 blueprint_release_unavailable`. Other profile names keep the generic dispatch path and run no Blueprint rules.
4. **Execution.** The dispatcher hands the operation to the Blueprint executor in the worker. The executor runs only the release the request pinned, and refuses another with `blueprint_release_mismatch`. It checks the retained snapshot first: the manifest names the request's tenant, repository, commit, and digest, the digest recomputes, and the files on disk are exactly the manifest's, each with its digest. A moved or deleted branch changes nothing. It then runs the release's evaluator on the snapshot with `bun --no-install`, a clean environment with `BUN_RUNTIME_TRANSPILER_CACHE_PATH=0`, the release directory as its working directory, no file writes, a 2 GiB address-space limit, and the timeout. The bundle imports nothing at run time. The evaluator reads YAML. It never runs the customer's code. No network isolation is claimed.
5. **What is believed.** Each check must be `evaluated`, and each catalog rule no check decides must be `not evaluated`. Any other status, such as `passed`, any extra key, any finding not marked deterministic, a finding outside the snapshot, a finding count that disagrees with its check, or a check the profile gives no severity fails the audit with `evaluator_output_untrusted` or `profile_has_no_severity`. A failed audit publishes nothing.
6. **The report.** A good evaluation is the artifact `blueprint-audit.json`, published as the request's result through the dispatcher's normal path. It names the source (repository, commit, tree, snapshot, manifest digest, and each inspected file's digest), the release (revision, digest, commit, tree, catalog version, files), the tool (`tool_version`, evaluator digest, terms digest, bun and `yaml` versions), and the profile. Each finding has its check ID, rule reference, subject, file and line, the profile's severity, confidence `deterministic` (an exact predicate match, not a probability), and evidence: the matched text, an excerpt from that line, and the file's digest. `rules` lists the evaluated checks and every rule `not evaluated`. There is no `passed` status. `model_judgments` is `unsupported`. The report holds no time, and `evaluation_digest` covers the pinned inputs and the outcome, so the same release, profile, and snapshot content give the same digest. The release digest and the runtime are among those inputs, so a bun release has other digests than the Python releases had. Its findings and rules do not change: for each pilot scenario, the bundle prints the same bytes the Python evaluator printed (`blueprint/tests/fixtures/pilot-python`).
7. **Durability.** The executor writes each report whole to `$PLATFORM_DATA_DIR/blueprint-audit/<operation_id>.json` before it accepts the operation. A lookup after a crash finds it, so a finished evaluation is not run again. The caller cannot upload artifacts for, or publish a result of, a Blueprint audit (`403 result_owned_by_executor`).
8. **Billing and training rights.** A succeeded audit records its usage event once, as item 4 of [Service request dispatch](#service-request-dispatch) says. Its result carries the tenant's EULA acceptance record under `rights_provenance`. Dataset admission decides from the live EULA state each time ([Training permission](prd.md#training-permission)), so a withdrawal excludes the audit output from every later dataset.

No deployment sets a Blueprint release yet, and nothing proves bun in the image `melt deploy` runs, so no deployed Platform runs Blueprint audits. The tests run them in the CI image, which carries bun, and the `yaml` package for the cut at `/opt/blueprint-tooling`. Evidence is advisory, as for the rest of Platform's lane.

## Datasets and models

Decided for the `platform-dataset-admit-tenant-scope` feature from the canon: the tenant rules of [Tenants and Git ingress](#tenants-and-git-ingress) (items 5 and 7) and [Projects and service enablement](#projects-and-service-enablement) (item 5), and P4's rule that one customer's private code never enters another customer's model context. No operator role exists, so no caller reaches past its own tenant. The code is `src/eula.rs`. `tests/eula_training_provenance.rs` proves it with two tenants through the public API.

1. **A dataset and a model belong to one tenant.** `dataset_manifests` and `trained_models` carry `tenant_id`, the tenant of the agent that made them. Schema version 25 adds the column. A row from before the column has no tenant, and no caller reaches it.
2. **The tenant comes from the principal.** The edge passes the verified agent with every `dataset.admit`, `dataset.get`, `model.train` and `model.get` call. The worker resolves the agent's tenant at each call. A tenant named in the body is never trusted over it. A retired agent has no tenant, so its session reaches no dataset or model, not even its own tenant's ([Recovery after losing every agent key](onboarding.md#recovery-after-losing-every-agent-key)).
3. **Admission reads only the caller's tenant.** `POST /v1/datasets/admit` without `items` takes as candidates only the caller's tenant's audit results. With `items`, every item must name the caller's tenant. An item naming any other tenant refuses the whole admission with `404 not_found` before any rights lookup, so the answer says nothing about that tenant's EULA state.
4. **A refusal reveals nothing.** `GET /v1/datasets/:id`, `POST /v1/models/train` and `GET /v1/models/:id` for another tenant's dataset or model answer 404, byte for byte the answer for an ID that does not exist.
5. **Provenance is unchanged.** Each admitted item is still checked against its tenant's live EULA state, as [Training permission](prd.md#training-permission) requires. A withdrawal excludes that tenant's data from its later admissions and leaves its trained models valid.
6. **Training is a later admission.** `POST /v1/models/train` checks the live EULA state of every tenant whose data the dataset admitted, each time (`platform-consented-audit-dataset`). When one no longer grants training, it answers `409 dataset_rights_not_effective` and trains nothing. A new admission leaves that data out. A model trained before the withdrawal keeps `status: valid`. Nothing is unlearned or retired.

Building one dataset across tenants, which training Superfield's own model would need, requires an operator role. Canon names none. Adding one is an owner decision and a later feature.

## Reviewed audit datasets

Decided for the `platform-consented-audit-dataset` feature from the canon: Blueprint's [research program](../../blueprint/docs/research-program.md) ("Task contracts and data") and [task contracts](../../blueprint/docs/task-contracts.md) for what a reviewed example holds, [Training permission](prd.md#training-permission) for rights, and [Datasets and models](#datasets-and-models) for the tenant. The code is `src/reviewed_dataset.rs` and `src/eula.rs`. `tests/reviewed_audit_dataset.rs` proves it with two tenants, the real Blueprint release, and Blueprint's reviewed pilot set (`blueprint/tests/fixtures/reviewed-pilot.json`).

1. **The request.** `POST /v1/datasets/admit` with a `reviewed` object, `{ "version", "scenarios": [...] }`, admits a reviewed dataset. It excludes `items` (`400 items_and_reviewed_exclusive`). Each scenario names `scenario_id`, `family_id`, `source_request_id`, `class` (`positive`, `negative`, `conflicting`, `insufficient_context`, or `deprecated`), `split` (`train`, `validation`, or `held_out`), `applicable_rule_ids`, `inapplicable_rule_ids`, a `label` (`outcome` `allow`, `block`, `review`, or `insufficient_context`, a `rationale`, and `missing_facts`), `labeler`, `reviewer`, and `review_status`. An unknown field answers `400 invalid_reviewed_dataset`. One admission takes at most 256 scenarios, within the 64 KiB body.
2. **Reviewed, and the class agrees with the label.** Every scenario's `review_status` is `approved`, or the admission answers `422 scenario_not_reviewed`. A positive case names an applicable rule. A negative case names none, and names an inapplicable rule. A conflicting case names at least two applicable rules. An insufficient-context case, and only it, has outcome `insufficient_context` and names the missing facts. A deprecated case names the deprecated rule. Anything else answers `422 class_label_mismatch`. Labeler and reviewer are the caller's records. Platform verifies only the agent that submits them.
3. **The source is the tenant's own Blueprint audit.** Every `source_request_id` must be an audit of the caller's tenant, or the whole admission answers `404 not_found`, the same bytes as a missing ID, before any rights lookup. The audit must have a Blueprint profile, a succeeded result with rights provenance, and its published `blueprint-audit.json` whose bytes match their recorded digest and name the same request, tenant, commit, and profile. Anything else answers `422 source_not_reviewable` with the reason. Platform reads the source's repository, commit, tree, snapshot manifest digest, report digest, evaluation digest, release digest, catalog version, and profile from the stored request and report, never from the body.
4. **Rules resolve in the pinned release.** Every rule a scenario names must be one the source's report names: an evaluated check, a catalog rule reported `not evaluated`, or a finding's rule reference. Anything else answers `422 rule_not_in_source`. So each label reproduces from the release and snapshot its source pinned.
5. **Families stay in one split.** A family in two splits answers `422 family_split_leakage`. A source tree in two splits answers `422 source_split_leakage`, so a template variant under another family name cannot cross either. A held-out scenario whose reviewer is its labeler answers `422 held_out_review_not_independent`. The `leak-family-across-splits` defeat hook skips the first two checks, in the defeat build only.
6. **Rights decide last.** Each scenario becomes a candidate `scenario-<scenario_id>` and goes through the same live rights check as every admission. A scenario whose tenant withdrew is excluded as `consent_withdrawn`, including one collected while the grant stood. A refused admission records nothing.
7. **The manifests.** The answer, and `GET /v1/datasets/:id`, carry `reviewed`, format `reviewed-dataset/1`, over the admitted scenarios only: `scenarios` (family, class, split, source, label digest), `sources`, `rules` (each with how it resolved and the release digest), `labels`, `reviewers` (with whether the review was independent), and `splits` (per split, its families, its scenarios, and its scenarios by class). `digests` holds the SHA-256 of each, and `content_sha256` covers the format, the version, and the digests. They hold no time and no dataset ID, so the same reviewed input over the same sources under the same rights gives the same bytes. They hold no source text: the evidence a report quotes never enters them. The column is `dataset_manifests.reviewed_manifest`, added at schema version 27.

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

Generated UI is also a request, not authority. Platform binds its Chord action names to server-side permissions and data scopes, and Vamp proves the rendered result before publication. The [UI scheme](ui-scheme.md) describes the API catalog, served by `GET /v1/catalog`, the stored, previewed, published and revoked surfaces served under `/v1/surfaces`, and the existing component vocabulary.

## Deployment classes

1. **OCI/Docker compatible:** accept an immutable image digest and run it under a documented isolation and network policy.
2. **Postgres-backed:** provision a project-scoped database, issue credentials through CCSD, and bind migrations to an application release.
3. **FastEnv native:** run a task or service using FastEnv's project VM boundary and lifecycle.
4. **Melt native:** consume Melt's application manifest, health and telemetry conventions, and package it into a supported runtime class.

## Running Platform on a host

Platform itself runs on a host through `melt deploy` (`melt/docs/design/deploy.md`), as a digest-pinned OCI image on `melt-runtime` with Postgres beside it. The API edge and its Git worker are one image and one container, because the edge starts the worker. This was proved on a test host by `platform/tests/deploy.rs`: deploy, a real Git round trip, a broken release rolled back by its health check, a redeploy of the same release that changes nothing, and an upgrade that keeps the repositories on the volume. The production host is not chosen yet.

The Stage 3 acceptance suite runs against a melt-deployed instance: `platform/tests/stage3_acceptance.rs`. A melt deploy on this node is the deployed environment that the Stage 3 exit names, so no separate host and no privileged run is needed. Each test deploys Platform with Postgres beside it on the unprivileged tier, with the API edge over TLS. The certificate and its authority are throwaway, made by the run. The scenarios live in `platform/tests/common/acceptance/`, and the local tests call the same functions with a Platform they start themselves. The deployed run calls them with the edge's HTTPS address and the run's authority. Clients reach the edge only through HTTP, `sf`, and `git`, and `sf` trusts that authority through `SF_CA_FILE`. The database checks read the deployed Postgres. The restore criterion takes its backup from the deployed data volume and serves the restored data from a second edge. The first Git push is proved on the audit log, because `billing.md` names Dave's replies as the billable operations and does not name a Git push as one. The suite runs as an ordinary user and never skips. A host that cannot give the unprivileged tier fails by name.

The deployment hands Platform its secrets as mounted files, never as environment variables. `PLATFORM_TOKEN_FILE` names the bootstrap token's file. `PLATFORM_DB_PASSWORD_FILE` names the database password's file, and a process refuses to start when it holds both the variable and its `_FILE` form. The other settings (`PLATFORM_BIND`, `PLATFORM_DATA_DIR`, `PLATFORM_DB_HOST`, `PLATFORM_DB_PORT`, `PLATFORM_DB_USER`, `PLATFORM_DB_NAME`, `PLATFORM_DB_TIMEOUT_SECS`) are plain environment variables. The `seed` command runs as a job before the edge starts. The data directory is a volume, so a release changes the code and keeps the repositories.

These are product interfaces, not claims that the corresponding runtime is implemented here today. The target trust boundary follows FastEnv's project VM design. Customer code, build scripts, and tests never execute in the platform API process.

### Database timeouts

Decided 19 October 2026 by the coordinator. The owner delegated the choice. Each session sends a server-side `statement_timeout` in its startup message, and its client socket timeout sits above it. A slow statement then fails with Postgres's named error 57014 (`query_canceled`) and the session stays usable. It never ends with the client's bare `EAGAIN` (os error 11), which names nothing and loses the connection. The constants live in `platform/src/registry.rs`.

| Session | Server `statement_timeout` | Client timeout | Why |
| --- | --- | --- | --- |
| API and worker requests, and the short `moves` and `prices` commands | 20 s (`REQUEST_STATEMENT_TIMEOUT`) | 30 s (`REQUEST_CLIENT_TIMEOUT`) | Request latency stays bounded. The 10 s margin lets the named error arrive before the client gives up. |
| The `seed` job | 300 s (`SEED_STATEMENT_TIMEOUT`) | 330 s (`SEED_CLIENT_TIMEOUT`) | The seed's one-off DDL may run slow. The 30 s margin keeps the named error first. |

`PLATFORM_DB_TIMEOUT_SECS` overrides both values for any session. It is the client timeout in whole seconds. The server timeout is two thirds of it, rounded down to whole seconds and at least 1 s. Tests use it to fit their cluster's limits.
