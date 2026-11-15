# ADR 0021: Receipt verification in core

**Status:** Proposed. The library is built and unit tested. The runtime gates and the wire are in [ADR 0024](0024-audit-shipper-wire-and-daemon.md).
**Date:** 2026-11-15
**Scope:** [ADR 0011](0011-audit-receipts.md), [architecture §5](../architecture.md#5-audit-and-availability), adversarial finding AR-07, feature `ccsd-m5-receipt-verification-in-core`.
**Reviewers / acceptance evidence:** `ccsd/crates/core/src/receipt_tests.rs`, advisory, local development host.
**Supersedes / superseded by:** None. It records the choices ADR 0011 left open.

## Context

ADR 0011 fixes the receipt record and the acceptance rules. It leaves open where core pins the issuer key, the number types, the clock rule, and what happens after a restart.

## Decision

1. **Library first.** `ccsd-core::receipt` holds the receipt, the Ed25519 check, the acknowledged sequence, the 10 s and 60 s deadlines and the audit events. Time is the caller's clock reading. It has no wire message, no socket and no journal type. The runtime does not call it yet.
2. **Signature.** Ed25519 through `ring`, over the domain `ccsd-audit-receipt-v1\0` and the CBOR bytes. The audit chain stays ES256 (P-256). `rsa` is not used (RUSTSEC-2023-0071).
3. **Receipt types.** `receipt_key_id` is 16 bytes, `store_id` is 16 bytes, `record_hash` is 32 bytes, all other fields are unsigned integers in seconds.
4. **Pinned key.** In development the pinned keys (key id and 32 byte public key) are core configuration. In team mode they come from signed policy: that source is not built. A receipt naming an unpinned key id is rejected before any signature work.
5. **Rejection order.** Decode, pinned key, signature, store, incarnation, stream epoch, sequence above current, core's own record hash at that sequence (no record means rejected), then `retained_at` within 30 s of core's clock (inclusive). Each failure leaves state alone and queues `receipt_rejected`.
6. **Audit numbers.** Audit actions 51 `ReceiptRejected`, 52 `ReceiptAdvanced`, 53 `ReceiptTrust` (46 to 50 belong to other features). Rejection outcomes are 160 and up (`OUTCOME_DENIED_BASE` + 60 + reason). No wire type, journal type or refusal code is added.
7. **Deadline.** Lag starts when core's head first exceeds the acknowledged sequence, and restarts on each valid receipt. At 10 s it is `Alert`, at 60 s `Deny`. Caught up means `Ok`. A rejected receipt resets nothing. A clock reading older than one seen is ignored (ADR 0001 clock rule).
8. **Restart.** The acknowledged sequence is not persisted here. A restart with a head above zero starts at the deny age, so an unknown backlog age fails closed until a valid receipt covers the head.
9. **Development trust.** `Trust::DevelopmentShipperAck` accepts the shipper's own acknowledgement. It is declared as an audit event (`ReceiptTrust`, outcome 1) and in the report text. Start with the hardened profile refuses it.

## Consequences and alternatives

The check is testable without a deployment. Nothing denies a grant in a running daemon until the runtime calls `ReceiptTracker::gate` and journals the events. Persisting the acknowledged sequence in the journal would avoid the fail-closed restart, and is left to the wiring feature.

## Validation

`receipt_tests.rs`: every rule in decision 5, both deadlines with injected time, lifting the denial, the restart, the declared development trust and the hardened refusal. Defeat run: with `test-defeat-receipt-trust`, a forged receipt and a shipper-only ack advance and the 60 s deny never fires.

Not proven: a wire path, the runtime gates, a receipt issuer process, a real sink, signed-policy key pinning, a real two-host network, a hardware seal, separate machines. Evidence tier: advisory.

## References

[ADR 0011](0011-audit-receipts.md), [ADR 0001](0001-approval-protocol.md), [architecture §5](../architecture.md#5-audit-and-availability).
