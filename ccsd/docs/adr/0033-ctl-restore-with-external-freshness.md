# ADR 0033: ccsd-ctl restore with external freshness

**Status:** Proposed. Fencing and the hardened profile added by ADR 0039. Review of 11 December 2026, finding C3: a hardened restore takes the checkpoint store from the root-owned install config, not argv (decision 6). Built and run as real `ccsd-audit-sink`, `ccsd-checkpoint-store`, `ccsd` and `ccsd-ctl` processes on one machine and one UID. No real infrastructure.
**Date:** 2026-11-15
**Scope:** [ADR 0005](0005-sealing-and-recovery.md) (restore drill), [ADR 0031](0031-external-checkpoint-store.md), [ADR 0027](0027-fencing-wired-into-daemon-and-restore.md), feature `ccsd-m5-external-freshness-restore-evidence`.
**Reviewers / acceptance evidence:** `ccsd/crates/core/tests/freshness_restore_process.rs` and `ccsd/crates/core/src/restore_cli.rs`, advisory, local two-process, one UID.
**Supersedes / superseded by:** None. It lifts "a wire or ctl surface for the restore" from the not-proven list of ADR 0031.

## Context

ADR 0031 built the external checkpoint and proved the restore refusals with library calls. An operator needs the restore as a command, and the evidence needs real processes for the sink, the checkpoint store, the daemon and the command.

## Decision

1. **An offline command, not a wire message.** `ccsd-ctl restore --backup FILE --store DIR --store-id HEX32 [--kek-dir DIR] --checkpoint-socket SOCKET --checkpoint-key HEX64 [--checkpoint-hardened] [--development-reset]` runs `Runtime::restore` as the invoking user. The new store does not exist yet, so no daemon can serve it and no socket carries the request. The invoker becomes the new store's administrator. Code: `ccsd_core::restore_cli`.
2. **Freshness comes from the store.** By default the freshness is `External`: the newest checkpoint decides. `--development-reset` selects the explicit development exception, which a `--checkpoint-hardened` restore refuses (`FreshnessRequired`).
3. **The report names the result.** It prints the old and new incarnation, the counters, whether freshness is proven, and the runtime state (`ReconcileRequired`). A refusal prints `restore refused: <Refusal>` and exits 1.
4. **Evidence.** Superseded in part by [ADR 0039](0039-ctl-restore-fencing-and-hardened-profile.md): the command now takes `--fencing-config`, `--seal-socket` and `--profile hardened`, and refuses without a fencing config unless `--development-unfenced`. Original text: the evidence was the development exception.
5. **Numbers.** No wire type, refusal code, audit action or journal record type. Test-only: the `ccsd-checkpoint-store` flag `--test-defeat-head-check`, present only in a build with feature `test-defeat-checkpoint-head`.

6. **The checkpoint store is pinned by the install config (review of 11 December 2026, finding C3).** Before, `--checkpoint-socket` and `--checkpoint-key` came from argv, so an operator who ran their own checkpoint store with a fresh seed made any stale backup restore with freshness proven, against "nothing the caller says counts". Under `--profile hardened` the fencing config is the install config: it must belong to root (UID 0) and be writable by no group or other, checked on the open file. Its `checkpoint_socket`, `checkpoint_service_uid` and `checkpoint_key` (all three or none) are required, and `RemoteCheckpointStore` refuses a socket whose kernel peer UID is not `checkpoint_service_uid`. `--checkpoint-socket` and `--checkpoint-key` may be left out, and given they must equal the config's or the restore is refused. Outside hardened argv works as before, the config's pin is used when argv is left out, and its UID is pinned when the sockets match. Code: `fencing_config::load_install`, `restore_cli::checkpoint_target`. Test-only: the `ccsd-ctl restore` flag `--test-install-config-owner UID` (feature `test-install-config-owner`) names the test user as the owner, because a test cannot make a root-owned file. Rejected: a fixed path under `/etc` (no test could run it without root, and the fencing config already carries the seal service's pinned UID and key, ADR 0038).

## Alternatives

A wire message through the daemon: rejected, the target store has no daemon. A `backup` command: not built, the backup is a copy of the committed vault file (`backup_vault` writes exactly those bytes).

## Validation

`freshness_restore_process.rs`: the real sink, checkpoint store and `ccsd` (hardened checkpoint flag), `vault import` through the daemon for two commits, then `ccsd-ctl restore`. The old backup is `StaleBackup` and leaves nothing. The newest restores into incarnation 2, freshness proven, `ReconcileRequired`. The sink directory put back to the earlier snapshot makes the old backup equal the newest checkpoint the sink shows, and the restore is refused (`CheckpointUnavailable`) because the live head differs. A lost sink and store: hardened is refused, `--development-reset` in a hardened restore is `FreshnessRequired`, and development reports freshness unproven. Defeat run: the store started with `--test-defeat-head-check` believes the stale snapshot, the restore passes, and the refusal assertion fails against it. The umbrella names a verifier signature check as the defeat switch. A restored snapshot is validly signed, so no signature check refuses it, and the head comparison is the check that does.

`ctl_restore_fencing_process.rs` (decision 6): under hardened an argv key that differs from the install config, a config root does not own, and a config that pins another UID for the checkpoint store are refused and leave no vault. The config's own store restores.

Tier: local two-process, one UID (a second user needs sudo, which is root, and was not used), advisory.

Not proven: a real two-host network, a real object-lock store, a hardware seal, separate machines, a second user, a writer that can change both the sink and the head directory (the head file is unsigned), a daemon serving the restored store, a backup by wire message.

## Related

[ADR 0005](0005-sealing-and-recovery.md), [ADR 0027](0027-fencing-wired-into-daemon-and-restore.md), [ADR 0029](0029-seal-migration-wire-and-operator-restore.md), [ADR 0031](0031-external-checkpoint-store.md).
