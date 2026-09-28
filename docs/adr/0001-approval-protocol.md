# ADR 0001: Approval protocol and approver enrollment

**Status:** Proposed — implementation baseline; security and hardware validation pending.
**Date:** 2026-09-28
**Scope:** [PRD P5/P7](../prd.md), [architecture](../architecture.md), review finding 2.

## Context

Approvals need identical signed bytes, durable replay prevention, explicit enrollment, and fail-closed timeout behavior. A notifier and an approver's self-reported host cannot establish trust.

## Decision

Use independent signatures from M of N enrolled approvers, not FROST. Proposed hardware-compatible signing profile is ECDSA P-256/SHA-256 with fixed 64-byte `r || s` encoding and canonical low-S validation; normalize hardware-produced signatures to low-S in the adapter and qualify hardware APIs and test vectors before enabling team mode. Ed25519 remains the audit scheme, not an assumption about every approval token.

The signed request is the deterministic CBOR fixed-position array:

`[1, store_id, operation_id, nonce, action, target, payload_hash, requester_id, requester_assurance, policy_epoch, roster_epoch, issued_at, expires_at, recipient_key_hash]`.

IDs are 16-byte random values, nonce and hashes 32 bytes; epochs and UTC seconds are unsigned integers; action/assurance are versioned integer enums. Target/requester are bounded UTF-8 identifiers (at most 1024 bytes). Recipient hash is null except for an export, when it is mandatory. Payload is separately available and must hash to the signed SHA-256 digest; empty payload hashes empty bytes. Version 1 canonicalization uses shortest integer encodings, definite lengths, no floats/tags/maps, and rejects noncanonical encodings; compare re-encoded bytes before verifying. Nested operation payload schemas are fixed and versioned too. See [RFC 8949 deterministic encoding](https://www.rfc-editor.org/rfc/rfc8949.html#section-4.2).

Signature input is SHA-256 of the exact ASCII domain separator `CCSD-APPROVAL-v1` followed by the canonical request bytes. Hash exactly once before the prehashed signature operation; adapters must not accidentally double-hash. Signature envelopes bind approver ID and key ID to the request hash. Core verifies against its enrolled public keys, counts distinct approver identities once regardless of key count, checks revocation, and rejects mixed request hashes. Hardware keys should be dedicated to this domain.

Core generates nonce and operation ID, journals a pending request, and accepts only that pending request. Maximum request validity is 10 minutes, with 30 seconds allowed future issuance skew; expiration has no grace. Record a monotonic deadline in a running process; detect backwards wall-clock changes, and block pending approvals after restart until clock health is established. Quorum absence or expiry denies execution; a new request requires new signatures.

Before execution, recheck current policy/roster epochs and authorization, then atomically mark the operation consumed and append its audit intent. Exactly-once local state mutation requires the same transaction where possible. External effects use operation IDs and provider idempotency/reconciliation: a crash after consumption yields `outcome_unknown`, not automatic re-execution. Return recorded terminal outcomes on retry. Pending requests referencing a changed epoch become stale. Retain consumed IDs and epoch/checkpoint state across restarts; backup restore requires ADR 0005 and cannot rely on a nonce cache alone.

## Enrollment and reviewer interface

Initial team bootstrap on a trusted host generates store ID, proposed policy, and roster. Each independently provisioned device proves possession and signs the same bootstrap digest; the administrator verifies human identity and device custody out of band. Configure `2 ≤ M ≤ N`; keep recovery devices under distinct custody. Development single-admin mode is a separate mode with Tier 2 disabled.

Roster changes, key replacement, policy changes, and recovery use the existing quorum and increment the relevant epoch. New keys prove possession. No automatic M reduction on lost devices; without enough remaining approvals, recovery requires an already established valid recovery path or is unavailable. Distinct device claims alone are insufficient; attestation support is a hardware validation question, not a generic guarantee.

The CLI fetches the complete request/payload over an authenticated channel, renders every security-relevant field, and for policy changes shows canonical structured values plus the semantic diff. It verifies payload hash locally before signing. Notification messages contain request IDs/links only and cannot approve. Requester-device exclusion relies on enrolled device identity and operator custody; a hostname supplied in a request is not trusted. Approver keys must not be installed on the core/requesting host in team mode.

## Consequences and alternatives

Independent signatures simplify audit and hardware integration but increase bundle size. Threshold signatures and generic claims of arbitrary token compatibility are deferred. Burning a nonce after the external effect would allow crash replay; consuming first instead requires explicit unknown-outcome handling. Unavailable quorum causes reduced availability by design.

## Validation

Golden encodings across CLI/core; duplicate identities; altered payload/recipient; stale epochs; bad/expired signatures; noncanonical CBOR; nonce collisions/replay; clock rollback; concurrent execution; crashes before/after consumption and external effect; enrollment/key replacement; real hardware signing and separate-device ceremony. Any unsupported profile blocks team release.
