# ADR 0002: Provider credentials and broker trust

**Status:** Proposed — provider sandbox validation pending.
**Date:** 2026-09-28
**Scope:** [PRD P1–P3](../prd.md), review findings 4 and 9.

## Context

The core cannot both avoid networking/vendor parsing and directly run arbitrary provider mint APIs. Provider TTL and revocation semantics also differ from a local lease. An application JWT may authorize more than a particular installation-token request.

## Decision

Separate a trusted provider broker from disposable execution guards. Core retains root key material and offers only typed, policy-checked provider authentication operations tied to a durable mint intent. The broker handles TLS/SDK/JSON and transient provider authorization; it receives no KEK. It is in the trusted computing base because provider authentication and response interpretation can exceed one lease's authority. Isolate brokers by provider identity/UID, with fixed endpoints and constrained upstream accounts. A generic arbitrary signing endpoint is forbidden.

Proposed conceptual adapter contract (not an implemented Rust API):

- `capabilities(identity)` returns supported scopes, minimum/maximum lifetime, revocation mode, rotation support, and authentication authority.
- `mint(intent)` takes operation ID, configured identity, normalized requested scope, requested upstream lifetime, and deadline; returns secret bytes in a protected buffer, actual expiry/scope, provider handle, and assurance about scope validation.
- `revoke(handle, operation_id)` returns confirmed, pending, unsupported, or failed, including provider propagation limits.
- `inspect(handle)` reconciles ambiguous outcomes where supported.
- `stage_rotation`, `canary`, `retire` are optional capabilities with explicit unsupported errors.

Calls have bounded timeouts and cancellation. Never put secrets in Debug/Display/error text. No shared mutable SDK client may bypass per-identity limits. Idempotency applies only where the provider supports it; non-idempotent mint timeouts produce an unknown outcome and maximum possible exposure window. Core validates normalized broker results against the reserved intent, but cannot independently prove a lying broker's upstream claims; sandbox conformance and broker trust are necessary.

| Reference adapter | Authentication boundary | Expiry and revocation |
|---|---|---|
| GitHub App installation token | Core signs a bounded App JWT; trusted broker exchanges it for selected installation/repository permissions. The App JWT itself has broader mint authority than the returned token. | Installation tokens expire after one hour; record provider response expiry. Requesting a five-minute local lease does not shorten upstream token validity. Implement provider token revocation and report outcome. |
| AWS STS AssumeRole | Core constructs/signs only the configured STS request; broker transports it. Role/session policy constrains resulting permissions. Do not expose a general AWS request signer. | AssumeRole supports a minimum 900-second duration. Treat individual immediate revocation as unsupported unless a tested adapter demonstrates otherwise; broader provider controls may affect multiple sessions. |

Use GitHub App as the first real proxy integration and AWS STS as the second contract validation. An AWS execution path additionally needs a separately validated SigV4 injection adapter; generic header injection is not sufficient. SSH certificates and database users are later adapters, not claimed support.

For both adapters, store `local_expires_at` and `provider_expires_at` separately. Local default lease is five minutes, but policy must explicitly allow the provider exposure window (e.g. one hour for the GitHub reference path). If it does not, reject issuance rather than truncate reported expiry. Local revocation immediately denies subsequent managed authorization; it does not assert that a copied token is invalid upstream. Guard exit requests revocation, while provider status and residual expiry remain visible.

## Consequences and alternatives

This expands trust beyond the sealed core, explicitly replacing the original claim that all network-facing processes hold only narrow leases. Putting SDKs in core would instead enlarge core's parser/network surface. Unconstrained signing or giving roots to disposable guards would defeat the boundary. Providers without constrained expiring derivatives have issuance capability `static`; their production path is the brokered-static mode of [ADR 0008](0008-brokered-static-credentials.md) (adversarial finding AR-02), never a relabeled Tier 1 derivative.

## Validation

Mock fixtures for shape/error handling plus live sandbox tests for both providers: allowed scope, escalation refusal, provider TTL, expiry, duplicate/ambiguous mint, provider revocation, core audit before release, and no root exposure to execution guards. Demonstrate the broker's broader authority in the threat model rather than assuming away that risk.

## Implementation status (25 October 2026)

Library only, in `ccsd/crates/core/src/provider.rs` and `provider_ops.rs`, with no wire message. This ADR stays Proposed. Evidence is developer-host unit evidence against a local fake provider: no real provider, no network, no real credential and no provider sandbox was used. Nothing here shows that GitHub or AWS behaves as the fixture does.

Implemented: the adapter trait (`capabilities`, `mint`, `revoke`), the typed intent and the secret-free report, the response validator, the two-phase `begin_mint` and `complete_mint` with the intent journaled and audited before any provider call, separate local and provider expiry, a bounded mint deadline, the unknown-outcome state with no blind retry, and revocation orders with `Confirmed`, `Pending`, `Unsupported` and `Failed` outcomes. The architecture's capability and refusal matrix lists each refusal.

Not implemented, and not claimed: `stage_rotation`, `canary` and `retire`, and live sandbox runs for either provider. The GitHub adapter was later built against a fixture (see the provider wire section below), and its App JWT signer is core's operation (see "App JWT signer" below). A real sandbox App credential does not exist in this repository. The validation list above stays open for the live provider cases.

The defeat run `defeat_run_without_the_response_validator_unsafe_issuance_goes_through` removes the validator and shows a broader scope and a longer expiry accepted. `a_lying_provider_is_detected_and_its_credential_revoked` shows the same lies rejected.

## Provider wire, 14 November 2026 (`ccsd-m2-deliverables-without-real-provider-evidence`)

The owner delegated the wire shape. It is the smallest shape the library already implies, and it is provider-neutral. Message types 76 to 85 (`ccsd-protocol`) carry `begin_mint` (76, answered by the intent in 77), `complete_mint` (78, answered by the verdict in 79), `pending_revocations` (80, answered by 81), `record_revoke` (82), `request_revoke` (83) and the lease list (84, answered by 85). The broker is the connection's kernel peer UID and is never a field. No message has a field for a credential, a provider handle or a provider-specific body: a broker reports the digest of its handle, the granted scopes, the provider's expiry and its scope assurance. A GitHub App, an AWS STS role and a fixture therefore use the same messages, and the only provider-specific code is a `ProviderAdapter` in the broker process (`provider_client.rs` is the broker's client). Unknown outcome, assurance or revocation codes are refused, never defaulted. A lease list holds at most 256 entries and a longer one is malformed. A caller sees only the leases of its own sessions, the leases its broker holds, or every lease when it is a responder or an administrator. `ccsd-ctl provider leases` prints the provider's own expiry beside the local one and `non_revocable_copy=true` where a copy outlives revocation. The mapping is in `provider_wire.rs`. Tests: `provider_wire_tests.rs` (real daemon on a socket, fixture provider) and the protocol round trip. No real provider was used.

## GitHub App adapter, 14 November 2026 (`ccsd-m2-deliverables-without-real-provider-evidence`)

`ccsd/crates/core/src/provider_github.rs` is a `ProviderAdapter` for the installation-token path, built against the provider wire above and a fixture GitHub App server (`provider_github_tests.rs`). It stays inside the owner's rule that real GitHub evidence belongs to `ccsd-m2-working-execution-path`: it uses no real host, key or installation. GitHub fixes a token's lifetime at one hour, so the adapter's capability window is exactly 3600 seconds and a policy must name that window explicitly (`max_upstream_lifetime_secs`), or core refuses the issuance rather than truncate the expiry. The App JWT signer and the HTTP transport are traits. The real RS256 signer remains core's typed operation and is not built.

## Inspect reconciliation, 16 November 2026 (`ccsd-m2-provider-inspect-reconciliation`)

`ProviderAdapter::inspect(operation_id)` answers issued (a handle the broker keeps, and the provider's expiry), not issued, unknown or unsupported (the default). After an ambiguous mint the broker calls it and reports through wire types 100 and 101 (`ProviderInspectReport`, `ProviderInspectVerdict`), with a digest only. Core (`Runtime::record_inspect`) accepts a report only from the lease's broker, only for a lease still `unknown` with no credential known. A credential found is journaled by digest and expiry as a second `ProviderMintOutcome`, ordered revoked, and the session stays blocked until the revoke is confirmed. A not-issued answer closes the exposure. A report that learned nothing changes nothing. Evidence is advisory: the fixture GitHub App server only, one host UID. Real GitHub has no operation lookup, so the adapter reports unknown against it.

## Primary references

- [GitHub installation token generation and expiry](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-an-installation-access-token-for-a-github-app)
- [AWS AssumeRole duration and session policy](https://docs.aws.amazon.com/STS/latest/APIReference/API_AssumeRole.html)

## App JWT signer, 15 November 2026 (`ccsd-m2-github-app-rs256-signer`)

Core signs the GitHub App JWT as a typed operation, so the provider broker never holds the App key. Wire: `AppJwtSign` (type 98, body `[path, signing_input]`) answered by `AppJwtSignature` (type 99, body `[signature]`). Code: `ccsd/crates/core/src/app_jwt.rs`, `Runtime::sign_app_jwt`, and `CoreAppSigner` in `provider_client.rs`.

**The key.** An administrator imports a vault entry under the reserved provider identity `ccsd-app-key.<identity>`, where `<identity>` is the identity a broker UID is configured for. The value is the App id (eight big-endian bytes) and the key as RSA PKCS#8 DER of 2048 to 8192 bits. The import is refused unless the value parses. The entry is sealed like any vault entry. No broker, static, environment, verifier or hash release serves it, and no operation returns it. Core imports a key and does not generate one, because `ring` cannot create RSA keys.

**What core signs.** Only RSASSA-PKCS1-v1_5 with SHA-256 over an input that is exactly two base64url segments: a header with `alg` `RS256` (and `typ` `JWT` when present) and no other field, and a payload with exactly the integer claims `iat`, `exp` and `iss`. It refuses extra, missing or duplicate fields and a non-object segment. It signs only when `iss` equals the stored App id, `exp` is after `iat` and at most 600 seconds after it, `exp` is after now and at most 600 seconds after now, and `iat` is not in the future. The authority is the peer's kernel UID, which must be a configured broker, and a mint in progress: a journaled, unexpired mint intent for that UID (`begin_mint`). Typed policy is not consulted. The audit record (`AppJwtSign`, action 28, `detail` the SHA-256 of the signing input) is durable before the signature leaves core. Refusals have codes 64 to 69 (`NotAppJwt`, `WrongApp`, `BadLifetime`, `NoKey`, `NoMintInProgress`, `BadKey`), and a peer that is not a broker gets `Unauthorized`.

**Buy versus build.** Recorded in `docs/engineering-strategy.md`, "Buy versus build", entry of 15 November 2026. The signature is `ring`, already in the tree under rustls. The `rsa` crate is refused because of RUSTSEC-2023-0071.

**Evidence, advisory.** Unit tests with a test RSA key (`app_jwt_tests.rs`) and the real `ccsd-provider-broker` binary against the fixture GitHub App server, whose verifier checks the RS256 signature with the key's public half (`tests/provider_broker_process.rs`). Defeat runs: a JWT signed with another key is rejected by the fixture, and with the input check turned off core signs junk. Not proven: a real GitHub App, a real key, GitHub accepting the JWT, the broker under a separate UID, side-channel resistance of `ring`, and operator tooling to build the key value.

## AWS STS adapter (fixture only)

`ccsd/crates/core/src/provider_aws_sts.rs` is a `ProviderAdapter` for AssumeRole, proven against an in-process fixture STS (`provider_aws_sts_tests.rs`). Its capabilities say `RevocationMode::Unsupported` with a 900 second minimum, and `revoke` sends nothing and reports `Unsupported`, so a lease is never revoked and keeps `non_revocable_copy`. STS reports no granted actions, so the adapter sends a session policy of the scopes inside the role's ceiling and reports `Verified` only when STS says a policy was packed. A scope outside the ceiling is dropped and the grant is narrower. Core's `validate_report` rejects a broader grant, a longer session and an unverified one. Not proven: a real AWS account, real STS wire behavior, SigV4 (the signer is a trait, and core's typed signing operation of this ADR is not built), the wire path through core with this adapter, and any `inspect` of a lost session.
