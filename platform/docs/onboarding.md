# Agent-first onboarding protocol

**Status:** proposed contract, with three pieces live. The development edge serves the browser rendezvous of section 1: the bootstrap page at `GET /`, `POST /v1/pairings`, and the pairing page at `GET /<address>`, with expiry. When it has a database it also serves the claim of section 2: `POST /v1/claims/challenges`, `POST /v1/claims`, `POST /v1/sessions/challenges`, `POST /v1/sessions`, and `GET /v1/me`; the per-pairing discovery document says `"available": true` exactly then. Platform verifies proof of possession of a P-256 key; it cannot see where the key is held, so custody in CCSD rests on the signed CLI. It also serves the origin-level discovery document at `GET /.well-known/superfield-agent.json` without authentication. It is the static, versioned file [`contracts/agent-discovery.v1.json`](../contracts/agent-discovery.v1.json), compiled into the binary and served byte for byte. It names the claim and session endpoints, the key and signature requirements, and `"available": false` for claims, because the origin cannot know whether a database is configured. The `sf` CLI exists in `src/bin/sf/`: `sf pair <pairing-url>` claims an address with a key held by the local CCSD daemon, and `sf whoami` reads `GET /v1/me`. `sf login` renews a session through `POST /v1/sessions/challenges` and `POST /v1/sessions`, and `sf whoami` renews an expired one first. With a database the edge also serves recovery, `POST /v1/recoveries/challenges` and `POST /v1/recoveries`, and `sf recover <new-pairing-url>` uses it. It serves recovery after every agent key is lost, `POST /v1/organization-restores/challenges` and `POST /v1/organization-restores`, and `sf agent restore` uses it. `superfield-platform release` cuts a signed `sf` release from a `platform/vX.Y.Z` tag, and the edge serves it when `PLATFORM_CLI_RELEASE_DIR` is set. No release has been published yet, and `sf` does not yet check a release before it runs. A first Dave is live behind `POST /v1/conversations` when a model provider is configured. Section 3 says what exists. The CCSD daemon `ccsd` now serves its v1 socket protocol and creates, inspects, and signs with keys for the owner's UID. An end-to-end M1 acceptance test, `tests/onboarding_acceptance.rs`, now runs the whole story: a signed `sf` release cut from a tagged throwaway clone, downloaded and checked with `openssl` alone, then that downloaded `sf` pairing, renewing, and recovering against a real `ccsd` daemon and Postgres, with replay, a conflicting key, an expired address, and the revoked old browser refused. Its evidence is advisory, not protected: it runs under the developer's own UID, with a release key the test makes, and no protected runner records it. A claim may now be called CCSD-backed only in the sense that test proves: the agent's key was created and used inside a `ccsd` daemon by the signed CLI. Platform still cannot see where a key is held, and no published release or production key exists yet. The rest of this document defines the implementation target without claiming those pieces exist.

## 1. Browser rendezvous

`GET https://app.superfield.co/` opens a minimal bootstrap page. It creates or reloads a non-extractable browser installation key, persists it with browser storage, computes `SHA-256` over the canonical public key encoding, and redirects to `https://app.superfield.co/<fingerprint>`. This is a deterministic **fingerprint of the browser installation key**. Web browsers do not expose a stable hardware identity; user-agent strings, screen sizes, and similar device properties are neither reliable nor suitable as account credentials. Clearing browser storage creates a new fingerprint and starts recovery/re-enrollment.

The visible page at `/<fingerprint>` contains only:

> No humans allowed: point your agent to this page.

and one short prompt with a copy button. The prompt names the pairing URL and tells the agent to read it and follow the discovery document. It holds no credential.

The HTML embeds an `application/json` discovery document and advertises the same versioned document through a `Link` header and `GET /.well-known/superfield-agent.json`. The document contains the pairing URL, supported protocol version, installation instructions for a signed CLI release, release verification metadata, and the next safe API operations. It contains **no private key or long-lived bearer token**. A CLI or agent can fetch JSON by content negotiation without parsing the visible HTML.

The served origin-level document is [`contracts/agent-discovery.v1.json`](../contracts/agent-discovery.v1.json). Its paths are relative to the serving origin, and `claim.available` says whether the claim routes are live. An illustrative per-pairing payload is in [`contracts/agent-discovery.example.json`](../contracts/agent-discovery.example.json). Its URLs define the proposed API shape; they are not live endpoints yet. The document served for a real pairing address substitutes the actual fingerprint and expiry.

The fingerprint is a high-entropy **pairing address**, not authorization after enrollment. Its stability is scoped to one browser installation. It may be shared intentionally with the local agent, so logs and analytics must treat it as sensitive pairing metadata. An unclaimed address expires; a claim consumes its one-time invitation. A recovery flow binds a new browser installation to an existing organization using its enrolled CCSD identity. The [recovery policy](#recovery-policy) in section 2 defines it. After a recovery the old address answers `410 pairing_address_revoked`, and the old browser key can never register again.

## 2. CLI and key claim

1. The agent obtains the CLI from a versioned release manifest. It verifies the artifact digest and signature before execution. The discovery document names allowed platforms and the minimum CLI/protocol versions.
2. The CLI asks the local CCSD broker to create or select a minimal non-exportable agent keypair. The private key stays under CCSD policy. CCSD's key operations have shipped, so Platform builds no weaker local key store.
3. The CLI sends the public key and pairing address to `POST /v1/claims/challenges`. Platform returns a short-lived nonce, claim ID, expiry, and the exact bytes to sign. The challenge binds origin, protocol version, pairing address, public key, and claim ID.
4. CCSD signs the challenge for the CLI. `POST /v1/claims` carries the claim ID, public key, and signature. Platform atomically verifies freshness, one-time use, pairing status, and proof of possession; it records the agent principal, creates the agent's tenant in the same statement, and issues a short-lived, scoped session credential. The [tenant policy](architecture.md#tenants-and-git-ingress) defines what the tenant owns.
5. The agent fetches `GET /v1/me` and `GET /v1/catalog` to learn its organization, allowed services, API schemas, and UI vocabulary.
6. Platform scores the anti-Sybil signals. A customer who passes may accept up to $10 of repayable credit; everyone else sets up pay-as-you-go payment before the first billable event. See [billing](billing.md).
7. The agent opens a conversation with Dave, the Superfield agent, in onboarding mode. Dave's first step is always the Superfield Git remote: create the project and repository, add the `superfield` remote, and push. Dave then asks what the customer needs and recommends one of the first service choices below. Each Dave reply is metered.

**Release defaults.** These are the current defaults. The owner may revisit them.

- A CLI release comes from a monorepo tag `platform/vX.Y.Z`, made by `forgectl release-tag platform X.Y.Z`. The release tool `superfield-platform release --version X.Y.Z --key <pem> --out <dir>` refuses unless HEAD is exactly at that tag and the working tree is clean.
- The tool clones the tagged commit into a fresh directory. It builds `sf` there with `cargo build --release --locked`, for the host target only, into a fresh target directory. It names the artifact `sf-<target triple>`. An ignored file, a local Cargo config, or an old build in the operator's checkout never reaches the build.
- The toolchain is the one `rustc` names inside the clone. A `rust-toolchain.toml` at the tag therefore decides it. The tool clears Cargo and `RUSTFLAGS` settings from its environment before it builds. The user's own Cargo config files still apply.
- The tool refuses `--artifact`. A binary built elsewhere is never signed as a release. A signed manifest therefore proves its artifact was built from the tagged commit.
- `manifest.json` holds the version, the tag, the commit, `created_at`, a `build` object, and a list of artifacts. `build` records the commit the clone held, the first line of `rustc -vV`, the first line of `cargo -V`, and the exact build command. Each artifact has its target triple, file name, SHA-256 in hex, and size.
- `manifest.sig` is an ES256 signature (ECDSA P-256 with SHA-256) over the exact manifest bytes, DER encoded. `release.pub.pem` is the public key. Plain `openssl dgst -sha256 -verify release.pub.pem -signature manifest.sig manifest.json` checks it, and `openssl dgst -sha256` checks each artifact.
- The signing key is an operator-held PEM file. The tool refuses a key file that group or others can read.
- With `PLATFORM_CLI_RELEASE_DIR` set, Platform serves `GET /v1/cli/releases/stable` (the manifest, byte for byte), `/v1/cli/releases/stable.sig`, `/v1/cli/releases/key.pem`, and `/v1/cli/releases/<version>/<file>`, all without a token. It checks the signature and every digest before it starts, and refuses to start on a mismatch. Without the setting these routes answer 404.
- The per-pairing discovery document then names `cli.manifest_url`, `cli.signature_url`, `cli.signing_key` (the public key PEM), `cli.version`, and each artifact's `sha256` and URL. The origin document names only the paths, because they hold for every server.
- **Open item:** move the release key into CCSD once CCSD has a release-signing purpose. CCSD's key signing today always prepends its proof-of-possession domain, which is the wrong purpose for a release signature.
- **Open item:** the signing key is served by the same origin as the release, so trust rests on that origin's TLS until the key is pinned in a place the agent already trusts.

The browser installation and the local agent are two enrolled devices with different public-key fingerprints. Once the agent has claimed the address, a browser that wants to display a company surface signs its own fresh session challenge. The enrolled agent or organization policy assigns that browser an audience role. This separates pairing from ongoing access: knowing `/<fingerprint>` cannot open a private dashboard or invoke an action.

### Recovery policy

A person who loses the browser installation key, by clearing storage or by moving to a new machine, recovers through an agent that is already enrolled. This is Platform policy. These are the rules.

1. The new browser registers a fresh pairing address as usual, through `GET /` and `POST /v1/pairings`. The person gives that pairing URL to their enrolled agent.
2. The agent asks for a recovery challenge with `POST /v1/recoveries/challenges` and `{"public_key", "pairing_address"}`. The public key must belong to an enrolled agent, or the answer is `404 unknown_agent`. The new address must be live and unclaimed, with the same refusals as a claim challenge: 404 unknown, 410 expired, 409 claimed.
3. The challenge is fresh and single use, from `melt-auth`'s challenge store. It binds the origin, the protocol version, the agent ID, the public key, and the new address. Its context starts `superfield-recovery\norigin=...\nprotocol=1\nagent=...\naddress=...`.
4. CCSD signs its domain followed by the challenge. The agent sends `POST /v1/recoveries` with `{"challenge_id", "public_key", "signature"}`. A bearer session alone never recovers anything: recovery needs this fresh proof.
5. On success one atomic statement does three things. The new address becomes the agent's pairing address. The old address is marked revoked with a timestamp. The recovery is recorded. The agent keeps its ID, its key, and its tenant, so it keeps every repository in that tenant. No agent key is replaced.
6. Afterwards the old address and the old browser key are refused everywhere. `GET /<old-address>` answers `410 pairing_address_revoked`. `POST /v1/pairings` with the old browser key answers `410 pairing_address_revoked` and never makes a new address.
7. A replayed submission is refused with `409 recovery_already_completed` and the recorded outcome, and changes nothing. A bad proof answers 401. Without a database the recovery routes answer 503, like claims.
8. The CLI command is `sf recover <new-pairing-url>`. It uses the stored state, so the origin must match. It checks the per-pairing document as `sf pair` does, and checks the exact challenge context before CCSD signs.

### Organization recovery and ownership

**Owner decision, 26 October 2026:** recovery after losing every enrolled agent key requires the organization's recovery keys. Human support cannot restore access without those keys. If the recovery keys and every enrolled agent key are lost, access cannot be recovered. The browser recovery flow above uses an existing enrolled agent; it does not implement recovery after all agent keys are lost. [Recovery after losing every agent key](#recovery-after-losing-every-agent-key) does.

The person who holds the organization's recovery keys is its owner. Only that owner may authorize adding another agent to the organization, with authority established by proof of possession of the recovery keys. An enrolled agent's ordinary session does not establish ownership. Adding an agent does not give that agent the recovery keys or owner authority.

**Recovery-key protocol and provisioning:**

1. **Owner-controlled secure handoff.** The owner creates an offline P-256 key pair (`sf recovery-key generate --out <PATH>`), stored privately (mode 0600) outside agent sessions, repository code, logs, and model prompts.
2. **Registration and proof of possession.** Provisioning requires cryptographic proof of possession of the private key before the tenant can be advertised as recovery-ready.
   - The owner requests a fresh, single-use challenge from `POST /v1/recovery-keys/challenges` with `{"tenant_id": "...", "action": "provision", "public_key": "..."}`. The challenge binds `origin`, `protocol=1`, `tenant`, and `action`.
   - The owner signs the challenge with the recovery key (ECDSA P-256, low S) and submits `POST /v1/recovery-keys`.
   - On verification, Platform records the key as `active` in `tenant_recovery_keys` and logs an auditable entry in `audit_log` with the key's public fingerprint.
3. **Immutability of ownership from unprivileged sessions.** Ordinary browser or agent bearer sessions cannot mint or substitute existing ownership: once an active recovery key is provisioned, `POST /v1/recovery-keys/challenges` for `action="provision"` is refused with `409 already_provisioned`. An ordinary agent bearer session cannot prove ownership or authorize owner actions.
4. **Safe rotation and revocation.**
   - Rotating authority (`sf recovery-key rotate --current-key <PATH> --new-key <PATH>`) requests a challenge with `action="rotate"`, signed by the currently active recovery key. On success, the existing key transitions to `superseded` and the new key becomes `active`.
   - A superseded key is permanently refused for subsequent ownership proofs.
   - Revoking authority (`sf recovery-key revoke --key <PATH>`) transitions the active key to `revoked`.
5. **Auditable proofs without plaintext secrets.** Every verification emits an audit record recording the action, tenant ID, and public key fingerprint (`pairing::address_of`). No private keys, seeds, or recovery secrets are ever logged or exposed.
6. **Recovery-readiness advertising.** A tenant cannot be advertised as recovery-ready before provisioning completes. `GET /v1/recovery-keys/status` and `GET /v1/me` report `"recovery_ready": false` until an active recovery key is provisioned and verified; subsequent revocation reverts `"recovery_ready"` back to `false`.
7. **CLI surface.** `sf recovery-key <generate|provision|prove|rotate|revoke|status>` implements owner key generation, provisioning, proof of possession, rotation, revocation, and status queries.
8. **Additional-agent enrollment.** The owner adds an agent to the tenant with two proofs, each over a fresh, single-use challenge (`platform-owner-agent-enrollment`):
   - **The owner's approval.** `POST /v1/recovery-keys/challenges` with `{"tenant_id", "action": "enroll", "public_key": <recovery key>, "target_public_key": <new agent key>}`. Only the tenant's active recovery key gets one. The context is `superfield-recovery-key-enroll\norigin=...\nprotocol=1\ntenant=...\nnew_key=...`, so the approval names the action, the tenant, and one exact agent key. The recovery key itself is refused as the new agent key.
   - **The new agent's proof.** A browser registers a pairing as for a first claim. The new agent asks `POST /v1/agent-enrollments/challenges` with `{"tenant_id", "pairing_address", "public_key"}`. The address must be live and unclaimed, the key must not already be an agent, and the tenant must have an active recovery key. The context is `superfield-agent-enroll\norigin=...\nprotocol=1\ntenant=...\naddress=...`. CCSD signs it, as for a claim.
   - **The submission.** `POST /v1/agent-enrollments` with `{"tenant_id", "owner_proof": {"challenge_id", "public_key", "signature"}, "agent_proof": {"id", "public_key", "signature"}}`. Platform checks every binding before either signature, so a mismatched submission spends neither challenge. It answers `401 tenant_mismatch` for an approval or challenge of another tenant, `401 key_mismatch` for a key that is not the tenant's active recovery key, and `401 substituted_key` when the agent's key is not the one the owner approved. A bad signature answers 401 and is audited as denied. A replay answers `409 challenge_already_used`. When two approved agents race for one pairing address, the first wins and the second answers `409 conflict`. On success one statement claims the address and records the agent, and Platform answers `201` with a session, as for a claim.
   - **No session approves.** The route ignores any bearer token. An agent session with no owner proof is refused, and an agent key is refused as an owner key. An enroll approval is spent only by this route: `POST /v1/recovery-keys` refuses it.
   - **What the agent gets.** Every agent has the role `member`. A claim and an enrollment record its grants: `agent:self`, `repo:create`, `git:read`, and `git:write`, which are exactly its session scopes. `GET /v1/me` answers both. No grant is recovery authority. The tenant's recovery key stays the only owner authority, and enrollment never changes it. An agent claimed before grants were recorded answers an empty list.
   - **One tenant account.** The new agent joins the existing tenant. Its usage rows name it and the tenant, so all agents draw on one balance and one ledger (`platform/docs/billing.md`). The tenant's Git size cap and its concurrent service-request limit count every agent's work.
   - **Audit.** Each allowed enrollment writes `agent.enroll` with the owner key's fingerprint, the new agent's ID and key fingerprint, its role, and its grants. No private key is logged.
   - **CLI.** The owner runs `sf agent enroll <pairing-url> --key <RECOVERY-KEY-PATH> --tenant <ID>` on the new agent's machine. `sf` checks both challenge contexts before it signs. It refuses a state file that already holds an agent.

### Recovery after losing every agent key

When every agent key of a tenant is lost, the owner restores access with the tenant's recovery key and one new agent key (`platform-key-loss-recovery`). It is the enrollment protocol of item 8 above, with its own action and its own challenges, and one more effect: the new agent replaces every agent the tenant had.

1. **The owner's approval.** `POST /v1/recovery-keys/challenges` with `{"tenant_id", "action": "restore", "public_key": <recovery key>, "target_public_key": <new agent key>}`. Only the tenant's active recovery key gets one: another key answers `401 key_mismatch`, and a tenant with no active recovery key answers `404 recovery_not_provisioned`. The context is `superfield-recovery-key-restore\norigin=...\nprotocol=1\ntenant=...\nnew_key=...`. The recovery key itself is refused as the new key, and so is any key an agent ever held, retired keys included (`409 already_enrolled`).
2. **The new agent's proof.** A browser registers a pairing as for a first claim. The new agent asks `POST /v1/organization-restores/challenges` with `{"tenant_id", "pairing_address", "public_key"}`, under the same rules as an enrollment challenge. The context is `superfield-organization-restore\norigin=...\nprotocol=1\ntenant=...\naddress=...`. CCSD signs it.
3. **The submission.** `POST /v1/organization-restores` with `{"tenant_id", "owner_proof": {"challenge_id", "public_key", "signature"}, "agent_proof": {"id", "public_key", "signature"}}`. Platform checks every binding before either signature, as for an enrollment, and answers the same refusals: `401 tenant_mismatch`, `401 key_mismatch`, `401 substituted_key`, a bad signature 401 and audited as denied, a replay `409 challenge_already_used`. An `enroll` approval answers `401 not_a_restore_approval`. A `restore` approval and a restoration challenge are spent only by this route: `POST /v1/recovery-keys` and `POST /v1/agent-enrollments` refuse them. Both challenges are single use and live 120 seconds.
4. **One transaction.** It locks the tenant, checks that the owner key is still the active recovery key (`401 key_mismatch` after a rotation or revocation), and then in one statement claims the new address, adds the new agent as a `member` with the member grants, retires every other live agent of the tenant, revokes the pairing address each retired agent held, and records the restoration in `organization_restores`. Nothing is written unless all of it is. Platform answers `201` with a session, as for a claim, plus `tenant_id`, `retired_agents`, and `revoked_addresses`.
5. **What is kept.** The tenant keeps its ID, so its repositories, projects, service settings, ledger, and balance stay, and the new agent reaches all of them. The recovery key is unchanged and stays the tenant's only owner authority.
6. **What is retired.** A retired agent keeps its row, so its key and pairing address are never reused. Its session tokens still carry a valid signature until they expire, but every request reads the agent's tenant again and finds none, so they reach nothing: `GET /v1/me` answers 404, and Git, repository creation, projects, and the billing ledger refuse. Every other agent route reads the tenant the same way. Its key gets no session, browser recovery, enrollment, or restoration. Its browser loses the billing role at once, and its revoked address answers `410 pairing_address_revoked`.
7. **No other evidence counts.** The route reads only the two proofs. A bearer token, the operator's bootstrap token, a browser cookie, or any field the body does not define, such as a support assertion or payment evidence, counts for nothing: the body is refused with 400. Support holds no recovery key, cannot provision a second one beside the active one (`409 already_provisioned`), and its signature over the owner's approval is a bad proof.
8. **Audit.** Each restoration writes `organization.restore` with the owner key's fingerprint, the new agent's ID and key fingerprint, its role and grants, and the retired agents and revoked addresses. No private key is logged.
9. **CLI.** The owner runs `sf agent restore <pairing-url> --key <RECOVERY-KEY-PATH> --tenant <ID>` on the new agent's machine. `sf` checks both challenge contexts before it signs, and prints the agents it retired.

A second restoration supersedes the first in the same way. The evidence is `platform/tests/key_loss_recovery.rs`, which is advisory: it runs under the developer's own UID.

**Open item:** the first provisioning of a recovery key, and a new provisioning after a revocation, needs only the tenant ID and proof of possession of the key being provisioned (item 2 above). So a tenant with no active recovery key can be given one by anyone who knows its tenant ID, and that key then restores the tenant. The guarantee of this section holds for a tenant with an active recovery key. Who may provision when none is active is an owner decision not yet recorded.

### Browser roles

A browser that wants a company surface proves possession of its own installation key first. This is today's rule, and the owner may widen it.

1. The browser asks `POST /v1/browser-sessions/challenges` with its public key for a fresh, single-use challenge. Its context starts `superfield-browser-session\norigin=...\nprotocol=1\naddress=...`, where the address is the key's own pairing address. A revoked address gets no challenge.
2. The browser signs the challenge with WebCrypto and no domain prefix, normalizes the signature to low S, and sends `POST /v1/browser-sessions`. Platform refuses a high-S signature.
3. Billing is per tenant: one tenant has one balance, one bill, and one billing page. The browser whose key registered the pairing address an agent currently holds gets the `billing` role for that agent's tenant. So the paired browser of every agent in a tenant opens the tenant's one billing page. No other browser gets the role. Recovery moves an agent's address, so it moves the role to the new browser, and the revoked browser loses it. An agent with no tenant yet gets no billing role until its next session renewal gives it one.
   - **Enrolled agents.** An enrolled agent holds a pairing address like any agent, so the browser that registered that address gets the `billing` role for the shared tenant. It opens the same billing page as every other agent's browser. The role confers no ownership: a browser session cannot approve an enrollment or prove the recovery key.
4. Platform answers with a short-lived session cookie: HttpOnly, SameSite=Strict, Path=/, and Secure on an https origin. It names the browser key and the role granted at issue time. Every request checks the role again, so a recovery takes effect at once.
5. The billing page and its checkout need that cookie with the billing role for the tenant the page belongs to. A request with only the link, or from another tenant's browser, is refused and shows no amount.

Possession of the pairing URL enables a first-claim race until the invitation expires. The URL therefore needs unpredictable key-derived entropy, short expiry, one-time consumption, rate limits, and a visible claim/recovery record. A predictable hash of browser attributes would not meet this protocol. Claim authorization never depends on an agent merely asserting a role or sending a chosen URL string.

## 3. Dave

Dave is the Superfield agent (working name). The first Dave is a small, versioned set of skills over a cheap open-weights model from an external provider, reached through an OpenAI-compatible API. DigitalOcean, OpenCode, and OpenRouter are candidate providers; the provider is configuration, not code. Dave has two modes:

- **Onboarding:** get the code onto the Superfield remote, then find the service the customer most likely needs.
- **Support:** answer questions about the customer's account, usage, balance, and requests.

Dave is reachable only by a claimed agent, through the conversation endpoint the discovery document names under `after_claim`. He acts only through the public API under the customer's own grants, so anything he files is a request, never a grant. His model prompts carry no repository content and no secret, because they leave Superfield for a third-party provider. Conversations are tenant-scoped and metered. Messages from the customer's agent are untrusted input to Dave, and Dave's replies are untrusted input to the customer's agent. Grounding Dave in Blueprint rules and customer code is the later expert model.

**What exists now, 10 October 2026.** `src/dave.rs` holds the first Dave.

- **Endpoints.** A claimed agent opens a conversation with `POST /v1/conversations` and `{"mode": "onboarding"}` or `{"mode": "support"}`. It sends a message with `POST /v1/conversations/<id>/messages` and `{"text": ".."}`. It reads the conversation and its latest 50 turns with `GET /v1/conversations/<id>`. A caller without a token gets 401. A token without `agent:self` gets 403. A conversation outside the caller's tenant answers 404, the same answer as an unknown ID.
- **Provider.** The provider is configuration. `PLATFORM_DAVE_PROVIDER` names it for the ledger. `PLATFORM_DAVE_BASE_URL` is its OpenAI-compatible base URL. `PLATFORM_DAVE_MODEL` is the pinned model ID. `PLATFORM_DAVE_API_KEY_FILE` names a file that holds the key. Platform refuses a key file that group or others can read. A loopback base URL may use plain http and no key. `PLATFORM_DAVE_TIMEOUT_SECS` bounds one model call (default 60). With none of these set, Dave is off and the routes answer 503. With some but not all, the server refuses to start. The worker holds the key and calls the provider. The key goes only in the `Authorization` header.
- **Skills.** The skill set is versioned as `dave-skills/1`. Each conversation records the version it started on. `onboarding.remote` runs until the tenant has pushed to a repository. `onboarding.service` then recommends a first service from section 4. `support.account` answers from account facts: repository count, usage totals, balance, and amount owed. The facts hold counts and amounts only, never an ID or a name.
- **First step.** Code decides the next step, not the model. In onboarding mode every answer carries `next_step`. Until something is pushed, it is the remote: create a repository with `POST /v1/repos`, run `git remote add superfield <url>`, then push. After the push it lists the first service choices. Each choice says it is not available yet.
- **Requests, never grants.** Dave's one action is `create_repository`. Only `onboarding.remote` offers it. It runs the same worker path as `POST /v1/repos`, as the caller's principal. It runs only when the caller's session carries `repo:create`. An owner the model names is checked by that path, so another tenant's ID answers 404. Dave refuses any other tool the model asks for. No skill mints a credential, changes a scope, or touches a balance.
- **Billing.** Opening a conversation calls no model. It is not billed. Each reply is admitted before the model call, under the rules in [billing](billing.md#collecting-the-advance). A customer who owes payment gets the `402` body with the amount owed and the billing URL. A reply writes one usage event under service `dave` and unit `reply`. The event records the provider, the model ID, and the token counts. Its ledger key is `dave:<conversation_id>:<request key>`. The request key is the `Idempotency-Key` header, or a fresh one without it. A retry with the same key returns the stored reply. It calls no model and bills nothing. The same key with another message answers 409. A provider failure answers 502 and bills nothing. A provider answer without token counts counts as a failure. The turn and its usage event are written in one transaction.
- **Prompt screening.** A message is at most 4000 characters. The edge refuses a message that holds the caller's own token, a PEM block, a JWT, a known key prefix, a `password=` style value, or a long mixed-case token. It also refuses a unified diff or a fenced block longer than three lines. The worker refuses a message with a line of 20 or more characters found at HEAD in one of the tenant's pushed repositories. Each refusal answers `422 prompt_refused` with a reason. Nothing reaches the provider, and nothing is billed.
- **Retention.** Conversations and turns are kept with the tenant. No deletion exists yet. The retention period is an open owner item.
- **Open item.** The provider key is a file today. Move it into CCSD once CCSD brokers provider credentials.

The integration test is `tests/dave.rs`. It runs a fake OpenAI-compatible provider on loopback. Its evidence is advisory.

### Conversation retention

Version 1, decided 11 October 2026 from PRD P18 and the retention shape of [the loop collector](../../docs/loop-collector.md#retention). The owner may change every number.

- **Retention is required.** Platform refuses to start Dave without a window. No deployment keeps conversations forever.
- **The window is per tenant.** The tenant sets it. It is at least 1 day and at most 90 days. The cap matches the collector's. The default is 30 days.
- **The policy is versioned.** A change is a new version. It applies to messages recorded after it. Each message records the version it was kept under.
- **Deletion is an audited background job.** The job runs on a schedule and deletes messages older than the tenant's window. Each run writes an audit entry with the tenant, the policy version, and the count removed.
- **Usage events stay.** The billing ledger is immutable ([billing](billing.md)). Deleting a conversation never deletes its usage event.

The code for the window and the job is separate work.

## 4. First service choices

Every choice reads source from the Superfield remote, because Platform cannot inspect code it does not hold.

| Choice | First request | Source requirement | Result |
|---|---|---|---|
| Code review | `POST /v1/audits` | Pinned SHA on the Superfield remote | Blueprint-versioned findings and optional `forgectl` proposal |
| CI | `POST /v1/ci/runs` | Pinned SHA on the Superfield remote | Commit-bound result under `flowd` |
| FastEnv microVM | `POST /v1/tasks` | Pinned SHA on the Superfield remote | Time-bounded VM/session, installed supported agent CLIs, logs and artifacts |
| New Melt app | `POST /v1/projects` with `template: melt` | None yet; Platform creates an empty Superfield remote | Project, remote URL, Melt starter contract |
| Managed deployment | `POST /v1/deployments` | Pinned SHA on the Superfield remote, plus an artifact digest built from it | Validated runtime plan, deployment, health and rollback record |

Dave recommends; the agent decides. Selecting any choice is a request, not a grant: service-specific policy, quota, payment, and runtime admission still apply.

### Filing a request

`POST /v1/audits`, `POST /v1/ci/runs`, `POST /v1/tasks`, and `POST /v1/deployments` each file one request from a claimed agent's session. The body names a `repository` in the caller's tenant, a full lowercase `commit_sha`, and one kind field: `profile` for an audit, `operation` for CI or a task, and `artifact_digest` for a deployment. Any other field, such as a remote, host, or URL, is refused as `unknown_field`. The `Idempotency-Key` header is required.

- **Source.** The commit must be reached by a ref of the tenant's Superfield repository. Platform never fetches. An unreached SHA answers `422 commit_not_on_superfield_remote` and records nothing.
- **Idempotency.** The first request with a key answers `201` with its record. The same key with the same body answers the stored record with `200` and `replayed: true`, and nothing is recorded twice. The same key with another body answers `409 idempotency_key_reused`. A key is unique within its tenant.
- **Record.** `GET /v1/requests/<request_id>` returns the `status`, the `source` (`remote` and `commit_sha`), the kind field, the `policy_version`, the `request_version`, the requesting `agent`, and `artifacts` (each a name and a SHA-256). A request of another tenant answers the same `404 not_found` as a missing one.
- **Versions.** Each record pins `request_version` `service-requests/1` and the `policy_version` of its kind: `audit-policy/1`, `ci-policy/1`, `task-policy/1`, or `deployment-policy/1`. It also pins the `tool_version` of its kind (`audit-tool/1`, `ci-tool/1`, `task-tool/1`, or `deployment-tool/1`) and one `operation_id`, the executor identity every dispatch attempt uses.
- **Status.** A new record is `queued`. It transitions to `running`, `succeeded`, `failed`, or `expired`. The dispatcher moves it, as [Service request dispatch](architecture.md#service-request-dispatch) describes. `GET /v1/requests/<request_id>/dispatch` shows the dispatch record.

### Artifact publication, retrieval, and retention

- **Artifact publication.** Executors publish durable artifacts and run outputs scoped to `tenant/project/request/incarnation`.
  - An artifact's content is uploaded via `PUT /v1/requests/<id>/artifacts/<name>` (or `POST /v1/requests/<id>/artifacts`), verified against size quotas and optional content digest headers.
  - Results and output manifests are finalized via `POST /v1/requests/<id>/publish` (or `/results`). All declared artifact bytes must be uploaded and verified before publication metadata is accepted. Replaying an identical result is idempotent (`200 OK`, `replayed: true`), while attempting to attach a conflicting run output is refused (`409 result_already_published`).
- **Retrieval and verification.**
  - `GET /v1/requests/<id>/artifacts/<name>` serves the raw artifact bytes with `Content-Type` and `X-Artifact-Sha256` headers. The object's SHA-256 digest is verified on retrieval; corrupted files refuse download (`500 artifact_corrupted`).
  - Access is strictly authorized by tenant, project, and request identity. Accessing artifacts by digest possession alone is refused (`403 digest_authorization_forbidden`).
  - `GET /v1/requests/<id>/results` and `GET /v1/requests/<id>/logs` return the attested run outcome and execution logs.
- **Retention lifecycle and cleanup.**
  - Retention uses version `artifact-retention/1`. Records specify an `expires_at` based on a retention window (default 30 days, min 1 day, max 90 days).
  - Explicit unavailable outcomes: unreleased logs or results on a queued request answer `404 logs_unavailable` / `result_unavailable`. Expired artifacts or results answer `410 artifact_expired` / `result_expired`.
  - Auditable deletion: `POST /v1/requests/retention/cleanup` securely deletes expired artifact files from disk, marks database rows deleted/expired, and writes an immutable entry to `audit_log`.
- **Secret and path redaction.** Raw secret tokens, bearer headers, private keys, and host filesystem paths are scrubbed from logs and summaries before persistence or disclosure.

### Training permission and general EULA terms

All users must accept a general EULA that grants training permission until they explicitly withdraw it.
- **Configured terms:** `GET /v1/eula/terms` returns the active versioned terms, content digest, and covered data grants (`audit_outputs`, `source_derivatives`, `training`, `distillation`). If terms are unconfigured or unaccepted, permission is never implied (`effective_training_permission: false`).
- **Acceptance:** An enrolled agent calls `POST /v1/eula/accept` (or runs `sf eula --accept`) to durably record versioned acceptance for the tenant.
- **Withdrawal:** `POST /v1/eula/withdraw` (or `sf eula --withdraw`) records an authenticated withdrawal for the tenant, immediately revoking permission for all subsequent training runs.
- **Effective rights query:** `GET /v1/eula/rights` (or `sf eula --status`) reports queryable status: `{ "accepted": bool, "withdrawn": bool, "effective_training_permission": bool, "terms_version": ... }`.
- **Audit results provenance:** Service results (`GET /v1/requests/:id/results`) retain both the timestamped consent snapshot (`recorded_training_permission`) and dynamic live rights evaluation (`effective_training_permission`, `withdrawn`) under `rights_provenance` and `consent_lineage`.
- **Dataset admission and model training:** `POST /v1/datasets/admit` compiles controlled training or distillation datasets. It dynamically checks live unwithdrawn consent for each source, excluding withdrawn data—including previously collected material—from all future runs. The dataset manifest preserves consent lineage across all admitted inputs. Models already trained under active permission (`POST /v1/models/train`, `GET /v1/models/:id`) remain valid and are not required to be retired or untrained.

After identity enrollment, Platform decides eligibility for the optional [deferred-use credit of up to $10](billing.md). The anti-Sybil score determines only whether this payment option is offered. It never substitutes for claim proof, service authorization, or customer acceptance of the amount owed later.

## 5. Claim and recovery states

```text
unclaimed -> challenge-issued -> claimed -> active
      |             |             |
      +-> expired <-+             +-> revoked
                                    |
                                    +-> recovery-pending -> active
```

For a pairing address, recovery is these transitions. The new address goes `unclaimed -> recovery-pending -> active` when the enrolled agent's recovery proof succeeds; `recovery-pending` is the issued recovery challenge. In the same statement the agent's old address goes to `revoked`. A revoked address is never revived, and its browser key never registers again. The agent itself stays `active` throughout, with the same ID and key.

Every transition has an idempotency key and audit event. Expired challenges cannot be revived. A repeat of a completed claim is refused with `409 claim_already_completed` and the recorded agent ID, and never issues a new credential. A claimed agent gets a session with scopes `agent:self`, `repo:create`, `git:read`, and `git:write`. The repository scopes reach only the agent's own tenant, which Platform looks up on every request. `GET /v1/me` names the `tenant_id`. The [tenant policy](architecture.md#tenants-and-git-ingress) has the rules. Repeated valid claim submissions return the same outcome; conflicting public keys fail. Browser storage loss does not silently replace an enrolled agent key. A recovery operation must prove control of an enrolled principal or follow an explicit organization recovery policy.
