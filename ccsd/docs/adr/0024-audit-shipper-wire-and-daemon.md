# ADR 0024: Audit shipper wire and daemon

**Status:** Proposed. Built and proven on a local two-process deployment (one UID): real `ccsd`, shipper, sink and verifier processes. No two UIDs, no two hosts, no real object-lock store, no hardware seal.
**Date:** 2026-11-15
**Scope:** [ADR 0011](0011-audit-receipts.md), [ADR 0021](0021-receipt-verification-in-core.md), [ADR 0023](0023-offhost-audit-sink-and-verifier.md), [architecture §5](../architecture.md#5-audit-and-availability), feature `ccsd-m5-audit-shipper-wire-and-daemon`.
**Reviewers / acceptance evidence:** `crates/audit/tests/ship_process.rs`, `crates/core/tests/audit_shipper_process.rs`, `crates/core/src/receipt_ops_tests.rs`. Advisory, local development host. Tier: local two-process.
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

Not proven: two UIDs, two hosts, a real object-lock store, a hardware seal, core restart shipping, load. Evidence tier: advisory.

## References

[ADR 0011](0011-audit-receipts.md), [ADR 0021](0021-receipt-verification-in-core.md), [ADR 0023](0023-offhost-audit-sink-and-verifier.md).
