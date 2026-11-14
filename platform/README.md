# Superfield Platform

**Engineering direction:** [Platform is Melt's first customer](../docs/engineering-strategy.md). Agents should read [AGENTS.md](AGENTS.md) before making changes.

`platform` is the hosted Superfield entry point. A customer can push a repository to a Superfield Git remote and then choose independent services: code audit, CI, an on-demand agent task, or application hosting. The customer's existing Git host can remain the primary remote.

The primary user is a **local coding agent** acting for a person or company. The human-facing control panel is generated for that company from a bounded, server-driven UI contract. The intended first-user flow starts at `app.superfield.co`, where the page directs the human to point their agent at it; see [agent onboarding](docs/onboarding.md) and the [UI contract](docs/ui-scheme.md).

Pricing is [pay as you go](docs/billing.md), with no subscriptions. Eligible agents may offer a $10 usage advance that the customer pays later.

This repository begins with a **local development Git forge**. It creates bare repositories and serves Git smart HTTP with a single bearer token. With a database it isolates customers by tenant on the Git remote. It is not yet a public production service. It accepts, pins, bills, and stores audit, CI, task, and deployment requests, but no adapter in this repository executes one: the FastEnv, `flowd`, and Blueprint adapters behind the executor contract are separate work ([Service request dispatch](docs/architecture.md#service-request-dispatch)). See [product requirements](docs/prd.md), [architecture](docs/architecture.md), and [delivery plan](../docs/engineering-strategy.md#appendix-customer-milestones).

**Runtime shape (1 October 2026).** The API edge runs on `melt-http`, with no Axum. It spawns a Git worker as a separate process and calls it over `melt-quic` with mutual TLS. The worker creates repositories and runs `git-http-backend`, and it never sees the API token. The repository registry lives in Postgres when `MELT_DB_*` is set, through `melt-pg`, by default through the workload's CCSD Postgres broker with no password in Platform (`docs/architecture.md`, "Running Platform on a host"). Its schema comes from one idempotent seed with a declared version: run `superfield-platform seed` before rollout, never at startup. The worker refuses a database that is unseeded or at another version. Without `MELT_DB_*` the registry is the filesystem, which keeps the round-trip script free of Postgres. Credentials are `melt-auth` ES256 tokens. `POST /v1/tokens`, which only the bootstrap token (`PLATFORM_TOKEN`) can call, mints an agent token with scopes (`repo:create`, `git:read`, `git:write`) and a lifetime of up to 24 hours. The bootstrap token can do nothing else: it cannot create a repository or touch Git. The edge checks every other request's token through melt-auth's `Authenticator` (melt-http's `bearer_auth`), checks its scope, and refuses an expired token, a revoked one, or one signed by another key. Revocation is melt-auth's `revoked_tokens` table in the app database, which the seed creates and the edge reads on every request. A store the edge cannot reach answers 503. Without `MELT_DB_*` there is no table, so nothing can be revoked. The signing key is `signing.key` in the data directory, created on first start with mode 0600. There is no key rotation yet, no route that revokes a token, and an agent identity is just the `sub` the bootstrap caller names, so these are not CCSD-backed. `GET /.well-known/superfield-agent.json` is open and serves the static, versioned agent discovery document from `contracts/agent-discovery.v1.json`; it names the claim endpoints and key requirements and marks claims as not yet available. The browser rendezvous is open too: `GET /` makes a non-extractable P-256 installation key in the browser and registers it with `POST /v1/pairings`, and `GET /<address>` shows the no-humans line and one copyable prompt, or the per-pairing discovery document to an agent that asks for JSON. The address is the SHA-256 of the public key, base64url. An unclaimed address expires after `PLATFORM_PAIRING_TTL_SECS` (default 3600) and answers 410 until the worker purges it, then 404 (`docs/architecture.md`, "Open-route rate limit"). Pairing URLs are built on `PLATFORM_PUBLIC_ORIGIN` (default `http://<bind>`). Pairings live in Postgres when `MELT_DB_*` is set, and under the data directory otherwise. With a database, an agent claims an address by proving possession of a P-256 key: `POST /v1/claims/challenges`, then `POST /v1/claims` with a signature over the CCSD signature domain and the challenge. The first valid claim wins, records an agent principal, and creates the agent's tenant. The agent gets a one-hour session scoped `agent:self`, `repo:create`, `git:read`, and `git:write`. `POST /v1/sessions/challenges` and `POST /v1/sessions` let it prove possession again later. Without a database these routes answer 503.

**Tenants.** A claimed agent's repositories live at `/git/<tenant_id>/<name>.git`, and `GET /v1/me` names its `tenant_id`. `POST /v1/repos` with only a `name` creates one in the caller's tenant. The edge passes the verified principal to the Git worker, and the worker looks up the agent's tenant on every request. Any repository outside that tenant answers the same `404 not found` as a missing one. A recovery keeps the tenant. Bootstrap-minted tokens reach only the development space: repositories with no tenant and a plain owner such as `acme`. UUID-shaped owners are reserved for tenants. See [Tenants and Git ingress](docs/architecture.md#tenants-and-git-ingress).

**Backup.** `superfield-platform backup <dir>` writes one `git bundle` per repository, copies the source snapshots and artifact files, and writes a manifest signed with the operator's backup key (`PLATFORM_BACKUP_KEY`), while pushes run. `superfield-platform restore <dir>` checks that signature, refuses a changed manifest, and restores everything into a fresh data directory. Each checks everything and exits non-zero on any failure. See [Repository backup and restore](docs/architecture.md#repository-backup-and-restore).

**The `sf` CLI.** `sf` is the agent's CLI, built from `src/bin/sf/`. `sf pair <pairing-url>` fetches the per-pairing discovery document and checks its protocol version, its claim availability, and its signature domain. It follows the claim paths the document names. The key lives in the local CCSD daemon, whose socket comes from `--ccsd-socket` or `SF_CCSD_SOCKET`; `sf` never holds a private key. On success it stores only the session token, its expiry, the agent ID, the origin, and the CCSD key ID. The state file is `--state`, `SF_STATE`, or `~/.local/state/superfield/session.json`, with mode 0600 in a 0700 directory. `sf login` renews the session now, with no new pairing: it reads the session paths from the origin's `/.well-known/superfield-agent.json` and has CCSD sign the session challenge with the stored key. `sf whoami` calls `GET /v1/me` with the stored session, and renews it first when it has expired. If CCSD no longer holds the key, or Platform no longer knows the agent, `sf` says to pair again. Every refusal exits non-zero with one line that says what to do next. `superfield-platform release` can cut a signed `sf` release (below), but no release has been published and `sf` does not check a release before it runs, so a claim is CCSD-backed only in the sense `tests/onboarding_acceptance.rs` proves ([onboarding](docs/onboarding.md) status line).

**Price catalog and usage ledger.** Billing tables are part of the master seed, applied through melt-data. `superfield-platform prices load <file>` puts a price version in force. A price is per unit of metered usage in integer minor units, and nothing in the catalog can express a subscription. Usage events go through melt-queue into an idempotent ledger keyed by request or run ID, so a replay is counted once. No production price is in source. See [billing](docs/billing.md).

**Pay as you go.** Billable requests are admitted against the tenant's balance before work starts. Every agent in a tenant shares that balance, its one bill, and its one billing page, and each usage row names the agent that caused it. Rows written before billing was keyed by tenant are moved by `superfield-platform moves run`, a melt-data data move under a short-lived migration role, never by the seed. The request that crosses zero completes and is billed, and later ones answer `402` with the amount owed and the billing page URL. The billing page at `/billing/<id>` takes one payment of the amount owed plus any new prepaid balance. It opens only in the paired browser, after that browser proves possession of its installation key through `POST /v1/browser-sessions`; the link alone shows nothing. It goes through a payment provider interface whose only implementation is a mock, by owner decision. Settlements are signed and applied once. See [billing](docs/billing.md).

**Recovery.** A person who loses the browser key opens the home page in a new browser and gives the new pairing URL to an enrolled agent. `sf recover <new-pairing-url>` proves possession of the agent's CCSD key against a fresh recovery challenge (`POST /v1/recoveries/challenges`, then `POST /v1/recoveries`). Platform moves the agent to the new address and revokes the old one in one statement. The agent keeps its ID and key. The old address and the old browser key then answer `410 pairing_address_revoked`. See the recovery policy in [onboarding](docs/onboarding.md) section 2.

**Signed `sf` releases.** `superfield-platform release --version X.Y.Z --key <pem> --out <dir>` cuts a release from a clean checkout at the tag `platform/vX.Y.Z`. It writes the artifact `sf-<target triple>`, `manifest.json`, an ES256 `manifest.sig` over the manifest bytes, and `release.pub.pem`. Set `PLATFORM_CLI_RELEASE_DIR` to that directory, and Platform checks it and serves it at `/v1/cli/releases/`. The pairing document then names the manifest, the signing key, and each artifact's SHA-256. Plain `openssl` verifies all of it. See [onboarding](docs/onboarding.md) section 2.

## Try the Git remote locally

Requires Rust and Git with `git-http-backend` installed.

```bash
export PLATFORM_TOKEN="$(openssl rand -hex 32)"
PLATFORM_BIND=127.0.0.1:8080 cargo run
```

In another terminal, with the same token:

```bash
curl -fsS -X POST http://127.0.0.1:8080/v1/repos \
  -H "Authorization: Bearer $PLATFORM_TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"owner":"acme","name":"app"}'

git remote add superfield http://127.0.0.1:8080/git/acme/app.git
git -c http.extraHeader="Authorization: Bearer $PLATFORM_TOKEN" push superfield HEAD:main
git -c http.extraHeader="Authorization: Bearer $PLATFORM_TOKEN" clone \
  http://127.0.0.1:8080/git/acme/app.git
```

`cargo test -p superfield-platform --test browser_scripts` runs the bootstrap and billing page scripts in a real headless Chromium. It uses `CDP_CHROME_BIN`, or else the newest Playwright build under `~/.cache/ms-playwright` (`npx playwright install chromium`), and fails without one.

The server binds to loopback only. `PLATFORM_BIND` may name port 0. The server then picks a free port, prints `platform development server listening on http://<address>` once it is bound, and defaults `PLATFORM_PUBLIC_ORIGIN` to that address. Tests read that line instead of choosing a port. `PLATFORM_DATA_DIR` defaults to `./data`. The token grants access to every repository in this development server; use a throwaway token and local data. The eventual `superfield.co` service needs TLS, per-user and per-repo authorization, quotas, repository admission controls, and protected push policy before accepting customer code.

For a greenfield project, create the repository through `/v1/repos` first, then clone its empty Git URL and make the first commit there. For an existing local repository, add the Superfield remote as shown above. Both paths are exercised by `bash tests/git_roundtrip.sh`.

## Repository boundaries

| Component | Ownership |
|---|---|
| `platform` | Hosted tenant and project lifecycle, Git ingress, service requests, metering, public API and UI |
| `ctl` | `forgectl` plan and CI gates, `workctl` agent loop, `flowd` protected execution |
| `fastenv` | Isolated project and task execution |
| `blueprint` | Versioned architecture rules and audit evidence |
| `ccsd` | Credential brokerage and storage |
| `melt` | First-class Rust application framework and deployment contract |
| `studio/chord` | Versioned server-driven UI protocol and component/capability registry |
| `studio/vamp` | Conformance and executed UI evaluation before publication. Kept and excluded from default builds and tests (owner decision, 14 November 2026): run `cd studio && bun run test` by name |
| `wham` | Optional Rust/Wasm forms renderer with its own accessibility model |
| `anomaly` | Intended telemetry interface; currently implemented first in `melt-telemetry` and `melt-probe` |

`platform` integrates these products through explicit contracts. It does not copy their internal state machines into the hosted API.
