# ADR 0032: Complete audit deadline gates and restart shipping

**Status:** Proposed. Built and proven on a local multi-process deployment (one UID): real `ccsd`, shipper, sink and verifier processes. No two UIDs, no two hosts, no real object-lock store, no hardware seal.
**Date:** 2026-11-15
**Scope:** [ADR 0011](0011-audit-receipts.md), [ADR 0021](0021-receipt-verification-in-core.md), [ADR 0023](0023-offhost-audit-sink-and-verifier.md), [ADR 0024](0024-audit-shipper-wire-and-daemon.md), [architecture §5](../architecture.md#5-audit-and-availability), feature `ccsd-m5-audit-deadline-gates-complete-and-restart-shipping`.
**Reviewers / acceptance evidence:** `crates/core/src/audit_gate_tests.rs`, `crates/core/src/receipt_ops_tests.rs`, `crates/audit/tests/ship_process.rs`, `crates/audit/tests/epochs.rs`. Advisory, local development host. Tier: local multi-process.
**Supersedes / superseded by:** Replaces two limits of ADR 0024: "gate coverage is partial" and "records of earlier epochs are not shipped, the verifier is given the new key by file". Nothing else in ADR 0024 changes.

## Decision

### Gates

- **Every operation that grants authority or releases a secret is behind the gate.** `Inner::audit_gate` is the one check (ADR 0024). It refuses with code 22 (`AuditDeadline`) once 60 s pass with unacknowledged records and no valid receipt, and a valid receipt lifts it. Added here: renewal (`renew_session`), static secret release and its environment form, password hash release, SCRAM verifier release and its environment form, broker release (`release_to_broker`), provider mint (`begin_mint`), the App JWT signing, `KeySign` and `KeySignTyped`. Already gated by ADR 0024: prepare, bind, use, proxy and database authorization and reauthorization. `operator_bind_session` goes through prepare and bind.
- **Where the gate sits.** First among the checks after `require_normal`, so an unauthorized caller and an authorized one get the same code 22 while core is denied. Only `sign_app_jwt` checks that the caller is a configured broker first.
- **Signing is outside the runtime.** The daemon runs `KeySign` and `KeySignTyped` against the key store and the typed signer. It calls `Runtime::audit_gate_for(uid, action)` first. A refusal is an audit record: action 110 (`KeySign`) or 111 (`TypedSign`), outcome 100 + 22. Without a runtime (nothing ships) nothing is gated.
- **Not gated, with the reason.** Denial, emergency stop, revocation, rotation, monitor records, migration abort and erase, the shipper's own path (pull, receipt, status, tick, epochs, history) and every read. These only narrow authority, end a grant or are the way out of the denial. A new operation must pick a side (see the enumeration test).
- **The enumeration test.** `audit_gate_tests.rs` reads core's source. Every `pub fn` of every `impl Runtime` block must be in the `GATED` table (its body must reach `audit_gate`, `proxy_gate`, `reauthorize_stream` or `prepare_session`) or in the `EXEMPT` table with a reason. A new `pub fn` in neither fails. A gated function whose gate is removed fails. The daemon's two signing calls must follow a `gate_signing` call. `receipt_ops_tests.rs` calls every gated operation before the deadline, after it and after a receipt.

### Restart shipping

- **Wire.** Types 210 to 212 (`ccsd-protocol::audit_wire`, 210 to 219 are taken): `AuditEpochsRequest`, `AuditEpochs`, `AuditHistoryPull`. `AuditHistoryPull` is answered by the existing `AuditBatch` (171). No new refusal code and no new `ReceiptSetup` default: `verifiers` is a set of UIDs, empty unless `verifier_uid` is in the `--audit-shipper` file.
- **Core serves history from the journal.** Each start journals `Started { epoch, audit_key, prev_head }`, and every audit record sits in the journal. `audit_epochs` lists the epochs of the incarnation: key, genesis binding (`prev_head`), record count and head hash. `audit_history` returns the signed records of one epoch above a sequence. Core replays the journal read-only per call. The shipper UID may call both, the verifier UID (`verifier_uid`) the epochs only. The current epoch's receipts and deadline are unchanged.
- **The shipper resumes at the sink's retained head.** Before it ships the current epoch it asks core for the epochs, asks the sink which sequences of each earlier epoch it holds, takes the longest run from 1 and pulls the rest. It appends each record at its own sequence. The sink takes the same bytes twice, so a killed shipper repeats nothing that matters. It asks again only when the current epoch changes.
- **The verifier learns keys from core, not from a file.** `ccsd-audit-verifier --serve SOCKET --core-socket PATH --core-uid N` connects to core's socket before each request, checks with `SO_PEERCRED` (`ccsd-peercred`) that the peer runs as `N`, and asks for the epochs. It takes each epoch's key and genesis binding. A key and a binding never change once taken. `--audit-key-file` still works for a verifier with no route to core. It names one key and no earlier epoch.
- **A receipt for the current epoch needs the history.** The verifier signs it only if every earlier epoch of the incarnation is retained in full (the count core names), verifies under that epoch's own key, ends at the head hash core names, and chains: each epoch's `prev_head` is the head of the newest earlier epoch with records, and the current epoch's genesis binds the last. Otherwise it refuses (`EarlierEpoch`, `EpochChain`, `UnknownEpoch`, `EpochChanged`). So core, which advances only on a receipt, stays denied until the history is retained. This is ADR 0021 decision 8 (fail closed on an unknown backlog) for restarts.

## Consequences and limits

- **The authenticated path is the kernel's answer for the peer UID.** In one UID, which is what is proven, the verifier cannot tell core from any other process of that UID. With two UIDs it can. A compromised core host can name any key. That is the trust ADR 0011 already gives core's audit key. It is not a new weakness, and a verifier on another host needs a different channel (not built).
- **History costs a journal replay per pull.** The journal is bounded (`MAX_BYTES`) and a pull returns at most 256 records, so a long history takes many replays. The shipper asks for history only while the sink lacks it.
- **Earlier epochs are shipped but not acknowledged to core.** Core's tracker covers the current epoch. The deadline for a restart is therefore the 60 s of the new epoch, whether or not the history is shipped by then: while it is not, the verifier signs nothing and core is denied.
- **Gate coverage is by source scan.** The enumeration test reads `impl Runtime` blocks. A grant added outside one (another type, a free function) is not seen. The daemon's two signing calls are checked by text. Provider mint, broker release and the App JWT are proven at the runtime, not over the wire, because they need a configured broker.

## Validation

`audit_gate_tests.rs`: every `Runtime` operation is gated or named exempt, every gated one reaches the gate, both daemon signing calls follow `gate_signing`. `receipt_ops_tests.rs` (injected clock): each gated operation is not refused with code 22 before the deadline, is refused after, and is let through after a receipt. Signing refusals are audited (110, 111; outcome 122). Epochs and history from the journal across a restart, and who may ask. `ship_process.rs`: with a dead sink, renewal, secret release, password hash release, key signing, typed signing and prepare are each refused with 22 after the denial and resume when the sink returns. A core restart with the sink down for epoch 1 ships epoch 1 once the sink is up, the verifier learns the new key from core (no key file), core acknowledges, an in-process verifier confirms the chain across both epochs, and a wrong core UID is refused. `epochs.rs`: an earlier epoch missing, a genesis that does not bind the earlier head, a key core did not name, a key changed later and an unknown epoch each get no receipt.

Defeat runs, by hand: removing the gate from `release_password_hash` fails `every_gated_operation_reaches_the_gate` and the after-deadline assertion. Making the shipper skip history fails the restart test (core never acknowledges: the verifier refuses the new epoch).

Not proven: two UIDs, two hosts, a real object-lock store, a hardware seal, a grant added outside an `impl Runtime` block, load, a history of thousands of epochs. Evidence tier: advisory.

## References

[ADR 0011](0011-audit-receipts.md), [ADR 0021](0021-receipt-verification-in-core.md), [ADR 0023](0023-offhost-audit-sink-and-verifier.md), [ADR 0024](0024-audit-shipper-wire-and-daemon.md).
