# ADR 0024: Audit shipper wire and daemon

**Status:** Proposed. Built and proven on a local two-process deployment (one UID): real `ccsd`, shipper, sink and verifier processes. No two UIDs, no two hosts, no real object-lock store, no hardware seal. Since 11 December 2026 (review finding R1) the verifier counts a newer incarnation only when its record 1 verifies under a key core named over its checked socket or the pinned key file, in the receipt path and in the alarm thread alike ([ADR 0023](0023-offhost-audit-sink-and-verifier.md), `tests/alarm_process.rs`).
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

Feature `ccsd-lag-threshold-load-tests`, `crates/audit/tests/load_process.rs`. **One host measures local I/O only:** no network between core, shipper, sink and verifier, no object-lock store, one UID. The sink is a local directory with one fsync per record (replaced by batches, see "Shipping speed after the fix"). Release build, 16 cores, 62 GB, ext4 on NVMe, shared with other builds, so the host load is part of each result. Advisory evidence.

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

## Shipping speed after the fix (26 November 2026)

Feature `ccsd-audit-shipping-keeps-pace-under-load`. The 60 s deadline, the 10 s alert and the gated operations are unchanged. Three causes were found by measurement and fixed.

- **The epochs answer replayed the whole journal.** Core now keeps the stream epochs as it appends (`epoch_log` in `runtime.rs`), so `audit_epochs` and `rotate_audit_key` answer from memory. `crates/audit/tests/epochs_cost.rs` fills a stopped core's journal to 2,000 and to 100,000 records, restarts the real `ccsd`, and times the real `AuditEpochsRequest`: median 37 us and 38 us, against 4.7 ms and 235 ms with the old core (the defeat run, same host, same test).
- **History pulls replayed the whole journal 256 records at a time.** Core now reads an earlier epoch once and serves the pulls from that read (`history_cache`, one epoch, dropped when the pull ends). An earlier epoch never changes.
- **The sink made one file durable at a time.** The first fix (one batch per pull, `AuditSink::append_batch`) was not enough: 256 fsyncs one after another cost 256 journal commits, and the cost rose as the sink directory grew (10,000 records took 10 s at first and 55 s after 40,000). A batch is now written under temporary names, every file is fsynced at once (16 threads, so the filesystem commits them together, about 8 times faster in a scratch measurement on this host), the directory is fsynced, the files are renamed in sequence order, and the directory is fsynced again. The sink answers only after the last rename is durable. A name ending `.rec` therefore always holds durable bytes, and a kill at any point leaves a contiguous prefix. The verifier reads a batch of up to 256 objects in one round trip (`read_batch`), and still verifies every signature and every link of the chain.

`crates/audit/tests/ship_process.rs` proves the durability rule with the real sink process: a sink killed between the write and the fsync (test-only `--test-stall-ms`) acknowledges nothing and publishes nothing, and the retry leaves the stream contiguous. The defeat run (test-only `--test-ack-first`, the sink answers before the batch is durable) finds acknowledged records that are not retained.

Same host, release build, other tenants on the disk (the load average and the I/O pressure moved between runs). Logs are under `~/tmp/ccsd-ship-load/`.

| Case | Before | After |
| ---- | ------ | ----- |
| 2,000 records, as fast as made | made 598/s, shipped 509/s at an idle host; made 94/s, shipped 87/s at load 16 | made 124/s, shipped 124/s, receipt gap 0.46 s (load 6.8) |
| 100,000 records, as fast as made | made 119/s, shipped 103/s, receipt gap 6.7 s, record age 171 s (the earlier measurement above); made 132/s, shipped 119/s, gap 10.1 s, record age 119 s (after the epochs and batch fixes, before the parallel fsync) | made 159/s, shipped 159/s, receipt gap 0.47 s, record age 0.76 s, at most 83 unacknowledged, 0 refused (load 6.2) |
| 100,000 records, 500/s offered | not run before | made 165/s, shipped 165/s, receipt gap 0.42 s, 0 refused (load 6.6) |
| 100,002-record backlog, sink returns | 1,227 s to lift the denial (81/s) | 186 s (536/s, load 6.5). 253 s (394/s) before the parallel fsync |

- **The shipper now keeps pace with whatever core makes.** The two 100,000-record runs shipped exactly as fast as core made records, with the receipt gap under 0.5 s. The 2,000-record and 100,000-record runs shipped at 124/s and 159/s, within a factor of 2.
- **The made rate is core's own journal fsync, not shipping.** At 500/s offered the host made 165/s, so the 500/s case was not reached here. On an idle disk the 2,000-record run made 598/s. The 100,000-record run made before the parallel fsync, while the disk showed 32 to 53 percent full I/O stall from other tenants, had a receipt gap of 10.1 s, and the 500/s run of that time a gap of 32 s. The host's disk set those gaps. Whether the 500/s case holds on a quiet host is not shown.
- **One host.** The measurement still covers local I/O only: no network, no object-lock store, one UID.

## Group commit of core's journal (26 November 2026)

Feature `ccsd-core-journal-group-commit`. The ceiling above was core's own journal: one fsync a record, under the state lock. Session prepare, bind and use, and the shipper's epochs, pull, receipt, acknowledgement and status, now join the group commit the broker calls already used ([ADR 0013](0013-postgres-static-key-broker.md) step 5). Each writes its records under the state lock and answers after a shared fsync. The caller that runs the fsync holds the group open for at most 2 ms or 64 KiB, and not at all while a caller that holds the lock waits. A single sequential caller therefore pays at most 2 ms more.

- **Nothing leaves core before it is durable.** No reply, grant or refusal, goes out before every record it wrote or saw is fsynced. A pull, an epochs answer and a status name durable records only, and a history pull stops at the epochs answer's last record. A failed fsync fails every call of its group as `JournalFault` and stops the runtime. Session views, epochs, pulls and status are then refused ([ADR 0010](0010-denial-durability-and-fencing.md), "Journal faults"), and the restart reconciles.
- **Kill test.** `crates/core/tests/journal_group_process.rs` kills the real `ccsd` after a group is written and before its fsync, then cuts the journal at the last fsynced offset, as a power loss may. Every answered operation is in it, and both the cut and the uncut journal restart as one contiguous chain. The defeat run (answer before the fsync) loses answered operations. `crates/core/src/journal_group_tests.rs` covers the failed fsync, the shipper's answers and the 2 ms latency bound. This simulates a power loss. It does not prove the disk keeps what fsync reports.

The load run of the criterion, same host, release build, all three load tests at once (`CCSD_LOAD_RECORDS=100000 CCSD_LOAD_RATE=500 cargo test --release -p ccsd-audit --test load_process -- --nocapture`). The test then failed under 400 records a second made. Logs are under `~/tmp/ccsd-group-load/`.

| Run | Made /s | Shipped /s | Receipt gap | Record age | Refused (code 22) | Host (1 min load, full I/O stall over 10 s) | Result |
| --- | ------- | ---------- | ----------- | ---------- | ----------------- | ------------------------------------------- | ------ |
| 1   | 167     | 166        | 28 s        | 28 s       | 0                 | load 7 to 69, stall up to 70 percent, other builds and test runs | failed the 400 floor |
| 2   | 420     | 420        | 0.35 s      | 0.45 s     | 0                 | load 7 to 14, stall about 8 percent         | passed |

- **The rate still follows the disk.** Four sequential clients give a group of at most four, so the made rate is about four records per fsync and wait. A busy disk (run 1) stays far below 400. Run 2 passed with a small margin. A single `fdatasync` probe on the same filesystem read 779 a second (median 0.9 ms) just before run 2, and 68 a second (90th percentile 75 ms) shortly after run 1.

Three reruns of the same command on the merged head `ec1183ede`, 26 November 2026. Logs are under `~/tmp/ccsd-group-load/rerun/`. The floor of the criterion is now at least 380 records a second made at normal load (1 minute load under 15, I/O pressure under 20 percent). `load_process.rs` now asserts the same floor: it samples the 1 minute load and the full I/O stall during the run, requires 380 a second only when the highest of each stays under the bounds, and otherwise prints `not graded: load X, io Y` with the measured rate and checks only code 22 and the receipt gap (feature `ccsd-load-test-grades-by-host-load`).

| Run | Made /s | Max receipt gap | Max record lag | Refused (code 22) | Host                                                      | Against 380 |
| --- | ------- | --------------- | -------------- | ----------------- | --------------------------------------------------------- | ----------- |
| 1   | 183     | 13.17 s         | 24.35 s        | 0                 | not normal: load spiked to 88, full I/O stall up to 78 percent | not counted |
| 2   | 415     | 0.27 s          | 0.52 s         | 0                 | load 10 to 15, full I/O stall 0 to 15 percent             | met         |
| 3   | 397     | 0.41 s          | 0.54 s         | 0                 | load 9 to 13, full I/O stall 4 to 17 percent              | met         |

Run 1's receipt gap passed the 10 s alert and stayed under the 60 s denial.

Runs of the graded test (feature `ccsd-load-test-grades-by-host-load`), 8 December 2026, release build in the CI image on a shared host, `CCSD_LOAD_RECORDS=100000 CCSD_LOAD_RATE=500` unless noted. Logs are under `~/tmp/ccsd-grade-load/`. "Max load" and "max io" are the highest 1 minute load and full I/O stall sampled by the test during the run.

| Run | Made /s | Max receipt gap | Refused (code 22) | Max load, max io | Graded as | Result |
| --- | ------- | --------------- | ----------------- | ---------------- | --------- | ------ |
| A   | 310     | 0.12 s          | 0                 | 12.6, 13.8       | required  | failed the 380 floor |
| B   | 295     | 0.12 s          | 0                 | 27.6, 7.4        | not graded | passed code 22 and gap checks |
| C   | 265     | 0.14 s          | 0                 | 18.0, 10.7       | not graded | passed code 22 and gap checks |
| D   | 307     | 0.12 s          | 0                 | 10.8, 17.2       | required  | failed the 380 floor |
| E   | 254 (20 000 records, 20 `sh` burners for at most 600 s) | 0.90 s | 0 | 38.8, 0.0 | not graded | passed code 22 and gap checks |

- **The test grades as written.** Runs B, C and E are over the load bound and print `not graded: load X, io Y` with the rate. They still check code 22 and the receipt gap. Run E used a load generator of 20 busy loops started and stopped by the run script.
- **The 380 floor was not reproduced on this host today.** Runs A and D were inside the bounds and made 310 and 307 a second, under the 380 the three reruns above met (415, 397). The disk and the other builds on the shared host were not the same. This is a finding about core's rate on this host, not about the grading. The floor stays at 380 until a run on a quiet host says otherwise.

## Journal compaction and sizing (9 December 2026)

Feature `ccsd-broker-connection-design-docs` (decided from canon; the owner delegates technical calls). Core's journal is bounded: replay refuses a journal over `MAX_BYTES` (64 MiB) or `MAX_RECORDS` (1 048 576), and so does an append that would cross one. Nothing took the bound back. On carbonext staging, 8 December 2026, the journal held 67 108 659 bytes after about 6.4 hours (about 267 000 records, about 251 bytes each), core wrote `journal.fault`, and every request was refused as `JournalFault` (code 25). The only way back was a new store, which lost the vault, the roster, the policy and the first-admin hash. This section is the rule that replaces that.

- **Compaction after shipping and verification.** Core compacts when the audit shipper's records up to the acknowledged sequence are verified by a receipt ([ADR 0021](0021-receipt-verification-in-core.md)) and the journal has passed the compaction threshold (half the bound). It writes a snapshot of the replayed state, durable and checksummed, then starts a new journal that begins at the snapshot, and then removes the old journal from use. A torn snapshot is never read. A crash between the two steps leaves the old pair in use. The audit hash chain continues across the switch, and the records already shipped stay retained by the sink, so the chain verifies from the sink's copy. Where no shipper runs, nothing is verified as shipped, so core compacts nothing and relies on the warning below. Implemented by `ccsd-journal-compacts-and-warns-before-its-bound`.
- **A warning before the bound.** At 75 percent of either bound (48 MiB or 786 432 records) core audits one warning record, reports the fill level in `ccsd status` and its monitor, and logs it. At 100 percent it refuses as `JournalFault` as before. The warning is outside the group commit's cost: it writes once per episode.
- **An operator recovery path that keeps the vault.** An operator holding the administrator UID runs `ccsd-ctl journal compact` against a stopped store, or `ccsd --compact-journal` at start, to snapshot and rotate a journal already at or over the bound. It reads the old journal past the bound, writes the snapshot and a new journal, keeps the vault, the roster, the policy and the first-admin hash, and leaves the old journal as `journal.log.old` until the operator removes it. A store faulted by a full journal is recovered this way, and a new store is never the answer. The same feature builds it.
- **A sizing rule in records per day.** One host writes records per day = (grants + refusals + revokes + connection ends + renewals + audit events) per second times 86 400. Bytes per day is that times about 251. The journal fills in 64 MiB divided by bytes per day, so 267 000 records is the bound at that size. Measured on staging, the poll of ADR 0013 step 5 alone wrote 35 000 records a day for one idle open connection, so 30 connections filled the journal in about 6 hours. With no record for an unchanged grant ([ADR 0010](0010-denial-durability-and-fencing.md), "What a journal record is for"), an idle connection writes none. A host plans for the records per day of its changes and keeps that under the compaction threshold between two compactions. The 19-day figure of ADR 0035 counts session renewals only and leaves out the reauthorization records, so it is wrong by a wide margin for a host with open brokered connections. The feature that compacts the journal states the measured fill rate per renewal.

Implemented (9 December 2026, `ccsd-journal-compacts-and-warns-before-its-bound`):

- **What the compaction writes.** One new journal, not a separate snapshot file: the records of the shipped prefix that a replay needs, without their signed audit records, then `Compacted` records (journal type 41) that carry each removed epoch's key, genesis binding, record count and head hash, the newest audit hash, the fence step records and the signing refusal summaries the removed audit records fed. The records after the cut stay as they are. The file is written under `journal.log.new`, locked, chained from zero and fsynced, then renamed over `journal.log` and the directory fsynced, so a crash before the rename leaves the old journal in use and a torn new file never has the journal's name. What is dropped: `ProxyIntent`, `AuditOnly`, `SecretReleased`, `VaultBackedUp` and `CleanShutdown` records, `Started` events (their state is in `Compacted`), and the bind and renewal records of sessions already closed. The vault commits, policy, roster, sessions, denials, leases, rotation jobs, monitor state and migration stay, so the journal still grows with them. The audit verifier (`verify_audit`) and the epochs answer read `Compacted` and continue the chain across the switch. `audit_history` answers by sequence, so a pull continues from what the sink holds.
- **When core compacts.** `Runtime::receipt_tick` (the daemon calls it every second) compacts a journal past half of either bound once a verified receipt (`Trust::Receipts`; never the development trust's own acknowledgement) covers audit records of the current epoch, and it cuts at the acknowledged sequence. It tries once for each acknowledged sequence. Callers waiting on a group commit are not confused: the end counter keeps counting up across the switch.
- **The warning.** At 75 percent of either bound core writes one audit record (action 118, `JournalNearBound`) per episode and logs one line to standard error that names the fill and `ccsd-ctl journal compact`. The fill level is in `Runtime::journal_fill` and in `audit_status` (`AuditStatusWire.journal_percent`, wire 175). A compaction that brings the journal under 75 percent ends the episode and is audited (action 119, `JournalCompacted`).
- **The operator path.** `ccsd-ctl journal compact --store DIR` on a stopped store (a running core holds the journal lock and the command refuses). It reads the journal past the bound, writes the compacted journal for the whole store and leaves the old one as `journal.log.old`, which it never overwrites. No other file of the store is touched. The old journal holds the audit records the new one does not: ship them to the sink, then remove it. `ccsd --compact-journal` at start is not built.
- **Residual risk: core has no guard of its own.** Core cannot see the sink. It cuts at the sequence of a verified receipt for the current epoch and trusts the verifier's ADR 0032 gate that every earlier epoch is retained before such a receipt is signed. A verifier without that gate (never given core's epochs), or a pinned receipt key that is wrong, makes core drop signed audit records of earlier epochs that no sink holds. `ccsd/crates/audit/tests/journal_compaction_gate.rs` proves the gate protects them and, in its defeat run, shows the loss without it.
- **Not done here.** Sessions, leases, rotation jobs and monitor cursors are kept whole, so a host that opens many sessions still grows the journal and the memory of core. A store with no receipt setup compacts nothing and relies on the warning.

## References

[ADR 0011](0011-audit-receipts.md), [ADR 0021](0021-receipt-verification-in-core.md), [ADR 0023](0023-offhost-audit-sink-and-verifier.md).
