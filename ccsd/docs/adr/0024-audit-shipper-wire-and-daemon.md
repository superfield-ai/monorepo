# ADR 0024: Audit shipper wire and daemon

**Status:** Proposed. Built and proven on a local two-process deployment (one UID): real `ccsd`, shipper, sink and verifier processes. No two UIDs, no two hosts, no real object-lock store, no hardware seal.
**Date:** 2026-11-15
**Scope:** [ADR 0011](0011-audit-receipts.md), [ADR 0021](0021-receipt-verification-in-core.md), [ADR 0023](0023-offhost-audit-sink-and-verifier.md), [architecture §5](../architecture.md#5-audit-and-availability), feature `ccsd-m5-audit-shipper-wire-and-daemon`.
**Reviewers / acceptance evidence:** `crates/audit/tests/ship_process.rs`, `crates/audit/tests/load_process.rs`, `crates/core/tests/audit_shipper_process.rs`, `crates/core/src/receipt_ops_tests.rs`. Advisory, local development host. Tier: local two-process.
**Supersedes / superseded by:** None. It wires ADR 0021 and ADR 0023 into the running daemon. [ADR 0032](0032-complete-audit-deadline-gates-and-restart-shipping.md) completes the gates and ships earlier epochs after a restart, which lifts the two limits named under Gates and Consequences.

## Decision

- **Wire.** Types 170 to 175 (`ccsd-protocol::audit_wire`): `AuditPull`, `AuditBatch`, `ReceiptSubmit`, `ShipperAck`, `AuditStatusRequest`, `AuditStatus`. Refusal code 22 is `AuditDeadline`, code 23 is `Receipt(reason)`. Audit action 54 is `ReceiptAlert`. Only the configured shipper UID may pull, submit or acknowledge. The shipper UID, an administrator or a responder may read status. Other UIDs get `Unauthorized`.
- **Records.** Core keeps its unacknowledged signed records of the current stream epoch in memory, at most 65536. A pull returns them from the acknowledged sequence on, so the shipper keeps no state and a restart resumes there. Past the bound core stops keeping records, the stream has a gap, the verifier will not sign across it, and core stays denied.
- **Receipts.** `ReceiptSubmit` goes to the ADR 0021 tracker. The pinned issuer keys are `ccsd --receipt-issuer-key KEYID:PUBKEY`. With one, only a verified receipt advances the sequence. Without one, the shipper's own acknowledgement is trusted, declared as audit action 53 at start (development trust). `--profile hardened` needs a pinned key and a shipper. The daemon still refuses `--profile hardened` on Linux, so "hardened" in the evidence means receipts-only trust.
- **Gates.** Prepare, bind, use, and proxy or database authorization (`proxy_gate`, which includes reauthorization) refuse with code 22 once the tracker says Deny (60 s). A receipt lifts it. Not gated here: renewal, secret release, provider mint, key signing (gated by [ADR 0032](0032-complete-audit-deadline-gates-and-restart-shipping.md)), denial (never gated).
- **Audit of the deadline.** A thread of the daemon calls `receipt_tick` every second. It audits the 10 s alert (outcome 0) and the start of the denial (outcome 122) once per episode. Advances are audited at most once a minute. Rejections are audited at most 32 a minute, so a hostile shipper cannot grow the journal without bound.
- **Processes.** `ccsd --audit-shipper FILE` (JSON: `uid`, `gid`, `sink_socket`, `verifier_socket`, `poll_ms`) starts `ccsd-audit-shipper` under that UID and starts it again when it exits, with the monitor's backoff. The shipper lives in `ccsd-audit` (not in core as first planned) because it needs the sink client and that crate depends on core. `ccsd-audit-verifier --serve SOCKET` serves receipt requests from the shipper, stamps `retained_at` with its own clock, and reads the pinned core audit key from a file before each request.

## Consequences and limits

A stolen verifier key or a compromised verifier can still satisfy the deadline falsely (ADR 0011, ADR 0023). A restart of core is a new epoch and a new sink stream. Here records of earlier epochs are not shipped (the journal holds them), ADR 0021 decision 8 (fail closed on an unknown backlog) is not applied and the verifier must be given the new epoch's audit key by file. [ADR 0032](0032-complete-audit-deadline-gates-and-restart-shipping.md) ships them and has the verifier ask core for the key. Gate coverage is partial here, as listed, and complete in ADR 0032.

## Validation

`receipt_ops_tests.rs` (injected clock): pull and receipt, UID rules, forged, wrong hash and shipper-ack refusals audited, flood bound, deadline at 60 s, bind and use gated, alert and denial audited once, development trust declared, hardened refuses it, restart epoch. `audit_shipper_process.rs`: the lying shipper with a pinned issuer, and the defeat run with `--test-defeat-receipt-trust`. `ship_process.rs`: a record to retention and back, a killed shipper restarted with a contiguous stream, a lying shipper (`--test-lie`) retaining nothing and not advancing, a dead sink denying a grant after 60 s and lifting when the sink returns.

Not proven: two UIDs, two hosts, a real object-lock store, a hardware seal, load beyond the measurements below. Core restart shipping is proven under ADR 0032, not here. Evidence tier: advisory.

## Load and backlog measurements (25 November 2026)

Feature `ccsd-lag-threshold-load-tests`, `crates/audit/tests/load_process.rs`. **One host measures local I/O only:** no network between core, shipper, sink and verifier, no object-lock store, one UID. The sink is a local directory with one fsync per record. Release build, 16 cores, 62 GB, ext4 on NVMe, shared with other builds, so the host load is part of each result. Advisory evidence.

**Terms.** The *receipt gap* is the longest time without an advance while records were unacknowledged, sampled every 100 ms from `AuditStatus`. It is what the 10 s alert and the 60 s denial act on. The *record age* is the longest time the oldest unacknowledged record had been waiting. No deadline acts on it. A record is one refused `SessionPrepare`. "Made" is the rate four clients reached at core's socket. "Offered 0" means as fast as they could.

100,000 records each, in the order run:

| Offered /s | Made /s | Shipped /s | Receipt gap | Record age | Most unacknowledged | Refused (code 22) | Load, 1 min, start and end |
| ---------- | ------- | ---------- | ----------- | ---------- | ------------------- | ----------------- | -------------------------- |
| 0          | 119     | 103        | 6.7 s       | 171 s      | 16,031              | 0                 | 15.5, 10.1                 |
| 80         | 80      | 80         | 10.8 s      | 20 s       | 1,574               | 0                 | 12.3, 5.7                  |
| 50         | 50      | 50         | 92.6 s      | 106 s      | 2,242               | 172               | 5.5, 12.2                  |
| 50         | 50      | 50         | 44.2 s      | 92 s       | 2,790               | 0                 | 2.5, 12.5                  |
| 0          | 75      | 54         | 146 s       | 532 s      | 16,367              | 352               | 24.5, 33.6                 |

- **Largest rate measured under the threshold:** 119 records a second made (103 shipped over the run), with the receipt gap under both the 10 s alert and the 60 s denial. It is one run, not a guarantee.
- **The threshold does not hold on a busy host.** Two of five runs were denied, one of them at 50 a second. The longest gap of the fourth run came at a load of 39 (I/O full stall 9.5 percent over 10 s), and of the fifth at a load of 71 (56 percent). The host was not sampled at the third run's gap, so its cause is not known.
- **The gate does not bound how far retention trails.** Every receipt resets the deadline, however old the oldest record is: the first run granted throughout while records waited 171 s. A load that stays above the shipping rate reaches the 65,536-record bound of this ADR, and core then stays denied.
- **The shipping rate falls as the journal grows.** A 2,000-record release run shipped 530 a second, and 502 a second after a later merge of main. The same run beside another build shipped 72 a second, so the rate also depends on the host. By code reading, not profiled: before each receipt the verifier asks core for the epochs and core replays the whole journal (ADR 0032).
- **Journal bound.** The journal took about 251 bytes a record here, so its 64 MiB bound is reached near 267,000 such records, and core then refuses further appends.

**Backlog across a restart.** 100,002 records were made with no sink (765 s), and core was restarted (0.31 s). The new core granted, then reported denial 59.9 s after the restart and refused a new grant with code 22. The sink was started: the first receipt lifted the denial **1,227 s** later, once the whole earlier epoch was retained and verified, and core had caught up at 1,228 s (about 81 records a second). The earlier epoch was retained with no gap. Load 11.6 at start, 9.0 at end. A large backlog therefore means about 20 minutes of denial on this host after the sink returns.

**Defeat run.** A verifier stopped (`SIGSTOP`) for 70 s under 20 records a second: 211 operations were refused with code 22, the load test's own pass rule failed with "core denied", and the first receipt after `SIGCONT` lifted the denial within 0.1 s.

**What the ordinary test run does.** The same three tests with 2,000 records and a 2,000-record backlog (about two minutes in a debug build). They fail on a denial in the load test, and on a missing denial or no recovery in the other two. `CCSD_LOAD_RECORDS`, `CCSD_LOAD_BACKLOG` and `CCSD_LOAD_RATE` set the larger runs:

```sh
CCSD_LOAD_RECORDS=100000 CCSD_LOAD_BACKLOG=100000 \
  cargo test --release -p ccsd-audit --test load_process -- --nocapture --test-threads=1
```

## References

[ADR 0011](0011-audit-receipts.md), [ADR 0021](0021-receipt-verification-in-core.md), [ADR 0023](0023-offhost-audit-sink-and-verifier.md).
