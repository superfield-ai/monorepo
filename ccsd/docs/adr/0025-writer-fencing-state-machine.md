# ADR 0025: Writer fencing state machine

**Status:** Proposed. The library is built and unit tested, and a local two-process run exists. No wire, no runtime or restore call, no real infrastructure.
**Date:** 2026-11-15
**Scope:** [ADR 0010](0010-denial-durability-and-fencing.md) (writer fencing), [ADR 0022](0022-operator-seal-service.md), [ADR 0019](0019-shard-enrollment-and-migration.md), [ADR 0021](0021-receipt-verification-in-core.md), adversarial finding AR-06, feature `ccsd-m5-writer-fencing-state-machine`.
**Reviewers / acceptance evidence:** `ccsd/crates/core/src/fencing_tests.rs` and `ccsd/crates/core/tests/fencing_process.rs`, advisory, local two-process, one UID.
**Supersedes / superseded by:** None. It builds the state machine ADR 0010 specified and ADR 0019 left design-only.

## Context

ADR 0010 says recovery onto host B proceeds `requested`, `fenced`, `verified`, `activated`, and that B cannot activate without evidence that host A can no longer issue authority. ADR 0019 uses a cooperative fence for a planned move and says the ADR 0010 machine stays design-only. Restore (`custody.rs`) accepts only the development exception.

## Decision

1. **Library, `ccsd-core::fencing`.** A durable state machine in the target store's directory. Time is the caller's clock reading, and a reading below one already recorded is refused. It has no wire message and restore does not consume it yet.
2. **Durable log.** `fence.log` is append-only, fsynced per record, and hash-chained. A torn final record was never acknowledged and is cut on open. Any other damage is `Corrupt`, and the store must be treated as fenced. It is a log of its own, not the runtime journal, so no journal type is added. The log holds digests and times, never a key or a signature.
3. **States.** `requested`, `fenced` (B confirms it serves nothing), `verified`, `activated`. Evidence is recorded only while `fenced`.
4. **Item 1 (future unseal prevented).** Four parts, each recorded only after the [`Item1Backend`] did it and observed it: the old instance's seal binding revoked, its provider identities disabled, its gateway identity removed, the new instance registered at the new incarnation. `LocalItem1` uses the real seal service socket (ADR 0022 revoke and register) and marker files for the provider interface and the gateway trust list, which have no real implementation. A failed part leaves earlier parts recorded and a retry does the rest.
5. **Item 2 (unsealed authority ended), one of three kinds.**
   - Infrastructure: a termination record signed Ed25519 (`ring`) by a pinned key, over `[1, store, old instance, new incarnation, request nonce, terminated_at, not_after, key id]` under the domain `ccsd-fence-termination-v1\0`.
   - Manual: only when the manifest declares `fencing: manual`. A quorum of pinned operator keys (Ed25519, distinct signers, threshold from the roster) signs the same subject under `ccsd-fence-attestation-v1\0`.
   - Expiry wait: accepted only when item 1 is complete and the configured longest credential and lease lifetime has passed since item 1 completed. The provider identities were already disabled, so nothing new could be issued in that time.
   A record is refused when its key is unpinned, its signature is bad, it names another store, instance, incarnation or request nonce, it is expired or not yet valid (30 s skew), or it claims more than 24 h validity. Each refusal is an audit event and leaves the state alone.
6. **No timeout.** Without item 1 and item 2, `verify` and `activate` return the missing parts (`Blocker`) at any clock reading.
7. **`unfenced_activation`.** A quorum-signed exception with a mandatory end condition (text, at most 200 bytes). It replaces item 2 only: item 1 must be complete. It is refused in the hardened profile (`HardenedRefusesUnfenced`), journaled in `fence.log`, raised as audit action 62 (outcome 1, `detail` the digest of the end condition), and shown in `report()` as the residual dual-writer window. Added 27 November 2026 (`ccsd-owed-records-on-every-fault-exit`): `fence.log` is the durable account of every step, so a runtime start writes the audit record (action 60 or 62) of any step the journal lacks before it answers anything ([ADR 0010](0010-denial-durability-and-fencing.md#journal-faults)). That includes `requested` and `fenced`, which a restore writes to `fence.log` alone. An exception counts only once it activated. Extended 27 November 2026 (`ccsd-incident-block-clear-and-remaining-owed-records`): each refused piece of evidence and each rejected old incarnation is a `fence.log` record too, and a start replays its audit record (action 61 or 63) the same way. These records change no state. Each carries the time of the record before it, so it never moves the machine's clock, and its audit `detail` binds its log sequence, so two alike are told apart. A log that does not take one still refuses, and the audit record is owed in memory with sequence 0. A failed append is cut back. A build older than this one reads a log with these records as `Corrupt`.
8. **After activation.** `admit(carrier, incarnation)` refuses a connection, approval, share envelope, lease or audit record whose incarnation is not the new one, and refuses everything before activation. The refusal is audit action 63.
9. **Numbers.** Audit actions 60 to 63 (`FenceStep`, `FenceRefused` with outcome 180 plus the reason, `UnfencedActivation`, `OldIncarnationRejected`). No wire type, journal type or refusal code is added. The numbers 54 to 59 were left to other features. The wire numbers 170 to 179 are reserved for the wire that will carry this machine and none is used.
10. **Test-only switch.** The cargo feature `test-defeat-fencing-evidence` lets a config accept missing or forged evidence. It is for the defeat run only.

## Consequences and alternatives

The machine can be driven and proven without a second host. Restore, the runtime gates and the daemon did not call it at first. [ADR 0027](0027-fencing-wired-into-daemon-and-restore.md) wires them (wire types 176 to 178 of the reserved 170 to 179, because 170 to 175 went to audit shipping). Rejected: a timed activation, trusting the caller to say item 1 happened, and putting the state in the runtime journal (it would add journal types in a hot file for no gain in this slice).

## Validation

Library tests: every transition, each evidence kind valid and forged, expired, wrong instance, wrong incarnation and wrong request, restart in every state, a torn and a damaged log, old-incarnation replay of approvals, leases and share envelopes, and a defeat run in which six refusal tests fail with the evidence check off. Process test: the real seal service process, a real `ccsd` as host A that keeps serving until item 1 and then cannot read its vault, and host B's machine reopened between steps.

Not proven: a real two-host network, a real hardware or host seal, separate machines, a second user (a `sudo -n` probe is printed and was not used), real provider and gateway interfaces, a partitioned rather than stopped host A, and the external verifier's alarm on A's stream.

## References

[ADR 0010](0010-denial-durability-and-fencing.md), [ADR 0019](0019-shard-enrollment-and-migration.md), [ADR 0021](0021-receipt-verification-in-core.md), [ADR 0022](0022-operator-seal-service.md).
