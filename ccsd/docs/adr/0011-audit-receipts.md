# ADR 0011: Audit shipping receipts

**Status:** Proposed — sink and verifier integration partly built. Core's receipt check and deadlines exist as a library with unit tests ([ADR 0021](0021-receipt-verification-in-core.md)). The sink and the independent verifier exist as a library and two local processes, proven on a local two-process deployment as one UID ([ADR 0023](0023-offhost-audit-sink-and-verifier.md)). Wired into the runtime and a wire by [ADR 0024](0024-audit-shipper-wire-and-daemon.md) (local two-process, one UID). No real object-lock store, no separate host. The failure cases of Validation are proven on the same tier (see Implementation status). The whole M5 set runs as one command, `ccsd/scripts/m5-suite.sh`, with its record in [m5-evidence-record.md](../m5-evidence-record.md). Not proven: a real object-lock store, a separate administrative domain, a real two-host network, a real hardware seal.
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

## Implementation status

Feature `ccsd-m5-sink-failure-tests`, 15 November 2026. Tier: local two-process, **one UID** (a second user cannot be used on this host without root, so no case shows a second UID refused). Evidence tier: advisory. The real `ccsd` binary runs with a pinned verifier key. `crates/core/tests/sink_failure_process.rs` is the fault proxy: it sends receipts the pinned key signs, with one field changed.

| Case | Result | Where |
| --- | --- | --- |
| Shipper's own acknowledgement, forged signature, unpinned key, wrong hash | refused, ack 0 | `audit_shipper_process.rs` (cited) |
| Real lying shipper against real sink and verifier | no ack, nothing retained | `crates/audit/tests/ship_process.rs` (cited) |
| Verifier refuses a receipt for a record the sink did not retain, a gap, a fork | no receipt | `crates/audit/tests/verifier.rs`, `epochs.rs` (cited) |
| Real dead sink: alert at 10 s, denial at 60 s, grant refused with 22, sink returns, grants resume | proven | `ship_process.rs` (cited) |
| Replayed stale receipt, another shard (`WrongStore`), an older incarnation, a record core never wrote, a hash nobody retained, retention time far in the past or future, an older stream epoch after a core restart | each refused by name (code 23), each audited, ack unchanged | `every_bad_receipt_leaves_acknowledgement_unchanged_and_each_is_audited` |
| Lies, then 60 s: grant refused with 22, a further lie does not lift it, one valid receipt does | proven | `lies_then_silence_past_the_deadline_denies_grants_and_a_valid_receipt_lifts_it` |
| Sink down, sink full or verifier down (to core: no receipt for over 60 s) | grants refused with 22, a valid receipt lifts it | `sink_or_verifier_silent_for_over_60_s_...` |
| Defeat run: `--test-defeat-receipt-hash-match` skips the hash comparison | a non-retained receipt advances | `defeat_run_without_the_hash_match_a_non_retained_receipt_advances` |

**Verifier-compromise consequence.** Core pins the verifier's public key and checks the receipt's store, incarnation, epoch, sequence, hash and time against its own records. A holder of the verifier's private key therefore cannot name another shard, an older incarnation or epoch, a record core did not write, or a wrong hash. It can sign the true hash of a record nobody retained. Core cannot tell: acknowledgement advances, the 10 s and 60 s deadlines never fire, and an audit record can be lost with no alarm. Retention then rests on the verifier's key and its 0700 directory alone. `a_compromised_verifier_key_acknowledges_records_nobody_retained` states it. A second independent verifier or a checkpoint cross-check (ADR 0031 covers the live head only) would narrow it and is not built.

Not proven: two UIDs, two hosts, a real object-lock store, a hardware seal, a real sink-full condition (modelled as no receipt), the real verifier against a sink that lies by proxy, load.

## References

[ADR 0010](0010-denial-durability-and-fencing.md), [architecture §5](../architecture.md#5-audit-and-availability), [DESIGN.md audit section](../DESIGN.md#audit-outages-and-incidents), [review disposition](../code-reviews/2026-09-28-adversarial-design-review.md#current-disposition--2-october-2026).
