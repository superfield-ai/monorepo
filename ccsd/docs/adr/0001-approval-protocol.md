# ADR 0001: Approval protocol and approver enrollment

**Status:** Proposed — implementation baseline; security and hardware validation pending. Revised 2026-10-02 to close adversarial finding AR-03.
**Date:** 2026-09-28, revised 2026-10-02
**Scope:** [PRD P5/P7](../prd.md), [architecture](../architecture.md), review finding 2, adversarial finding [AR-03](../code-reviews/2026-09-28-adversarial-design-review.md).

## Context

Approvals need identical signed bytes, durable replay prevention, explicit enrollment, and fail-closed timeout behavior. A notifier and an approver's self-reported host cannot establish trust.

## Decision

Use independent signatures from M of N enrolled approvers, not FROST. Proposed hardware-compatible signing profile is ECDSA P-256/SHA-256 with fixed 64-byte `r || s` encoding and canonical low-S validation; normalize hardware-produced signatures to low-S in the adapter and qualify hardware APIs and test vectors before enabling team mode. Ed25519 remains the audit scheme, not an assumption about every approval token.

The signed request is the deterministic CBOR fixed-position array:

`[1, store_id, store_incarnation, operation_id, nonce, action, target, target_version, expected_base_hash, payload_hash, requester_id, requester_assurance, policy_epoch, roster_epoch, issued_at, expires_at, recipient_key_hash]`.

IDs are 16-byte random values, nonce and hashes 32 bytes; epochs, versions, incarnations and UTC seconds are unsigned integers; action/assurance are versioned integer enums. Target/requester are bounded UTF-8 identifiers (at most 1024 bytes). Recipient hash is null except for an export, when it is mandatory. Payload is separately available and must hash to the signed SHA-256 digest; empty payload hashes empty bytes. Version 1 canonicalization uses shortest integer encodings, definite lengths, no floats/tags/maps, and rejects noncanonical encodings; compare re-encoded bytes before verifying. Nested operation payload schemas are fixed and versioned too. See [RFC 8949 deterministic encoding](https://www.rfc-editor.org/rfc/rfc8949.html#section-4.2).

### Resource and state binding (AR-03)

An approval authorizes one operation on one exact resource state, never on a path. Three mandatory fields carry that binding, and every operation-specific payload schema repeats the parts it needs:

- `store_incarnation` is the recovery incarnation of the store defined in [ADR 0010](0010-denial-durability-and-fencing.md). It increments on every restore or recovery activation. Approvals, leases, share envelopes, seal bindings and audit stream epochs all carry it; anything bound to an older incarnation is invalid in the new one. Store ID identifies the shard; incarnation identifies which life of that shard the bytes belong to. Policy epoch and roster epoch keep their existing meanings and are not substitutes for it.
- `target_version` is the immutable version of the resource the approver reviewed: the secret version number for read, export, re-tier and Tier 2 operations; the old root version for rotation activate/retire; the current policy epoch for a policy change; the current roster epoch for a roster change; the key generation for key replacement.
- `expected_base_hash` is the SHA-256 of the canonical current-state record of that target as it existed when core created the request: the secret version metadata record, the canonical policy bytes, the canonical roster bytes, or the rotation job record. It is the compare-and-swap precondition.

Payload schemas additionally fix the result and recipient semantics for each action: export binds the recipient key hash and states that the result is ciphertext for that key only; read binds the exact version returned; rotation activate binds old and new version numbers; policy apply binds the new canonical policy hash; re-tier binds old and new tiers. A schema that leaves the executed resource, result, or recipient implicit is invalid.

**The sync export payload (14 December 2026, [ADR 0041](0041-operator-run-secret-sync-between-stores.md)).** An `Export` (3) for `ccsd-ctl secret sync` has `target` the sync prefix, `target_version` 0, `recipient_key_hash` the SHA-256 of `ccsd-secret-sync-key-v1\0` and the target's one-time X25519 public key, and the canonical payload `[target_store_id, target_incarnation, [[path, version], ...]]`, the exact source version of every value and retire row the run exports, paths in order. Core refuses a bundle whose target store ID, target incarnation, key hash or list differs from the run (`export approval mismatch`). The single-path `Export` with an empty payload keeps its bytes. `ccsd-approver show` prints the target store ID, target incarnation, recipient key hash and every path and version, and refuses to sign a sync payload that does not decode.

Execution is a compare-and-swap inside the consumption transaction: core loads the target, recomputes its canonical state hash, and requires `store_incarnation`, `target_version` and `expected_base_hash` to equal the signed values. Any mismatch returns `stale_precondition`, consumes nothing, and requires a new request and new signatures; core never substitutes the current version. Two approved mutations of the same base serialize through the single writer, so exactly one succeeds and the second fails its precondition. A human-readable diff is review material, not the binding.

Signature input is SHA-256 of the exact ASCII domain separator `CCSD-APPROVAL-v1` followed by the canonical request bytes. Hash exactly once before the prehashed signature operation; adapters must not accidentally double-hash. Signature envelopes bind approver ID and key ID to the request hash. Core verifies against its enrolled public keys, counts distinct approver identities once regardless of key count, checks revocation, and rejects mixed request hashes. Hardware keys should be dedicated to this domain.

Core generates nonce and operation ID, journals a pending request, and accepts only that pending request. Maximum request validity is 10 minutes, with 30 seconds allowed future issuance skew; expiration has no grace. Record a monotonic deadline in a running process; detect backwards wall-clock changes, and block pending approvals after restart until clock health is established. Quorum absence or expiry denies execution; a new request requires new signatures.

Before execution, recheck current policy/roster epochs and authorization, then atomically mark the operation consumed and append its audit intent. Exactly-once local state mutation requires the same transaction where possible. External effects use operation IDs and provider idempotency/reconciliation: a crash after consumption yields `outcome_unknown`, not automatic re-execution. Return recorded terminal outcomes on retry. Pending requests referencing a changed epoch, a changed target version or state hash, or an older store incarnation become stale. Retain consumed IDs and epoch/checkpoint state across restarts; backup restore requires ADR 0005 and cannot rely on a nonce cache alone, because a restore starts a new incarnation that invalidates every pending request and share envelope from the old one.

## Enrollment and reviewer interface

Initial team bootstrap on a trusted host generates store ID, proposed policy, and roster. Each independently provisioned device proves possession and signs the same bootstrap digest; the administrator verifies human identity and device custody out of band. Configure `2 ≤ M ≤ N`; keep recovery devices under distinct custody. Development single-admin mode is a separate mode with Tier 2 disabled.

Roster changes, key replacement, policy changes, and recovery use the existing quorum and increment the relevant epoch. New keys prove possession. No automatic M reduction on lost devices; without enough remaining approvals, recovery requires an already established valid recovery path or is unavailable. Distinct device claims alone are insufficient; attestation support is a hardware validation question, not a generic guarantee.

The CLI fetches the complete request/payload over an authenticated channel, renders every security-relevant field, and for policy changes shows canonical structured values plus the semantic diff. It verifies payload hash locally before signing. Notification messages contain request IDs/links only and cannot approve. Requester-device exclusion relies on enrolled device identity and operator custody; a hostname supplied in a request is not trusted. Approver keys must not be installed on the core/requesting host in team mode.

## Consequences and alternatives

Independent signatures simplify audit and hardware integration but increase bundle size. Threshold signatures and generic claims of arbitrary token compatibility are deferred. Burning a nonce after the external effect would allow crash replay; consuming first instead requires explicit unknown-outcome handling. Unavailable quorum causes reduced availability by design.

## Validation

Golden encodings across CLI/core; duplicate identities; altered payload/recipient; stale epochs; bad/expired signatures; noncanonical CBOR; nonce collisions/replay; clock rollback; concurrent execution; crashes before/after consumption and external effect; enrollment/key replacement; real hardware signing and separate-device ceremony. Any unsupported profile blocks team release.

AR-03 counterexamples, owned by M3 with the state model landing in M1: approve an export of `/team/key` at version 7, activate version 8 by another authorized operation, then execute the old bundle; the result must be `stale_precondition` with no export. Race two approved policy changes against the same base epoch; exactly one applies. Restore into a new incarnation and replay pending bundles and Tier 2 share envelopes from the old one; all are rejected. Only the originally bound operation may execute, once.
