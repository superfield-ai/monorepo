# ADR 0023: Off-host audit sink and independent verifier

**Status:** Proposed. Built as a library and two processes, proven on a local two-process deployment (one UID). No real immutable store, the wire into core and the runtime gates are in [ADR 0024](0024-audit-shipper-wire-and-daemon.md).
**Date:** 2026-11-15
**Scope:** [ADR 0011](0011-audit-receipts.md), [ADR 0010](0010-denial-durability-and-fencing.md), [ADR 0021](0021-receipt-verification-in-core.md), [architecture §5](../architecture.md#5-audit-and-availability), adversarial finding AR-07, feature `ccsd-m5-offhost-sink-and-verifier`.
**Reviewers / acceptance evidence:** `ccsd/crates/audit/tests/verifier.rs` and `tests/two_process.rs`, advisory, local development host. Tier: local two-process.
**Supersedes / superseded by:** None. It records the choices ADR 0011 left open for the sink and the verifier.

## Context

ADR 0011 makes the receipt issuer the trusted component for retention claims. ADR 0021 built core's side. Nothing issued a receipt. This record fixes the sink interface, the write-once rules of the local sink, what the verifier checks before it signs, and the alarm for an old incarnation.

## Decision

- **Interface.** `AuditSink` in `ccsd-audit` has `append`, `read`, `sequences` and `streams`, plus `overwrite`, `truncate` and `delete`, which always answer `Immutable` for a retained object. A stream is a store ID, an incarnation and a stream epoch. An object is the record's CBOR bytes followed by its 64-byte ES256 signature, at most 2048 bytes.
- **Local sink.** One 0700 directory owned by the sink's account (a directory others can enter is refused at open). Each stream is a subdirectory that is 0500 between appends. An object is created exclusively (`O_EXCL`) and made 0400. The same bytes at the same sequence are a retry and succeed. Other bytes are `Immutable`. Overwrite, truncate and delete are refused by the interface and by the mode: opening a retained file for write or append, removing it, or creating a file beside it fails with a permission error for the owner. Root defeats a mode, so a different owning account is the stronger arrangement and was not probed or required.
- **Two processes.** `ccsd-audit-sink` owns its directory and serves the sink on a 0600 Unix socket. It holds no key. `ccsd-audit-verifier` holds its own Ed25519 seed in its own 0700 directory and reaches the sink only through the socket (`RemoteSink`).
- **The verifier signs only what it read back.** For a receipt at sequence N it reads records 1 to N from the sink and checks each: ES256 signature against the pinned audit key, store, incarnation, epoch and sequence, and `prev_hash` equal to the hash of the previous record (the stream's genesis hash for record 1). It then requires the shipper's claimed hash to equal the hash it read. A missing record is `NotRetained`, a missing record below retained ones is `Gap`, a broken `prev_hash` is `Fork`, a bad signature is `BadSignature`. None of these signs. The receipt is core's own `Receipt`, signed by core's `ReceiptIssuer`, and `ReceiptTracker::accept` takes it (tested).
- **Alarm.** `scan` freezes a stream that is older than its store's newest incarnation at the height first seen. A record past that height is an `OldIncarnationAdvanced` alarm on that scan and every later one. The verifier also signs no receipt for an old incarnation. The window is real: a record retained by an old incarnation before the verifier first sees the newer one is not flagged, so the verifier must scan often. Its state is in memory and a restart refreezes at the current height. A newer incarnation counts only when its stream's record 1 verifies under a key from an authenticated source: an epoch key core named over its checked socket (ADR 0032), or the pinned key file. A sink directory alone proves nothing, because the sink makes one for any stream id a peer names (review finding R1 of 11 December 2026, `ccsd-review-verifier-newer-incarnation-from-authenticated-source`). A stream that claims a newer incarnation than the newest authentic one of its store refuses no receipt and freezes no stream. It is an `UnverifiedStream` alarm, raised once per stream.

## Consequences and alternatives

**Verifier compromise.** A compromised verifier, or a stolen receipt key, can falsely satisfy core's retention deadline: it can sign a receipt for a record the sink never retained, and core accepts it (the defeat run shows this). It cannot alter or forge core's audit records, and it cannot delete what the sink retained. ADR 0011 already states this. It is the reason the verifier runs under separate administration with its own key.

**A real object-lock store is an unbuilt adapter.** The trait is the seam. An S3 object-lock, a WORM appliance or another off-host store is an implementation of `AuditSink` that is not built and not tested here. The local sink does not defend against root on its own host, so it gives no host-compromise retention guarantee. A different owning user and a separate machine are not proven.

Rejected: appending to one file per stream (a truncation then needs only one write bit, and sequences need parsing), and a sink that signs its own receipts (it would be the trusted component and sit on the same host).

## The running alarm

`ccsd-audit-verifier --serve SOCKET --alarm-file F [--scan-interval-ms N]` runs `Verifier::scan` on a timer (default 1000 ms) in its own thread with its own sink handle. Each `OldIncarnationAdvanced` alarm is written to stderr and appended to F, created 0600 in the verifier's own directory, once per `(stream, height)`, also across restarts: on start the verifier reads the alarm file it wrote before. The frozen height of each old stream is kept in `frozen-heights` in `--state-dir`, the verifier's own 0700 directory, with a SHA-256 trailer. It is written atomically (temporary file, sync, rename, directory sync, under a lock) before the verifier signs any receipt, because every receipt request runs the same freeze pass first. A restarted verifier therefore alarms for records an old incarnation retained while it was down. A missing or damaged file makes the verifier refuse every receipt with `FrozenHeights` naming the file, and the scan raises nothing. It never resets the heights. A first start creates the empty file only with `--init-frozen-heights 1`. Operator paging past stderr and the file is not built. The alarm thread reads the same key source as the receipt path before each scan. `tests/alarm_process.rs` runs the real sink and verifier as one UID, with defeat runs (`--test-skip-scan`, feature `test-skip-scan`, and `--test-reset-heights`, feature `test-reset-heights`, and `--test-incarnation-by-name`, feature `test-defeat-incarnation-by-name`, the directory-name rule before R1).

## Validation

Library tests: write-once and on-disk mode, a receipt for a retained record that core accepts (and refuses for another incarnation), no receipt for a missing record, a gap, a fork, a tampered signature or a foreign key, and the old-incarnation alarm. Defeat run: with the test-only feature `test-defeat-verifier-readback` the verifier signs for a record the sink does not hold, and core accepts it. The two-process test runs both binaries with disjoint 0700 directories and separate keys as one UID. Not proven: two UIDs, two hosts, a real object-lock store, a hardware seal, a wire from core to the verifier, a heights file rolled back to an older valid copy, or load.

## References

[ADR 0011](0011-audit-receipts.md), [ADR 0010](0010-denial-durability-and-fencing.md), [ADR 0021](0021-receipt-verification-in-core.md), [architecture §5](../architecture.md#5-audit-and-availability).
