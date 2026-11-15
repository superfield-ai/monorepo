# ADR 0011: Audit shipping receipts

**Status:** Proposed — sink and verifier integration partly built. Core's receipt check and deadlines exist as a library with unit tests ([ADR 0021](0021-receipt-verification-in-core.md)). The sink and the independent verifier exist as a library and two local processes, proven on a local two-process deployment as one UID ([ADR 0023](0023-offhost-audit-sink-and-verifier.md)). Wired into the runtime and a wire by [ADR 0024](0024-audit-shipper-wire-and-daemon.md) (local two-process, one UID). No real object-lock store, no separate host.
**Date:** 2026-10-02
**Scope:** [PRD P4/P8](../prd.md), [architecture §1 and §5](../architecture.md), [DESIGN.md](../DESIGN.md), adversarial finding [AR-07](../code-reviews/2026-09-28-adversarial-design-review.md).
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** None

## Context

Core denies new grants after 60 seconds without an acknowledged audit record, and the shipper was described as able only to delay or drop events. If core trusted the shipper's acknowledgements, a compromised shipper could suppress that fail-closed rule by acknowledging records it discarded, or replay an old acknowledgement. The shipper's real authority was therefore larger than documented. [ADR 0010](0010-denial-durability-and-fencing.md) depends on this bound being real.

## Decision

The shipper is **not trusted for retention claims**. Acknowledgement state in core advances only on a **receipt** that core verifies itself:

- A receipt is a deterministic CBOR record `[1, store_id, store_incarnation, stream_epoch, sequence, record_hash, retained_at, receipt_key_id]` signed with Ed25519 by a **receipt issuer** named in signed policy. Core verifies the signature against the pinned issuer public key over the local socket; no network is involved in core.
- Core accepts a receipt only if the store ID, incarnation and stream epoch are its own, the sequence is greater than the current acknowledged sequence, `record_hash` equals the hash of core's own record at that sequence, and `retained_at` is within the configured clock skew of core's time. A valid receipt sets the acknowledged sequence to that value; acknowledgement never moves backwards and a receipt for another shard, an older epoch, an unknown sequence, or a mismatched hash is logged as `receipt_rejected` and ignored.
- The fail-closed deadline is computed from core's head sequence and the newest valid receipt: alert after 10 seconds and deny new grants and proxy use after 60 seconds, as architecture §5 states, with the clock health rules of ADR 0001.

The receipt issuer is the sink when the sink can sign receipts under separate administration. When the sink is a plain object store, the issuer is the **independent verifier** already required by architecture §5: it runs off the core host under separate administration, reads retained objects, checks signatures and chain continuity, and signs receipts only for records it has confirmed retained. In that configuration the verifier is the trusted component for retention claims and its compromise consequence is "can falsely satisfy the retention deadline"; the shipper's remains "can delay or drop", which the deadline now detects.

Development mode uses the local file sink, and the shipper's own acknowledgement is accepted; that trust is declared in the audit stream and the operator report, and it is not available in hardened mode.

## Consequences and alternatives

Core gains one signature verification per receipt and one pinned key in policy. Operators of a hardened deployment must run or configure a receipt issuer; a sink without one cannot satisfy the hardened gate. Rejected alternatives: trusting the shipper and widening its compromise consequence in the threat model, which hides the fail-closed bound behind a component designed to be disposable; unsigned sequence acknowledgements; and verifier alarms alone, which inform operators but do not stop core from granting.

## Validation

Owned by M5 sink/verifier integration: a transport that lies about retention, replays a stale receipt, supplies another shard's receipt, a receipt from an older incarnation, or acknowledges a non-retained object must not advance acknowledgement state, and core must deny grants once the deadline passes. The development trust must appear in the report. Record the independent-verifier compromise consequence explicitly in the M5 evidence.

## References

[ADR 0010](0010-denial-durability-and-fencing.md), [architecture §5](../architecture.md#5-audit-and-availability), [DESIGN.md audit section](../DESIGN.md#audit-outages-and-incidents), [review disposition](../code-reviews/2026-09-28-adversarial-design-review.md#current-disposition--2-october-2026).
