# ADR 0027: Writer fencing wired into the daemon and restore

**Status:** Proposed. `ccsd-ctl restore` takes the fencing config since ADR 0039 (it no longer hard-codes the development exception). Built and run as three real binaries on one machine and one UID. No real infrastructure.
**Date:** 2026-11-15
**Scope:** [ADR 0025](0025-writer-fencing-state-machine.md) (the machine), [ADR 0010](0010-denial-durability-and-fencing.md), [ADR 0022](0022-operator-seal-service.md), [ADR 0019](0019-shard-enrollment-and-migration.md), adversarial finding AR-06, feature `ccsd-m5-fencing-wired-into-daemon-and-restore`.
**Reviewers / acceptance evidence:** `ccsd/crates/core/tests/fence_wire_process.rs` (real `ccsd`, `ccsd-seal-service` and `ccsd-ctl`) and `ccsd/crates/core/src/fence_ops_tests.rs`, advisory, local two-process, one UID.
**Supersedes / superseded by:** None. It is the wiring ADR 0025 left for a later feature.

## Context

ADR 0025 built the machine as a library. No daemon flag, restore path or wire message called it, so a restored store could activate with only the development exception.

## Decision

1. **Configuration.** `Config::fencing` (`FencingSetup`): the `FenceConfig`, the `LocalItem1` paths, the old instance and the new instance. The `ccsd` flag `--fencing-config FILE` loads it from a JSON file of public keys and paths (`fencing_config.rs`). The profile is the daemon's `--profile`, never a field.
2. **Restore starts fenced.** With `fencing` set, `Runtime::restore` writes `fence.log` (`requested`, then `fenced` because B confirms it serves nothing, with a fresh random nonce) before the new store exists. The development exception is refused there (`FencingRequired`). `TrustedInfrastructure` and `ManualAttestation` are accepted as the statement that evidence will be submitted. The journal's restore record carries evidence kind 2.
3. **The daemon holds the fence.** `Runtime::open` loads `fence.log`. `require_normal` and the session checks refuse with `Fence(Fenced)` (code 130) until the log says `activated`. That covers grants, policy changes, approvals, releases, rotations and every other call `require_normal` guards. There is no timeout. A store directory that holds `fence.log` does not open without `fencing` configured, so dropping the flag does not skip the fence. A damaged log or one that names another store or incarnation does not open.
4. **Wire.** Types 176 to 178: `FenceStatusRequest`, `FenceStatus`, `FenceSubmit`. Types 170 to 175 belong to audit shipping (ADR 0024) and 179 stays free. `FenceSubmit.kind` is item 1, infrastructure record, manual attestation, expiry wait, unfenced exception or activate. Only an `--admin` UID reads or submits. The status shows the state, the missing parts, and the store, instances, incarnation and nonce a signer's evidence must name. The evidence bytes are canonical CBOR (`fencing_wire.rs`) that the signers made elsewhere. Core holds no signing key.
5. **ccsd-ctl.** `fence status`, `fence item1`, `fence expiry-wait`, `fence activate`, `fence infrastructure|manual|unfenced FILE`. A refusal prints core's reason and then the status, so the missing parts show.
6. **`unfenced_activation`.** It needs the quorum and item 1. It is refused in the hardened profile by the machine. The daemon cannot start in the hardened profile today (`platform::check_profile`), so that refusal is proven in the library and the config loader, not in a running daemon.
7. **After activation.** `Runtime::admit_incarnation(uid, carrier, incarnation)` is the one check. It rejects another incarnation than the new one for a connection, approval, share envelope, lease or audit record, and journals audit action 63. Approvals (`team_execute` and the Tier 2 quorum bundle) call it before their own incarnation check, so an old-incarnation approval is refused as `Fence(OldIncarnation)` (code 131).
8. **Numbers.** Wire types 176 to 178. Refusal codes 130 to 138 (typed signing owns 110 to 122) (`FenceFault`, `FENCE_BASE`), audit outcome 160 plus the index. No journal type and no new audit action: audit actions 60 to 63 are ADR 0025's. Test-only cargo feature `test-defeat-fence-gate` and the `ccsd` flag `--test-defeat-fence-gate`.
9. **Planned migration is unchanged.** A shard migration keeps ADR 0019's cooperative fence, whose receipts are its evidence. It does not use this machine, so a migrated target is not held fenced by `fence.log`.

## Consequences and alternatives

A restore into a daemon with fencing configured needs an operator with the signed evidence before anything is served. A restore without `fencing` configured behaves as before (the development exception). Rejected: a new `State::Fenced` in the runtime state enum (every match would change, and the fence has its own durable log), a second durable record in the runtime journal (ADR 0025 chose a separate log), and a timeout.

## Validation

Library tests (`fence_ops_tests.rs`): a restored store refuses a grant and a policy until activated, and a year later still does. Item 1 alone does not activate. Forged and wrong-instance evidence is refused and audited. Each of infrastructure, manual, expiry and unfenced evidence activates. The exception is refused in the hardened profile and below the threshold. Activation survives a restart. A fence log with no configuration does not open. After activation each carrier with the old incarnation is rejected and each is one audit record.

Process test: the real seal service, the real `ccsd` on a library-restored store, the real `ccsd-ctl`. Grant, policy and approval are refused with code 130 while fenced. Each evidence kind is submitted and serving resumes. An approval of the old incarnation is refused with code 131 and one of the new incarnation gets past the check. The defeat run starts `ccsd --test-defeat-fence-gate`: the grant is served while fenced, and the refusal assertions of the other tests fail against it.

Not proven: a real two-host network, a real hardware or host seal, separate machines, a second user, the hardened profile in a running daemon, provider and gateway interfaces (item 1 uses marker files for them), a connection or an audit record that carries an incarnation over the wire (no wire message carries one, so those two carriers are covered by `admit_incarnation` only), a migrated target held fenced. The partitioned host A and the verifier's alarm on A's stream are proven at the local two-process tier by `fencing_partition_process.rs` (feature `ccsd-m5-fencing-partition-two-process`), with the limits stated in ADR 0010.

## References

[ADR 0010](0010-denial-durability-and-fencing.md), [ADR 0019](0019-shard-enrollment-and-migration.md), [ADR 0022](0022-operator-seal-service.md), [ADR 0025](0025-writer-fencing-state-machine.md).
