# ADR 0036: Key rotation gaps: the audit key while core runs, the workload key, the seal service's own KEK

**Status:** Proposed. The audit key rotation and the workload key decision are built and proven on a local multi-process deployment (one UID): real `ccsd`, `ccsd-ctl`, shipper, sink and verifier. The rotation of the seal service's own KEK is designed here and not built: it is its own plan feature (`ccsd-m5-seal-service-kek-rotation`).
**Date:** 2026-11-15
**Scope:** [ADR 0011](0011-audit-receipts.md), [ADR 0022](0022-operator-seal-service.md), [ADR 0026](0026-seal-migration-and-kek-rotation.md), [ADR 0029](0029-seal-migration-wire-and-operator-restore.md), [ADR 0032](0032-complete-audit-deadline-gates-and-restart-shipping.md), `docs/testing-design.md` case D-06, feature `ccsd-m5-key-rotation-gaps-service-kek-audit-key-workload-key`.
**Reviewers / acceptance evidence:** `crates/core/src/receipt_ops_tests.rs` (live rotation), `crates/audit/tests/ship_process.rs`, `crates/core/tests/key_rotation_failure_process.rs`, `crates/core/tests/key_ops.rs`. Advisory, local multi-process, one UID.
**Supersedes / superseded by:** Replaces the limit "the audit key cannot rotate without a start" of ADR 0032 and of the D-06 evidence, and the limit "workload keys do not survive a restart (not built)". Keeps the limit "rotating the service's own KEK is not built" of ADR 0026 and ADR 0029, with a design. Section 2 is amended by [ADR 0040](0040-durable-code-signing-keys-and-release-manifest.md) (`0040-durable-code-signing-keys-and-release-manifest.md`) for code-signing keys only: an administrator's code-signing key is kept in the vault and survives a restart. Section 2 stays the decision for workload keys.

## Context

The key rotation failure tests (D-06) recorded three limits an operator meets when keys rotate on a schedule. A restart is a poor way to rotate the audit key: it opens a window with the deadline of ADR 0021 running. A workload key is lost with the process. The seal service's KEK has no rotation at all.

## Decision

### 1. The audit signing key rotates while core runs

`Runtime::rotate_audit_key(uid)`, an administrator's call, wire type 213 `AuditKeyRotate` (empty body, answered by `AuditEpochs`), `ccsd-ctl audit rotate-key`. Audit action 112 `AuditKeyRotate` (outcome 0, or the refusal). No new refusal code: a caller that is not an `--admin` UID gets `Unauthorized`. Numbers: wire 213 is the first free one after ADR 0032's 210 to 212, and action 112 follows 110 and 111.

The new epoch is the same journal record a start writes, so the replay, the verifier's chain rules and the epoch listing have no new case.

1. The old epoch ends with one record (action 112), signed by the old key.
2. A new key and the new epoch's receipt tracker are built. A failure here changes nothing.
3. `Started { epoch + 1, new key, prev_head }` is journaled and synced. `prev_head` is the hash of the record of step 1, so the new epoch's genesis binds the old epoch's head. This is the publication of the key: `audit_epochs` reads the key from the journal.
4. The signer, the sequence, the chain head and the tracker switch in memory.

Crash rule: a kill before step 3 leaves the old epoch and the record that names the rotation, and the next start opens the next epoch as ever. A kill after step 3 leaves a journal that replays like a restart's, and the next start opens the epoch after it. No step needs a clean stop.

Who learns the key, and how. The shipper already asks for the epochs when the current epoch changes (ADR 0032), so it ships the unacknowledged tail of the old epoch from the journal and then the new epoch. The verifier already asks core's own socket for each epoch's key before it signs, so it takes the new key from the authenticated path of ADR 0032 and checks the chain across the change: the old epoch retained in full, ending at the head core names, and the new genesis binding it. Neither needed a change.

The new epoch's tracker starts as a restart's does: the acknowledgement of the old epoch is not carried, and the 60 s deadline of the new epoch runs from the rotation. A receipt for the old epoch is refused (code 23). The rotation is not gated by the deadline: it grants nothing, and a denied core must be able to start an epoch (named exempt in `audit_gate_tests.rs`). An administrator who can rotate could already restart core for the same effect, so the call adds no authority. The cost is that a rotation while the sink is down still opens a fresh 60 s window of new-epoch records. It is the same window a restart opens.

### 2. A workload key does not survive a core restart

Keys stay in memory. The choice is made on four named facts. It covers workload keys: ADR 0040 amends it for the code-signing key class.

- **A key is a proof of possession for one process and one UID, not an identity.** A workload that needs a stable identity has the vault, the host identity (ADR 0022) or a provider credential. A new key costs one `KeyCreate`.
- **Persisting a private key puts a new class of secret in every vault backup.** The vault holds secrets the operator imported. A workload key made by a peer would join them, so a backup, which ADR 0005 already treats as a copy of the exposure, would hold a signing key nobody imported. Backups restore into a new incarnation, where a key bound to the old store and to a UID that may now mean another account would be wrong by construction.
- **The quota and the delete would become durable commitments.** Today a crash is the delete. A durable key needs a journaled create and delete, a crash rule between them, and an erase that survives a restore.
- **No requirement asks for it.** Rotation of a workload key is a create then a delete by the workload.

What is refused, by name: after any restart, clean or by SIGKILL, `KeySign` and `KeyInspect` with the old key id answer `ErrorCode::UnknownKey`, and so does `KeyDelete`. The old key never returns, and a new `KeyCreate` gives a different key. A workload that must keep one identity across a restart re-creates its key and registers the new public key with whoever trusts it. `keys.rs` states the same.

### 3. The seal service's own KEK: designed, not built

Why it is more than one step: the service holds the KEK and the registry, but the sealed material is in each core's vault, one wrapped data key per entry, bound to the service's epoch and configuration digest. A service rotation must therefore rewrap every registered instance's vault, and one service serves several shards. The registry holds no sealed material, so "rewrap the registry" is an epoch mark per instance, not a re-encryption.

Design for the feature `ccsd-m5-seal-service-kek-rotation`, so the next worker starts from a settled procedure:

1. **Service ops** (service-local numbers, no wire type): `stage` creates `software.kek.next` of epoch E+1 and the service then opens blobs of E and E+1, `mark(instance, E+1)` records in the registry (one atomic save) that the instance has moved, `promote` renames the staged KEK in and keeps the old as `software.kek.retired`, `abort` erases a staged KEK that no instance is marked on, `erase-retired` removes the retired KEK.
2. **Per instance, core drives it.** Core runs the existing migration path of ADR 0026 with the old backend at epoch E and the new backend at epoch E+1 of the same instance: rewrap inside `Vault::resealed`, verify, one `VaultCommit` record, install, then `mark`. The crash rule of ADR 0026 decides the committed file by the manifest hash, and at the next start core finds the service's mark and the vault's epoch and either completes `mark` or stays at E.
3. **`promote` waits for every unrevoked instance to be marked.** A revoked instance does not block. An unmarked shard keeps working at E until then, so no registered instance is lost.
4. **Crash at each service step** recovers to one valid state: a cut `software.kek.next` is erased by the size check that ADR 0026 added, a `mark` is one rename, and a `promote` interrupted between its two renames is finished at open from the marks (all marked and both files present means finish).
5. ADR 0029 item 6's refusal (`OperatorSealMigration` for `seal rotate-kek` on a service-sealed store) is replaced by this procedure when it is built. It stays in force until then.

## Consequences and alternatives

The live audit rotation removes the restart from the audit key's schedule. The workload key is unchanged in code and now has its reason written down and a test. The service KEK stays a known gap with a design.

Alternatives rejected. Rotating the audit key by a signed handover record under the old key naming the new one: the verifier already learns every key from core over a checked socket, so a second path would add a trust rule. A single persisted epoch for the audit key: a restart would then reuse a key across processes, and ADR 0011 gives every epoch its own key. Persisting workload keys sealed in the vault: see the four facts above. Rotating the service KEK by re-registering every instance at a new service: it loses the registry's one-instance-per-store rule for the period.

## Validation

`receipt_ops_tests.rs`: an administrator rotates, others are refused, the epochs list the new key, the old epoch ends with the rotation record, the genesis binds its head, the new records verify under the new key only and the old under the old, `verify_audit_trail` passes across the change and after a restart, a receipt for the old epoch is refused, the rotation works after the deadline. Defeat run: `Config::defeat_skip_epoch_publication` (feature `test-defeat-audit-rotation`) journals no key, the epoch listing then has one epoch, the new records verify under no listed key and the journal does not verify. `ship_process.rs`: real `ccsd`, shipper, sink and verifier, a rotation with no restart (same PID), the old epoch retained in full, core acknowledges the new epoch on a verified receipt, an independent verifier confirms the chain. `key_rotation_failure_process.rs`: two live shards, a rotation on A with B's process, epochs and value unchanged, the store, KEK and workload key unchanged, and a SIGKILL during the rotation over several rounds (the kill landed both before and after the key was journaled): the journal verifies, the store starts, every epoch has its own key and chains. `key_ops.rs`: a new store holds no key, the retired and the kept key answer `Unknown`, and the process test shows `UnknownKey` over the socket after a clean stop and a SIGKILL. Defeat run: `KeyStore::defeat_keep_deleted_keys` (feature `test-defeat-keep-workload-key`) keeps a deleted key and it still signs.

Not proven: two UIDs, two hosts, a real object-lock store, a hardware seal, a rotation under load, a kill at an exact step (the kill lands at an unknown step of the rotation), a rotation with the sink down for a long time, the service KEK rotation (not built). Evidence tier: advisory.

## References

[ADR 0011](0011-audit-receipts.md), [ADR 0021](0021-receipt-verification-in-core.md), [ADR 0022](0022-operator-seal-service.md), [ADR 0026](0026-seal-migration-and-kek-rotation.md), [ADR 0029](0029-seal-migration-wire-and-operator-restore.md), [ADR 0032](0032-complete-audit-deadline-gates-and-restart-shipping.md).
