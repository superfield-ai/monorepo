# CCSD architecture

**Status:** proposed implementation baseline, 28 September 2026, revised 2 October 2026 for the adversarial review's High findings. Existing Rust crates are stubs. This document specifies responsibilities and invariants; [ADRs](adr/README.md) detail protocols and [the plan](plan.md) defines delivery gates.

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
| `ccsd-core` | KEKs/DEKs, store versions, policy, approver roster, lease/nonce journal, audit signing key | Active keys, authorization, and future audit events can be compromised |
| Provider broker (planned) | Provider SDK/JSON/TLS, bounded typed mint/revoke operations; transient provider authorization material | Can abuse provider authority exposed during issuance; provider constraints and separate credentials bound this |
| Static-key broker (planned, [ADR 0008](adr/0008-brokered-static-credentials.md)) | One provider's `static` credentials for the duration of a session; injection into validated requests after per-request core authorization | Can copy every static key released to it, usable until upstream rotation, and spend its sessions' budgets; the only process besides core that sees a static key (AR-02) |
| Execution guard (planned) | Per-run proxy CA and authorized derivatives; no durable credential state | Can steal held derivatives and request additional leases within its bound policy/rate budget |
| `ccsd-scanner` worker | Registered log stream and bounded fingerprints; no KEK | Can expose source contents, suppress detections, or cause false incidents |
| Trusted identity gateway (planned) | SPIFFE verification, remote connection-to-request binding | Can impersonate remote principals accepted through that gateway |
| Audit shipper (planned) | Signed events and write-only sink credentials, retry cursor | Can delay/drop shipping, which the receipt deadline detects; cannot forge core signatures, forge receipts, or delete already retained records ([ADR 0011](adr/0011-audit-receipts.md), AR-07) |
| Receipt issuer (planned, sink or independent verifier) | Receipt signing key under separate administration | Can falsely satisfy the retention deadline; cannot alter or forge core records |
| CLI / approver client (planned) | Local input or approver device key access | Can expose imported values or mislead its operator; independent approvals remain necessary |

`ccsd-protocol` supplies bounded wire types; `ccsd-peercred` supplies local peer evidence; `ccsd-policy` evaluates normalized typed policy; `ccsd-audit` implements record verification and sinks. Planned services have no crates yet. No component may infer caller identity from an arbitrary guard-provided UID or SPIFFE string.

## 2. Core state and cryptography

Each secret version has a random DEK and AEAD ciphertext. Proposed AEAD is XChaCha20-Poly1305 with fresh nonces. Associated data binds store ID, schema version, canonical path, version, and tier. A KEK wraps each DEK; [ADR 0005](adr/0005-sealing-and-recovery.md) owns sealing and recovery.

State is local and transactionally journaled: secret/version metadata with issuance capability, store incarnation, policy and roster epochs, consumed approvals, lease state, rate counters, rotation jobs, incident/source cursors, the denial latch, and audit records. `store_incarnation` ([ADR 0010](adr/0010-denial-durability-and-fencing.md)) increments on every restore and binds approvals, leases, share envelopes, seal bindings and audit stream epochs, so nothing from an earlier life of the store is valid in a later one (AR-03, AR-06). The implementation may use an embedded transactional engine; there is no external database server. It must commit state and its audit intent atomically, fsync before acknowledging authority, reject torn/invalid recovery records, and serialize mutations through one writer. Storage engine selection and crash tests are an M1 implementation gate.

Lease lifecycle: `requested → minting → active → expired/revoked`; failed or ambiguous provider calls have explicit `failed/unknown` outcomes. An unknown mint may have created a token: record its possible lifetime, prohibit blind retries for non-idempotent APIs, and reconcile or let it expire. Every lease records store, store incarnation, principal, guard session, secret version, provider scope, local deadline, upstream deadline, revocation capability and status, and delivery path.

Core keys are locked in memory where supported and zeroized after use. Hardened startup fails if required memory locking or isolation cannot be established; disable dumps and exclude secrets from tracing/errors. These measures do not defeat root, kernel compromise, or secrets copied into a provider response.

## 3. Local wire protocol and identity

Version 1 framing proposal: a 4-byte unsigned big-endian payload length followed by a deterministic CBOR array `[version, message_type, request_id, body]`. Length is 1–1,048,576 bytes; version is `1`; request ID is 16 random bytes. Bodies are operation-specific fixed schemas. Reject unknown versions/types, trailing bytes, duplicate keys, indefinite lengths, floats/tags, nesting deeper than 16, and strings over 64 KiB. Apply per-peer connection/concurrency limits and a 5-second frame assembly deadline. Approval requests have the stricter schema in ADR 0001.

Request IDs correlate replies; they do not replace durable operation IDs for idempotency. Document numeric message types and golden encodings before M1 implementation is considered complete. There is no network listener, generic JSON parser, YAML parser, or arbitrary signing API in core. Core still parses untrusted bounded binary messages; this is an attack surface to fuzz.

Operations include import, authorize/mint, inspect/revoke lease, submit approval, apply policy, emit typed audit event, and request typed provider authentication. Guard-submitted observations are labeled with their actual submitting identity and cannot masquerade as core authorization decisions. Endpoint permissions distinguish CLI, broker, guard, monitor, and administrative connections. Core owns authorization and checks it again at execution, including current policy epoch, store incarnation, target version and deadline. Policy rules apply by selectors alone and combine by intersection ([ADR 0004](adr/0004-policy.md), AR-01), and approvals bind the exact resource version and expected state ([ADR 0001](adr/0001-approval-protocol.md), AR-03).

Use pathname sockets in core-owned directories and verify kernel-provided peer credentials, not pathname permissions alone. On Linux prefer a kernel-provided peer pidfd when available. A separate `SO_PEERCRED` lookup followed by `pidfd_open` must not be claimed race-free. On fallback systems classify process evidence as advisory or reject policy requiring pinned identity. PID pinning does not stop exec, code injection, or socket descriptor delegation. Executable hashes are evidence; enforced service UID/LSM boundaries are the stronger basis for trust. See the [Linux Unix socket documentation](https://man7.org/linux/man-pages/man7/unix.7.html).

Core authenticates the actual connected peer. Execution sessions must originate from an authenticated CLI/core exchange and bind an unguessable run ID, selected policy, child session, and guard identity. A guard cannot select another principal by supplying a field. A compromised guard can still exercise its own authorized session budget. Remote connections use the explicit trusted gateway in ADR 0003.

## 4. Credential issuance and execution

Core evaluates a typed request, reserves rate budget, and durably records mint intent. The provider broker performs the provider exchange using only the configured provider identity and destination. Core permits only provider-specific authentication operations bound to that intent; it never exports a Tier 1 root to a guard or exposes a generic signing oracle. [ADR 0002](adr/0002-derivative-credentials.md) defines provider limitations, broker trust, and response validation. A secret whose provider offers no derivative has issuance capability `static`; its production path is the brokered-static mode of [ADR 0008](adr/0008-brokered-static-credentials.md), in which the trusted static-key broker, not the guard, injects the key after the same per-request authorization (AR-02).

Before releasing a derivative, persist the lease and signed grant event. Per-request proxy authorization is made on the validated request object of [ADR 0009](adr/0009-proxy-request-contract.md): the guard parses the child request once into that object or rejects it as ambiguous, core authorizes the object, and the upstream message is reconstructed from the same object, never from the original bytes (AR-04). Authorization checks current lease state and persists a use-intent event with the object's hash before forwarding. This deliberately means new proxy requests fail closed when core is unavailable. Already forwarded requests may have irreversible effects. The proxy must bound request duration and terminate managed streams at the local lease deadline or revocation; copied derivatives can remain usable until upstream expiry/revocation. CCSD cannot undo completed upstream effects.

The proxy terminates TLS only for the launched command using a per-run CA whose public certificate is scoped to that process. Never install that CA into the global trust store. It validates upstream TLS against configured roots and server names, restricts destination/port/method as policy requires, resolves and validates the actual connection address, rejects disallowed/private metadata endpoints, and rejects cross-origin redirects by default. Binding DNS results and TLS name checks reduces SSRF exposure; it does not eliminate compromised upstreams or trust roots. Linux network isolation must stop direct child egress, including alternate proxies, IPv6, and UDP paths. HTTPS_PROXY alone is not enforcement.

Unsupported certificate-pinning clients fail with an actionable error. Process injection requires explicit policy, a bounded derivative, fd/memfd delivery where supported, isolated PID/mount/IPC/network contexts, cleanup, and `weak_path=true` in audit. Static Tier 0 fallback is development-only and must warn that local expiry cannot revoke a copied static key. No output redaction is performed.

## 5. Audit and availability

Audit schema: store ID, stream epoch, sequence, previous-record hash, event ID, operation ID, time, principal with assurance, action, resource version, policy epoch, outcome, delivery mode, and non-secret details. Sign deterministic record bytes with Ed25519 and hash the complete signed record using SHA-256. Each epoch starts with an explicit genesis/checkpoint reference. Never log credential values, raw authorization headers, log excerpts containing secrets, or unencrypted shares.

State-changing operations journal audit intent with the state transaction. Fail closed on local audit persistence failure, except that denials remain possible through the preallocated denial latch of [ADR 0010](adr/0010-denial-durability-and-fencing.md): an `emergency_stop` takes effect in memory at once, a `durable_revocation` is acknowledged only after the latch and journal are fsynced, and an unclean restart invalidates every active lease until a responder reconciles (AR-05). The shipper retries identical event IDs in order; acknowledgement advances only on a receipt that core verifies against the pinned receipt issuer key, bound to store ID, incarnation, stream epoch, sequence and record hash ([ADR 0011](adr/0011-audit-receipts.md), AR-07). A verifier outside the core host checks signatures, chain continuity, epochs, and the last independently stored sequence/hash. A local chain alone cannot prove an attacker did not remove its tail or replace its signing key.

Development uses a local file sink with no host-compromise retention guarantee. Hardened mode requires immutable off-host retention under separate administrative control, pinned signing identity/checkpoints, and alerts from an independent verifier. Proposed hardened defaults: alert after 10 seconds without a valid receipt; deny new grants and proxy use after 60 seconds or at spool capacity. Configure limits through signed policy and validate them under load before release. Restart must preserve backlog age; unknown age fails closed. Security-denying actions remain possible when auditing fails, are acknowledged as durable only once latched, and report degraded audit health on recovery.

An attacker controlling core memory can forge later records and steal the audit key. Immutable storage protects acknowledged history within retention; it does not make a compromised host trustworthy. Seal failure blocks unseal. Core failure blocks new requests. An unavailable quorum blocks gated operations without reducing M. Existing upstream credentials have their recorded residual lifetime.

### Implemented runtime subset and its refusal matrix

Library only, 25 October 2026: `ccsd-core` has no wire message for any of this yet. Code is in `ccsd/crates/core/src/` (`policy.rs`, `journal.rs`, `latch.rs`, `audit.rs`, `runtime.rs`, and for custody `seal.rs`, `vault.rs`, `custody.rs`). It is development-host evidence only. Nothing here is a P7/P9 hardened claim, and the ADR 0010 validation list is only partly covered (see the ADR's implementation status).

| Capability | State | Refusal or limit |
|---|---|---|
| Typed canonical policy (ADR 0004) | Implemented: deterministic CBOR arrays, canonical-or-refused decode, selector and constraint split, intersection, `constrain` rules, incompatible-pair rejection (pairwise) | No policy applied: `NoPolicy`. `Team` mode: `QuorumRequired`. Epoch not strictly higher or roster epoch lower: `PolicyRegression`. Rate budgets, monitoring and audit-limit fields, YAML compiler: not implemented |
| Single-writer journal | Implemented: hash-chained, fsync before acknowledgement, state and audit in one record, torn tail dropped, other damage refuses start, exclusive local lock | Over 1,048,576 records or 64 MiB: refused (no compaction). Second local writer: refused. Cross-host fencing: not implemented |
| Session lifecycle (chapter 7 steps 2 and 5) | Implemented: prepare, bind, authorize-use, 60 s ceiling, 5 s liveness, single-use nonce, owner-only, policy epoch recheck | Expired: `Expired`. Reused nonce or bind: `Replay`. Wrong incarnation: `IncarnationMismatch`. Old liveness: `StaleLiveness`. Epoch changed: `StaleEpoch`. Another UID's session: `UnknownSession`. Clock earlier than the journal: `ClockRollback`. Provenance of binding evidence is the caller's duty (lifecycle watcher not implemented). Renewal, bind_resource, activation receipt: not implemented |
| Denial latch (ADR 0010) | Implemented: preallocated 256 slots, in-place fsync, torn slot counts as a present store-wide denial | Latch unwritable, missing or full: `Stopped` and `NotDurable`. Only listed responder UIDs deny or confirm |
| Restart rule (ADR 0010) | Implemented: unclean shutdown, latch newer than journal, torn slot, or an unreadable, missing or regressed latch start `ReconcileRequired`, invalidate every open session, and grant nothing until a responder confirms | Confirmation revives nothing and lifts no denial. Lifting a denial (unfreeze) is not implemented |
| Signed authorization audit | Implemented: ES256 over a private domain, chain per stream epoch, verified from the journal file | See "Open owner decisions" below for the algorithm. Receipts (ADR 0011), off-host retention, pinned key and cross-epoch continuity: not implemented |
| Provider revocation | Not implemented | Reports `Unsupported` (or `Pending` for a provider-backed session). Never `Confirmed` |
| Store incarnation increment | Implemented for restore only: a restore starts incarnation + 1, rewraps every key under the new seal binding and carries the old latch's denials | Any other path keeps incarnation 1. A vault of another incarnation: `WrongIncarnation` |
| Writer fencing (ADR 0010 state machine) | Not implemented. Restore takes one evidence kind, the explicit development exception, and records it in the audit chain | No evidence: `FencingRequired`. Infrastructure termination record or quorum attestation: `Unsupported`. No hardened mode exists |
| Encrypted vault, software-sealed development profile (ADR 0005, ADR 0008) | Implemented as a library: per-version random DEK, XChaCha20-Poly1305, context-bound data and key wrapping, sealed manifest tag, per-entry owner and version, crypto-erasure of replaced or retired versions, zeroized key buffers, KEK in a 0700 core-owned directory (`ccsd-core/src/{seal,vault,custody}.rs`) | Labeled `software-sealed-development`, never hardened: a reader of both KEK file and vault opens everything. Tier 2: `UnsupportedTier`. No other seal backend, no KEK rotation, no migration. Authentication failure: `Tampered`, and the vault refuses until restart |
| Vault rollback and tamper detection | Implemented: the journal records each vault commit (counter and manifest hash) before the file is installed. A start with an older, different, foreign or damaged vault is refused | `RolledBack`, `Tampered`, `Missing`, `WrongStore`, `WrongIncarnation`. A rollback of vault and journal together is not detectable without an external checkpoint (ADR 0005), which is not implemented |
| Bounded broker access | Implemented: only a configured broker UID for the secret's provider, in a bound, live, undenied, current-epoch session whose principal owns the secret, after typed policy allows `ccsd-proxy` delivery at the entry's tier. The use-intent is journaled and audited before decryption | Others: `Unauthorized`, `NoSuchSecret` (also for another owner's secret), `Policy(..)`. No call returns a value to any other caller. File delivery of a vault secret does not exist. The broker process, its wire message and per-request authorization (ADR 0009) are not implemented |
| Backup and restore drill | Implemented: ciphertext-only backup (no KEK, no policy), restore into an empty directory as a new incarnation, new journal and latch, old denials carried, runtime starts in `ReconcileRequired` | Stale backup against a retained checkpoint: `StaleBackup`. No checkpoint: explicit `DevelopmentReset`, reported as unproven. Policy must be applied again. Off-host checkpoints and quorum authorization: not implemented |

**Owner decisions of 25 October 2026, delegated to the coordinator, most conservative option.** (1) Audit signature algorithm: the subset keeps P-256 ES256, because it reuses the existing key primitives and adds none to a risk-9 security feature. Ed25519, which this document names, stays the target and moves in with a later change. (2) Who may deny besides listed responders: no one. The session owner, the runtime service and the job controller are not authorized, because the canon names only a "preauthorized incident responder". A normal stop ends a session through its own lifecycle path and is not a denial. (3) How a store-wide denial or a torn latch slot is lifted: no development-mode procedure exists, so the denial stands until the owner adds one. (4) Sixty seconds is a hard ceiling, not only a default. (5) Journal retention and compaction: keep every record and compact nothing until the owner specifies a retention policy. (6) Which UIDs may apply a development policy: the configured `admins` set. 

**Still open.** (7) Sibling placement versus nested scopes for session scopes: not decided here.

**Secret-custody implementation defaults, 25 October 2026 (`ccsd-runtime-secret-custody`). Confirmed under the owner delegation of 25 October 2026: the coordinator accepted each default, most conservative option.** The canon does not state these rules. The code takes the most restrictive reading. The owner may still change any one. (8) Who may initialize the vault, import, retire, back up and restore: the configured `admins`. (9) Which broker may receive a secret: `Config.brokers` maps a broker UID to exactly one provider identity (ADR 0008 isolates a broker per provider identity and UID), and the secret's provider must equal it. (10) Whose session may use a secret: only the principal the secret was imported for, so another principal's secret looks absent. (11) Identity assurance at release is 0, so a policy rule that requires more denies, because the canon defines no assurance value for a local peer. (12) A restore without a hardened fencing mechanism: the explicit development exception, recorded in the audit chain with a distinct outcome code, because ADR 0005 allows a development reset and the quorum that ADR 0010 requires does not exist. (13) Tier 0 and Tier 1 only. (14) The KEK is backed up by the operator in separate custody, and the vault backup holds no KEK and no policy.

## 6. Guardrails

1. No network listener or provider response parser in core; no root key or store access in disposable guards. A `static` credential is seen only by core and its trusted static-key broker ([ADR 0008](adr/0008-brokered-static-credentials.md)).
2. Every authorization is based on core-owned policy and authenticated session evidence, never caller assertions alone.
3. No grant or forwarded proxy request without a durable signed audit intent bound to the validated request object ([ADR 0009](adr/0009-proxy-request-contract.md)); no secret values in logs.
4. No silent tier, TTL, identity-assurance, or delivery-mode downgrade.
5. No replay of consumed approvals after a normal restart; restore requires external freshness/recovery checks, fencing evidence for the old writer, and a new store incarnation ([ADR 0010](adr/0010-denial-durability-and-fencing.md)).
6. No promotion of development mode to hardened status without its release gates.
7. No multi-writer store, automatic quorum weakening, or arbitrary runtime plugin loading.
8. Distinguish local denial from provider revocation, and detection from complete leak prevention.
9. Treat provider brokers and identity gateways as trusted components with explicit compromise scope.
10. Link public API contracts and executable validation to the relevant PRD requirement and ADR.

## 7. Documentation authority

[PRD](prd.md) defines product requirements. This architecture defines process and state boundaries. ADRs define detailed proposed protocols and their validation gates. [DESIGN.md](DESIGN.md) interprets the threat model without adding incompatible mechanisms. [CI.md](CI.md) defines evidence; [plan.md](plan.md) maps it to delivery. Historical reviews remain historical, with a current disposition table attached; the [adversarial review disposition](code-reviews/2026-09-28-adversarial-design-review.md#current-disposition--2-october-2026) records which owning document closes each High finding. Changing a security claim requires updating its owners and the review disposition together.


## 8. Harness-driven deployment and agent extensions

[Testing design](testing-design.md) is the first draft of concrete application, CI, operator, shard, and isolated-agent acceptance scenarios. Build its M0 harnesses before implementing the components. The following extensions are proposed contracts, not implemented APIs:

- A vault shard is one independent store/core writer with its own keys, policies, identities, audit and recovery state. `store_id` is its cryptographic shard ID. Logical directories under one KEK are not shards. Host-compromise containment requires separate core host trust domains and separately scoped provider/backend permissions; see the creation protocol and key-role matrix in the testing design.
- A CI OIDC gateway is a proposed trusted identity adapter alongside the SPIFFE path. It must validate provider identity claims and bind reviewed workflow/run authority; core must not accept unverified job claims. No paid-service core/KEK is placed on an untrusted runner.
- An agent sandbox receives opaque per-session handles, public proxy CA material and non-secret configuration. The external execution proxy authenticates the session and substitutes only declared authentication fields after authorization. Proxy administration, CA private keys and provider credentials stay outside the sandbox. No automatic real-key fallback is permitted.
- Typed DB/SSH/transaction brokers are separate future adapters. Generic HTTP injection cannot handle arbitrary database protocols or hide a password from an agent-controlled process that consumes it. A no-key agent claim requires a typed external operation or supported proxy path; fd/passfile delivery remains a weaker application mode.

These extensions require detailed protocol ADRs before enablement and executable suite evidence before support claims. They preserve the networkless core, single-writer ownership, independent approval, and explicit trusted-service boundaries.
