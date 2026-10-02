# Agent-first onboarding protocol

**Status:** proposed contract, with one piece live. The development edge serves the origin-level discovery document at `GET /.well-known/superfield-agent.json` without authentication. It is the static, versioned file [`contracts/agent-discovery.v1.json`](../contracts/agent-discovery.v1.json), compiled into the binary and served byte for byte. It names the claim endpoints, the key requirements, and `"available": false` for claims, because the claim routes, the pairing page, and a Superfield CLI are not implemented yet. CCSD currently has design and workspace scaffolding, not a released key service. The rest of this document defines the implementation target without claiming those pieces exist.

## 1. Browser rendezvous

`GET https://app.superfield.co/` opens a minimal bootstrap page. It creates or reloads a non-extractable browser installation key, persists it with browser storage, computes `SHA-256` over the canonical public key encoding, and redirects to `https://app.superfield.co/<fingerprint>`. This is a deterministic **fingerprint of the browser installation key**. Web browsers do not expose a stable hardware identity; user-agent strings, screen sizes, and similar device properties are neither reliable nor suitable as account credentials. Clearing browser storage creates a new fingerprint and starts recovery/re-enrollment.

The visible page at `/<fingerprint>` contains only:

> No humans allowed: point your agent to this page.

The HTML embeds an `application/json` discovery document and advertises the same versioned document through a `Link` header and `GET /.well-known/superfield-agent.json`. The document contains the pairing URL, supported protocol version, installation instructions for a signed CLI release, release verification metadata, and the next safe API operations. It contains **no private key or long-lived bearer token**. A CLI or agent can fetch JSON by content negotiation without parsing the visible HTML.

The served origin-level document is [`contracts/agent-discovery.v1.json`](../contracts/agent-discovery.v1.json). Its paths are relative to the serving origin, and `claim.available` says whether the claim routes are live. An illustrative per-pairing payload is in [`contracts/agent-discovery.example.json`](../contracts/agent-discovery.example.json). Its URLs define the proposed API shape; they are not live endpoints yet. The document served for a real pairing address substitutes the actual fingerprint and expiry.

The fingerprint is a high-entropy **pairing address**, not authorization after enrollment. Its stability is scoped to one browser installation. It may be shared intentionally with the local agent, so logs and analytics must treat it as sensitive pairing metadata. An unclaimed address expires; a claim consumes its one-time invitation. A recovery flow binds a new browser installation to an existing organization using its enrolled CCSD identity.

## 2. CLI and key claim

1. The agent obtains the CLI from a versioned release manifest. It verifies the artifact digest and signature before execution. The discovery document names allowed platforms and the minimum CLI/protocol versions.
2. The CLI asks the local CCSD broker to create or select a minimal non-exportable agent keypair. The private key stays under CCSD policy. A development implementation may use a clearly labeled weaker local key store until CCSD provides this operation; it cannot call that path CCSD-backed.
3. The CLI sends the public key and pairing address to `POST /v1/claims/challenges`. Platform returns a short-lived nonce, claim ID, expiry, and the exact bytes to sign. The challenge binds origin, protocol version, pairing address, public key, and claim ID.
4. CCSD signs the challenge for the CLI. `POST /v1/claims` carries the claim ID, public key, and signature. Platform atomically verifies freshness, one-time use, pairing status, and proof of possession; it records the agent principal and issues a short-lived, scoped session credential.
5. The agent fetches `GET /v1/me` and `GET /v1/catalog` to learn its organization, allowed services, API schemas, and UI vocabulary. It asks the principal which of the four first actions to perform if intent is not already known.

The browser installation and the local agent are two enrolled devices with different public-key fingerprints. Once the agent has claimed the address, a browser that wants to display a company surface signs its own fresh session challenge. The enrolled agent or organization policy assigns that browser an audience role. This separates pairing from ongoing access: knowing `/<fingerprint>` cannot open a private dashboard or invoke an action.

Possession of the pairing URL enables a first-claim race until the invitation expires. The URL therefore needs unpredictable key-derived entropy, short expiry, one-time consumption, rate limits, and a visible claim/recovery record. A predictable hash of browser attributes would not meet this protocol. Claim authorization never depends on an agent merely asserting a role or sending a chosen URL string.

## 3. First service choices

| Choice | First request | Source requirement | Result |
|---|---|---|---|
| Code review | `POST /v1/audits` | Connected repo and pinned SHA, or an authorized uploaded snapshot | Blueprint-versioned findings and optional `forgectl` proposal |
| FastEnv microVM | `POST /v1/tasks` | Optional source snapshot | Time-bounded VM/session, installed supported agent CLIs, logs and artifacts |
| New Melt app | `POST /v1/projects` with `template: melt` | None; Platform creates an empty Git remote | Project, remote URL, Melt starter contract |
| Deploy existing app | `POST /v1/deployments` | Artifact digest or connected source | Validated runtime plan, deployment, health and rollback record |

The catalog may also offer standalone CI. Selecting any choice is a request, not a grant: service-specific policy, quota, payment, and runtime admission still apply.

After identity enrollment, the agent may check eligibility for the optional [$10 deferred-use credit](billing.md). Fingerprint quality determines only whether this payment option is offered. It never substitutes for claim proof, service authorization, or customer acceptance of the amount owed later.

## 4. Claim and recovery states

```text
unclaimed -> challenge-issued -> claimed -> active
      |             |             |
      +-> expired <-+             +-> revoked
                                    |
                                    +-> recovery-pending -> active
```

Every transition has an idempotency key and audit event. Expired challenges cannot be revived. Repeated valid claim submissions return the same outcome; conflicting public keys fail. Browser storage loss does not silently replace an enrolled agent key. A recovery operation must prove control of an enrolled principal or follow an explicit organization recovery policy.
