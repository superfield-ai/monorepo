# ADR 0038: The seal client authenticates the service

**Status:** Proposed. Evidence is a local two-process run on one UID plus library tests with a fake service that binds the path first, advisory. A second user was not run.
**Date:** 2026-11-15
**Scope:** [ADR 0022](0022-operator-seal-service.md) item 2 (transport), review finding M2 of `code-reviews/2026-11-15-m5-independent-security-review.md`, plan feature `ccsd-m5-seal-client-authenticates-service`.
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** Extends ADR 0022. Supersedes nothing.

## Context

ADR 0022 authenticates the client to the service (`SO_PEERCRED` against `--allow-uid`). It says nothing about the other direction. Core connected to the seal socket by path, sent the plaintext data key in `seal`, and accepted the "unwrapped" key that came back. A process that binds the path while the service is down, or replaces the socket, takes every data key core wraps. The verifier already checks its peer (`audit/src/verifier_server.rs`); the seal client did not. The fencing seal probe (`LocalItem1::seal_probe`) had the same gap.

## Decision

1. **Peer credential, before any byte.** `UnixTransport::call` reads `SO_PEERCRED` of the connected socket and refuses unless the UID equals the expected service UID. It does this before it writes anything. The kernel records the credentials of the process that called `listen()` on that socket, so this is the UID of the process holding the path. A refusal is `SealError::ServiceNotAuthenticated`. `OperatorSeal::connect_unix(socket, instance, service_uid)` takes the UID. `OperatorSeal::connect_peer(socket, instance, &SealPeer)` takes the UID and the pinned key. The caller passes the current UID in the one-UID tests.
2. **Authenticated handshake with a pinned key.** The service owns an Ed25519 key, `service.key` (PKCS#8, mode 0600, created at first start, a file others can read is refused) in its directory. It prints the public key at start (`ccsd-seal-service: public key <64 hex>`). Core pins it: `--seal-service-key HEX64`, or `seal_service_key` in the fencing config. When a key is pinned, every connection starts with a hello frame (op 14, `[14, instance, nonce]`, a fresh 32-byte random nonce per connection). The service answers with an Ed25519 signature over `"ccsd-seal-hello-v1\0" || nonce || instance`. Core verifies it with `ring` and only then sends the real request on the same connection. A wrong or replayed answer is `ServiceNotAuthenticated` and the only thing the impostor received is the nonce. Op 14 is a service-local number. It adds no wire message type or journal type. The service serves a hello and then one request per connection.
3. **Where it applies.** Core's seal client (`open_seal`, init, restore, migration), the crypto-erase client, and the fencing item 1 backend (`LocalItem1::seal_peer`, from the fencing config). All take the peer from one place, `Config::seal_peer`.
4. **Flags.** `ccsd --seal-service-uid UID` (default: the current UID) and `--seal-service-key HEX64`. **The hardened profile** takes the UID from `--service-uid`, refuses a different `--seal-service-uid`, and aborts at startup when `--seal-service` has no `--seal-service-key` ("hardened startup aborted: seal-service-authenticated"). The fencing config under hardened must carry `seal_service_uid` and `seal_service_key`. Development and the other profiles may omit the key: the UID check still runs, the handshake does not.
5. **Refusal and audit by name.** `Refusal::Vault(VaultFault::Seal(ServiceNotAuthenticated))` has its own refusal code 24 (the fixed range 24 to 29 was free) and its own audit outcome (100 + 42). Where a vault open fails on it (static release, env release, broker release, DB grant, SCRAM verifier, password hash, app JWT), core writes an audit record with the new audit action `SealServiceRefused` (113), the principal's UID, and outcome 142, and the vault stays poisoned until restart. A start under such a socket aborts and names it on stderr. No wire message type is added.
6. **Socket mode and group.** The service socket stays 0600 by default. For two users, `ccsd-seal-service --socket-gid GID` chowns the socket to that group and sets 0660, so the core user (a member of the group) can connect. The service still answers only `--allow-uid`. The install guide gives `--allow-uid <core uid> --socket-gid <shared group>` for the two-user case.

## What one UID proves, and what a second UID adds

With one UID, the peer check can only prove that the UID holding the socket equals the configured service UID. It does not separate the real service from another process of that UID. The pinned key does: a same-UID impostor does not hold the private key and cannot answer the hello. With a second UID (the hardened layout, `core-service-uids`), a process of any other user, including a process that holds neither UID, cannot bind or replace the socket in the service's directory, and a process of core's own UID is refused by the UID check alone with no key. That layer was not run: no second user exists on this host. A hello signature binds the nonce and the instance, not the channel. A man in the middle of the service's UID that relays a hello to the real service is not stopped, and that process already holds the KEK directory's UID.

## Consequences and alternatives

Cost: one extra round trip per connection when a key is pinned. Residual risks: the private key is a file of the service UID (host root reads it), the key is pinned by configuration and a wrong pin fails closed, and no key rotation exists for the service key. A seal call through an old `OperatorSeal` built in development with no key still has only the UID check. Alternatives rejected: TLS with a certificate authority (ADR 0022 rejected it for a local profile), a shared secret (a second secret in core's files), and a UID check alone (does not stop a same-UID impostor, which is the single-UID case the tests run).

## Validation

`crates/core/src/operator_seal_peer_tests.rs`: a fake service that binds the path first reads no request body under a wrong expected UID, and only a nonce under a wrong key, including after a working connection (the service replaced); a replayed signature is refused; a restart keeps the key; a key file others can read is refused; the socket mode and group; core refuses and audits a replaced service. The defeat run (`test-defeat-seal-peer-check`, `UnixTransport::defeat_peer_check`) skips both checks and the fake service reads the plaintext data key. `tests/operator_seal_process.rs`: the real `ccsd` pinned to the real `ccsd-seal-service` key refuses a same-UID fake by name, a restart under the fake aborts by name, the hardened profile aborts with no `--seal-service-key`. Tier: local two-process, one UID, advisory. Not proven: a second user, the 0660 group path with a real second UID, macOS.

## References

[ADR 0022](0022-operator-seal-service.md), [ADR 0010](0010-denial-durability-and-fencing.md), `code-reviews/2026-11-15-m5-independent-security-review.md` (M2).
