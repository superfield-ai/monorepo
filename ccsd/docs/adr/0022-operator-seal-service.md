# ADR 0022: Operator seal service, local profile

**Status:** Proposed. Evidence is a local two-process deployment on one UID, advisory. No real host or hardware seal exists (owner decision of 15 November 2026, `docs/engineering-strategy.md` section 4, "Optional external items").
**Process evidence (15 November 2026, `ccsd-m5-shard-recovery-tests`):** `crates/core/tests/shard_recovery_process.rs` kills the service and shows the shard refusing to start with no local fallback, even with a copy of the KEK planted beside the store. The test-only feature `test-defeat-seal-fallback` and `ccsd --test-defeat-seal-fallback` open that local copy and make the defeat run serve. One UID, advisory. Gap: the service registers a second instance for the same store and incarnation (plan feature `ccsd-m5-seal-service-duplicate-enrollment`).
**Date:** 2026-11-15
**Scope:** [ADR 0005](0005-sealing-and-recovery.md) seal backend contract, [ADR 0010](0010-denial-durability-and-fencing.md) fencing evidence item 1, plan feature `ccsd-m5-operator-seal-backend`.
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** Extends ADR 0005. Supersedes nothing.

## Context

ADR 0005 has one backend, `SoftwareSeal`. Its KEK is a file the core owns, so a reader of the core's files opens every secret. M5 needs a qualified operator seal behind the same `SealBackend` trait. A production host seal or a hardware module is optional and never gates. This record specifies the interface and a local implementation that proves it.

## Decision

1. **Process split.** `ccsd-seal-service` is its own process. It holds the KEK in its own directory (mode 0700, a `software.kek` file and a `registry.cbor` file). Core holds no KEK. Core starts with `--seal-service SOCKET`, and then `Config::seal_service` replaces the local KEK. There is no fallback: if the service is unreachable, core's seal and unseal fail with `Unavailable`, `health()` is `Unavailable`, and a start with the service down refuses to start.
2. **Transport.** A `Transport` trait carries one request and one response. The only implementation is a Unix socket, one connection per request, 5 second timeouts. The service answers only a peer whose kernel UID (`SO_PEERCRED`) equals `--allow-uid`, default its own UID. The socket is mode 0600.
3. **Frames.** A 4-byte big-endian length, then a canonical CBOR array (`codec`, the same canonical rules as the journal). Request: `[op, instance, ...]`. Response: `[status, ...]`. Ops: 1 info (epoch and configuration digest), 2 register, 3 rebind, 4 revoke, 5 seal, 6 unseal, 7 ping. Status 0 is success, 1 `Unavailable`, 2 `AuthorizationDenied`, 3 `InvalidBinding`, 4 `CorruptBlob`. These are service-local numbers. They add no wire message type, journal type, audit action or refusal code to core's protocol.
4. **Instance identity and binding.** Core creates a random 16-byte instance identity once, in its store directory (`seal-instance`, mode 0600), at `VaultInit`, and registers it for its store ID and store incarnation. The service seals and unseals only for a registered, unrevoked instance, and only when the binding in the request names exactly the registered store ID and incarnation. Otherwise: not registered or revoked is `AuthorizationDenied`, another store or incarnation is `InvalidBinding`. The binding stays authenticated data of every blob (ADR 0005), so the registry check is a second layer.
5. **Revoke and rebind.** `rebind` moves an instance to a strictly later incarnation of the same store. Blobs presented under the earlier incarnation are then refused, which is the fencing evidence item 1 of ADR 0010 needs from a seal. `revoke` is permanent. Both are saved with a write, fsync and rename before the service answers, so a revoked binding stays revoked across a service restart. A revoked instance cannot register again or rebind.
6. **Capabilities.** Profile `operator-seal-local`. Key bytes return to core's memory: yes. Resists host root: no. `hardened`: false, until a real backend passes qualification.
7. **Core effects.** Migration import under `--seal-service` is refused (`Unsupported`). Restore under `--seal-service` works since [ADR 0029](0029-seal-migration-wire-and-operator-restore.md): the new store gets its own service instance registered for the new incarnation. A crypto-erase of a shard revokes the instance.
8. **Adapter, not built.** A real host seal (a TPM, a cloud KMS or another machine's service) or a hardware module is an adapter behind `SealBackend` and `Transport`. It is not built and no deployment may claim it. It never gates a feature.

## Consequences and alternatives

The KEK is out of core's files and core's memory until a data key is unwrapped. A compromise of the core process still sees every unwrapped data key, and a reader with the service's UID or root sees the KEK. The same UID in the tests means the split is by process and directory only. A caller on the allowed UID can claim any instance identity, so the instance identity is not a secret. Binding to a UID is the service's only authentication. Alternatives rejected: a TLS service (needs a certificate authority for a local profile), a key held in the kernel keyring (not portable to the macOS convenience mode), and a KEK file in a second directory read by core (does not remove the KEK from core).

## Validation

`ccsd/crates/core/src/operator_seal_tests.rs`: seal, unseal, another store, another incarnation after a rebind, revoked and revoked across a restart, service restart, service down, directory mode. `ccsd/crates/core/tests/operator_seal_process.rs`: the real `ccsd` and `ccsd-seal-service` binaries, a vault initialized and read through the service, the service killed (reads and writes refused with no local key created, a restart of core refused), the service restarted, the instance revoked. Defeat runs with the `test-defeat-seal-service-binding` feature skip the registry check, and the revoked, other-store and stale-incarnation refusals then fail. Tier: local two-process, one UID, advisory. Not proven: a real two-host network, a real hardware seal, separate machines, a second user, restore and migration under the service.

## References

[ADR 0005](0005-sealing-and-recovery.md), [ADR 0010](0010-denial-durability-and-fencing.md), `docs/engineering-strategy.md` section 4 "Optional external items".
