# CCSD architecture

**Status:** proposed implementation baseline, 28 September 2026. Existing Rust crates are stubs. This document specifies responsibilities and invariants; [ADRs](adr/README.md) detail protocols and [the plan](plan.md) defines delivery gates.

## 1. Boundaries and processes

All components described here are part of the CCSD distribution and administrative interface. The proxy, provider broker, vault and execution integration are CCSD-owned capabilities; no required iron-proxy, Bitwarden or external credential-management service is introduced. Protocol/provider adapters share core authorization, shard binding, audit and lifecycle contracts. Extensibility spans HTTP, database, SSH and typed signing rather than a fixed set of HTTP providers. Normal libraries and target-service APIs remain permissible dependencies.

One distribution launches multiple processes. There is one authoritative writer per store; no active-active core or shared-store failover is promised.

```mermaid
flowchart TD
    CLI[CLI / local caller] --> Core[Core: policy, state, crypto, audit]
    Core --> Store[Encrypted store and durable journal]
    Core --> Broker[Trusted provider broker]
    Broker --> Provider[Provider API]
    Core --> Exec[Disposable execution guard]
    Exec --> API[Approved upstream API]
    Logs[Registered plaintext sources] --> Monitor[Disposable monitor worker]
    Monitor --> Core
    Remote[Remote caller with SVID] --> Gateway[Trusted identity gateway]
    Gateway --> Core
    Core --> Shipper[Audit shipper]
    Shipper --> Sink[Immutable off-host sink]
```

All core connections are local Unix sockets. Network arrows leave other processes. The remote gateway and provider broker are trusted services, not disposable guards.

| Component | Authority and owned state | Compromise consequence |
|---|---|---|
| `credd-core` | KEKs/DEKs, store versions, policy, approver roster, lease/nonce journal, audit signing key | Active keys, authorization, and future audit events can be compromised |
| Provider broker (planned) | Provider SDK/JSON/TLS, bounded typed mint/revoke operations; transient provider authorization material | Can abuse provider authority exposed during issuance; provider constraints and separate credentials bound this |
| Execution guard (planned) | Per-run proxy CA and authorized derivatives; no durable credential state | Can steal held derivatives and request additional leases within its bound policy/rate budget |
| `credd-scanner` worker | Registered log stream and bounded fingerprints; no KEK | Can expose source contents, suppress detections, or cause false incidents |
| Trusted identity gateway (planned) | SPIFFE verification, remote connection-to-request binding | Can impersonate remote principals accepted through that gateway |
| Audit shipper (planned) | Signed events and write-only sink credentials, retry cursor | Can delay/drop shipping; cannot forge core signatures or delete already retained records |
| CLI / approver client (planned) | Local input or approver device key access | Can expose imported values or mislead its operator; independent approvals remain necessary |

`credd-protocol` supplies bounded wire types; `credd-peercred` supplies local peer evidence; `credd-policy` evaluates normalized typed policy; `credd-audit` implements record verification and sinks. Planned services have no crates yet. No component may infer caller identity from an arbitrary guard-provided UID or SPIFFE string.

## 2. Core state and cryptography

Each secret version has a random DEK and AEAD ciphertext. Proposed AEAD is XChaCha20-Poly1305 with fresh nonces. Associated data binds store ID, schema version, canonical path, version, and tier. A KEK wraps each DEK; [ADR 0005](adr/0005-sealing-and-recovery.md) owns sealing and recovery.

State is local and transactionally journaled: secret/version metadata, policy and roster epochs, consumed approvals, lease state, rate counters, rotation jobs, incident/source cursors, and audit records. The implementation may use an embedded transactional engine; there is no external database server. It must commit state and its audit intent atomically, fsync before acknowledging authority, reject torn/invalid recovery records, and serialize mutations through one writer. Storage engine selection and crash tests are an M1 implementation gate.

Lease lifecycle: `requested → minting → active → expired/revoked`; failed or ambiguous provider calls have explicit `failed/unknown` outcomes. An unknown mint may have created a token: record its possible lifetime, prohibit blind retries for non-idempotent APIs, and reconcile or let it expire. Every lease records store, principal, guard session, secret version, provider scope, local deadline, upstream deadline, revocation capability and status, and delivery path.

Core keys are locked in memory where supported and zeroized after use. Hardened startup fails if required memory locking or isolation cannot be established; disable dumps and exclude secrets from tracing/errors. These measures do not defeat root, kernel compromise, or secrets copied into a provider response.

## 3. Local wire protocol and identity

Version 1 framing proposal: a 4-byte unsigned big-endian payload length followed by a deterministic CBOR array `[version, message_type, request_id, body]`. Length is 1–1,048,576 bytes; version is `1`; request ID is 16 random bytes. Bodies are operation-specific fixed schemas. Reject unknown versions/types, trailing bytes, duplicate keys, indefinite lengths, floats/tags, nesting deeper than 16, and strings over 64 KiB. Apply per-peer connection/concurrency limits and a 5-second frame assembly deadline. Approval requests have the stricter schema in ADR 0001.

Request IDs correlate replies; they do not replace durable operation IDs for idempotency. Document numeric message types and golden encodings before M1 implementation is considered complete. There is no network listener, generic JSON parser, YAML parser, or arbitrary signing API in core. Core still parses untrusted bounded binary messages; this is an attack surface to fuzz.

Operations include import, authorize/mint, inspect/revoke lease, submit approval, apply policy, emit typed audit event, and request typed provider authentication. Guard-submitted observations are labeled with their actual submitting identity and cannot masquerade as core authorization decisions. Endpoint permissions distinguish CLI, broker, guard, monitor, and administrative connections. Core owns authorization and checks it again at execution, including current policy epoch and deadline.

Use pathname sockets in core-owned directories and verify kernel-provided peer credentials, not pathname permissions alone. On Linux prefer a kernel-provided peer pidfd when available. A separate `SO_PEERCRED` lookup followed by `pidfd_open` must not be claimed race-free. On fallback systems classify process evidence as advisory or reject policy requiring pinned identity. PID pinning does not stop exec, code injection, or socket descriptor delegation. Executable hashes are evidence; enforced service UID/LSM boundaries are the stronger basis for trust. See the [Linux Unix socket documentation](https://man7.org/linux/man-pages/man7/unix.7.html).

Core authenticates the actual connected peer. Execution sessions must originate from an authenticated CLI/core exchange and bind an unguessable run ID, selected policy, child session, and guard identity. A guard cannot select another principal by supplying a field. A compromised guard can still exercise its own authorized session budget. Remote connections use the explicit trusted gateway in ADR 0003.

## 4. Credential issuance and execution

Core evaluates a typed request, reserves rate budget, and durably records mint intent. The provider broker performs the provider exchange using only the configured provider identity and destination. Core permits only provider-specific authentication operations bound to that intent; it never exports a Tier 1 root to a guard or exposes a generic signing oracle. [ADR 0002](adr/0002-derivative-credentials.md) defines provider limitations, broker trust, and response validation.

Before releasing a derivative, persist the lease and signed grant event. Per-request proxy authorization checks current lease state and persists a use-intent event before forwarding. This deliberately means new proxy requests fail closed when core is unavailable. Already forwarded requests may have irreversible effects. The proxy must bound request duration and terminate managed streams at the local lease deadline or revocation; copied derivatives can remain usable until upstream expiry/revocation. CCSD cannot undo completed upstream effects.

The proxy terminates TLS only for the launched command using a per-run CA whose public certificate is scoped to that process. Never install that CA into the global trust store. It validates upstream TLS against configured roots and server names, restricts destination/port/method as policy requires, resolves and validates the actual connection address, rejects disallowed/private metadata endpoints, and rejects cross-origin redirects by default. Binding DNS results and TLS name checks reduces SSRF exposure; it does not eliminate compromised upstreams or trust roots. Linux network isolation must stop direct child egress, including alternate proxies, IPv6, and UDP paths. HTTPS_PROXY alone is not enforcement.

Unsupported certificate-pinning clients fail with an actionable error. Process injection requires explicit policy, a bounded derivative, fd/memfd delivery where supported, isolated PID/mount/IPC/network contexts, cleanup, and `weak_path=true` in audit. Static Tier 0 fallback is development-only and must warn that local expiry cannot revoke a copied static key. No output redaction is performed.

## 5. Audit and availability

Audit schema: store ID, stream epoch, sequence, previous-record hash, event ID, operation ID, time, principal with assurance, action, resource version, policy epoch, outcome, delivery mode, and non-secret details. Sign deterministic record bytes with Ed25519 and hash the complete signed record using SHA-256. Each epoch starts with an explicit genesis/checkpoint reference. Never log credential values, raw authorization headers, log excerpts containing secrets, or unencrypted shares.

State-changing operations journal audit intent with the state transaction. Fail closed on local audit persistence failure. The shipper retries identical event IDs in order; a sink acknowledges only durably retained records. A verifier outside the core host checks signatures, chain continuity, epochs, and the last independently stored sequence/hash. A local chain alone cannot prove an attacker did not remove its tail or replace its signing key.

Development uses a local file sink with no host-compromise retention guarantee. Hardened mode requires immutable off-host retention under separate administrative control, pinned signing identity/checkpoints, and alerts from an independent verifier. Proposed hardened defaults: alert after 10 seconds without an acknowledgement; deny new grants and proxy use after 60 seconds or at spool capacity. Configure limits through signed policy and validate them under load before release. Restart must preserve backlog age; unknown age fails closed. Security-denying actions remain possible when auditing fails and report degraded audit health on recovery.

An attacker controlling core memory can forge later records and steal the audit key. Immutable storage protects acknowledged history within retention; it does not make a compromised host trustworthy. Seal failure blocks unseal. Core failure blocks new requests. An unavailable quorum blocks gated operations without reducing M. Existing upstream credentials have their recorded residual lifetime.

## 6. Guardrails

1. No network listener or provider response parser in core; no root key or store access in disposable guards.
2. Every authorization is based on core-owned policy and authenticated session evidence, never caller assertions alone.
3. No grant or forwarded proxy request without a durable signed audit intent; no secret values in logs.
4. No silent tier, TTL, identity-assurance, or delivery-mode downgrade.
5. No replay of consumed approvals after a normal restart; restore requires external freshness/recovery checks.
6. No promotion of development mode to hardened status without its release gates.
7. No multi-writer store, automatic quorum weakening, or arbitrary runtime plugin loading.
8. Distinguish local denial from provider revocation, and detection from complete leak prevention.
9. Treat provider brokers and identity gateways as trusted components with explicit compromise scope.
10. Link public API contracts and executable validation to the relevant PRD requirement and ADR.

## 7. Documentation authority

[PRD](prd.md) defines product requirements. This architecture defines process and state boundaries. ADRs define detailed proposed protocols and their validation gates. [DESIGN.md](DESIGN.md) interprets the threat model without adding incompatible mechanisms. [CI.md](CI.md) defines evidence; [plan.md](plan.md) maps it to delivery. Historical reviews remain historical, with a current disposition table attached. Changing a security claim requires updating its owners and the review disposition together.


## 8. Harness-driven deployment and agent extensions

[Testing design](testing-design.md) is the first draft of concrete application, CI, operator, shard, and isolated-agent acceptance scenarios. Build its M0 harnesses before implementing the components. The following extensions are proposed contracts, not implemented APIs:

- A vault shard is one independent store/core writer with its own keys, policies, identities, audit and recovery state. `store_id` is its cryptographic shard ID. Logical directories under one KEK are not shards. Host-compromise containment requires separate core host trust domains and separately scoped provider/backend permissions; see the creation protocol and key-role matrix in the testing design.
- A CI OIDC gateway is a proposed trusted identity adapter alongside the SPIFFE path. It must validate provider identity claims and bind reviewed workflow/run authority; core must not accept unverified job claims. No paid-service core/KEK is placed on an untrusted runner.
- An agent sandbox receives opaque per-session handles, public proxy CA material and non-secret configuration. The external execution proxy authenticates the session and substitutes only declared authentication fields after authorization. Proxy administration, CA private keys and provider credentials stay outside the sandbox. No automatic real-key fallback is permitted.
- Typed DB/SSH/transaction brokers are separate future adapters. Generic HTTP injection cannot handle arbitrary database protocols or hide a password from an agent-controlled process that consumes it. A no-key agent claim requires a typed external operation or supported proxy path; fd/passfile delivery remains a weaker application mode.

These extensions require detailed protocol ADRs before enablement and executable suite evidence before support claims. They preserve the networkless core, single-writer ownership, independent approval, and explicit trusted-service boundaries.
