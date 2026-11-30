# ADR 0037: Seal service KEK rotation

**Status:** Proposed. Built and run as real `ccsd`, `ccsd-seal-service` and `ccsd-ctl` processes with two shards on one service, one machine, one UID. Advisory. No real infrastructure.
**Date:** 2026-11-15
**Scope:** [ADR 0022](0022-operator-seal-service.md) (the service), [ADR 0026](0026-seal-migration-and-kek-rotation.md) (the rewrap path), [ADR 0029](0029-seal-migration-wire-and-operator-restore.md) (which refused this), feature `ccsd-m5-seal-service-kek-rotation`.
**Reviewers / acceptance evidence:** `crates/core/tests/seal_service_kek_rotation_process.rs` (real processes, exact-step SIGKILL, defeat run), `crates/core/src/operator_seal_rotation_tests.rs` (service library).
**Supersedes / superseded by:** Replaces ADR 0029 item 6's refusal of `seal rotate-kek` on a service-sealed store. Supersedes nothing else.

## Context

The service holds the KEK. Each registered core holds data keys wrapped under it, bound to the service's epoch and configuration digest. The KEK could not rotate: replacing it would leave every registered instance's vault unopenable. The old KEK may not go until every instance's vault is rewrapped.

## Decision

1. **Four steps and two actors.** The operator runs the service steps with `ccsd-ctl seal-service SERVICE_SOCKET stage|status|promote|erase-retired`. Each core runs the rewrap with the existing `ccsd-ctl seal rotate-kek`, which on a service-sealed store now means "rewrap this vault to the service's staged KEK".
2. **Stage.** The service makes `software.kek.next` of the next epoch and opens it beside the current KEK. `OP_INFO` reports the staged epoch. Stage is idempotent while staged and refused (`RotationState`) while a retired KEK waits for its erase. Nothing sealed changes and every core keeps serving under the current KEK.
3. **Rewrap per instance.** `Runtime::seal_migrate(RotateKek)` on a service-sealed store connects a seal pinned to the staged epoch and runs the ADR 0026 path unchanged: `Vault::resealed`, `verify_opens`, one `VaultCommit` record, the file renamed in after it. Then core lets its state lock go and sends `mark` (service op 10) for its instance ([testing design, "Time bounds under disk stall"](../testing-design.md#14-time-bounds-under-disk-stall)). The service records the staged epoch in the registry row (saved with write, fsync, rename). With nothing staged the call is refused `RotationState` and changes nothing. Team mode is the ADR 0026 quorum, unchanged.
4. **Core's start under a staged KEK.** The start reads the committed vault file's KEK epoch. When it is the staged epoch the seal is pinned to it, and the start repeats the mark. A core killed after its commit and before its mark is therefore marked at its next start. A core killed before the commit has the old vault, no mark, and blocks the promote.
5. **Promote.** The service refuses (`RotationIncomplete`) while any unrevoked instance has no mark for the staged epoch. A revoked instance does not block it. On success `software.kek` becomes `software.kek.retired` and the staged file becomes `software.kek`, two renames with a directory sync. A repeat after success answers success. From then on the service opens only the new epoch. An instance registered after stage has no mark and blocks the promote until its core rewraps.
6. **Erase.** `erase-retired` overwrites and removes `software.kek.retired`. It is the explicit last step, and it is separate from the promote. It is idempotent. It does not run the per-store restore drill of ADR 0026, because the service sees no vault: the promote's wait is the proof that every unrevoked instance rewrapped.
7. **Crash rule.** A start of the service finishes a promote cut between its renames (no `software.kek`, a staged file, a retired file) before it opens the KEK, so a missing KEK is never replaced by a fresh one. A staged file of the wrong size was cut inside stage, no mark can name it, and it is discarded. Marks and registrations are one registry file.
8. **Numbers.** No wire type, journal record type, audit action or core refusal code is added. The service ops 9 to 13 are service-local like ops 1 to 8. `SealError` gains `RotationIncomplete` (status 6) and `RotationState` (status 7), service-local. A core refusal shows them as `VaultFault::Seal(...)` under the existing refusal code 20. `VaultFault::OperatorSealMigration` still refuses `seal migrate` on a service-sealed store.
9. **One UID.** The service authorizes by socket peer UID only. A registered instance's identity is not a secret, so a process on the allowed UID can stage, mark or promote. Every operator step here is advisory on one UID. A real second user and a real operator authentication are not built.

## Consequences and alternatives

A rotation takes as many core steps as there are instances, so one core that never rewraps holds the promote. The operator revokes a dead instance to release it. After the promote an old backup, sealed under the retired epoch, does not restore under the service: the service opens only the current epoch. The retired file exists until the erase, and a copy of it opens old backups, so the window is a cost. Alternatives rejected: the service rewrapping vaults itself (it sees no vault and would need core's files), a promote with a timeout instead of the mark wait (a slow core loses its vault), and keeping the old epoch open after the promote (the KEK would never retire).

## Validation

`seal_service_kek_rotation_process.rs`, real `ccsd`, `ccsd-seal-service` and `ccsd-ctl`, two shards on one service:
- the whole procedure, with a refused promote while shard B is unmarked, both shards restarting at each point, a refused second stage until the erase, a second full rotation to epoch 3;
- SIGKILL at each of nine service steps (stage before and after the file, mark before and after the save, promote before the renames, between them and after them, erase before and after), then a restart, both shards open their vault, and the procedure runs to the end;
- SIGKILL at each of six core steps (new key, half-written file, before the activation record, after it, after the install, after the mark), then a restart, shard A opens the old or the new vault, the service's waiting count matches the committed vault, shard B's process and vault are unchanged, and the procedure runs to the end.
- Defeat run: the service started with `--test-defeat-rotation-wait` promotes with shard B unmarked, and B's restart then refuses to open its vault. The honest service refuses the same promote.
The kills use the test-only feature `test-kill-at-step`: with `CCSD_TEST_KILL_AT` set the process SIGKILLs itself at the named step. Tier: local two-process, one UID, advisory.

Not proven: a real two-host network, a real hardware or host seal, a second UID, a power cut (a SIGKILL leaves the page cache), a restore of a backup taken before the promote (it does not open by design), a rotation in team mode as a process (the quorum code is the unchanged ADR 0026 path, covered by `seal_migration_tests.rs`), a cut staged file in a process (library test only).

## References

[ADR 0022](0022-operator-seal-service.md), [ADR 0026](0026-seal-migration-and-kek-rotation.md), [ADR 0029](0029-seal-migration-wire-and-operator-restore.md), `docs/engineering-strategy.md` section 4 "Optional external items".
