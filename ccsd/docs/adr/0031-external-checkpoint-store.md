# ADR 0031: External checkpoint store

**Status:** Proposed. Built and run as real `ccsd-audit-sink` and `ccsd-checkpoint-store` processes, with `ccsd` and core's runtime, on one machine and one UID. No real infrastructure. Review of 15 November 2026: a publish may not move the counter back (fixed), the publisher is still not authenticated (`ccsd-m5-checkpoint-publisher-authentication`).
**Date:** 2026-11-15
**Scope:** [ADR 0005](0005-sealing-and-recovery.md) (freshness), [ADR 0010](0010-denial-durability-and-fencing.md), [ADR 0023](0023-offhost-audit-sink-and-verifier.md), feature `ccsd-m5-external-checkpoint-store`.
**Reviewers / acceptance evidence:** `ccsd/crates/core/src/checkpoint_tests.rs`, `ccsd/crates/audit/tests/checkpoint.rs`, `checkpoint_process.rs` and `ccsd/crates/core/tests/checkpoint_daemon_process.rs`, advisory, local two-process, one UID.
**Supersedes / superseded by:** None. It replaces the caller supplied `Freshness::Checkpoint` of the restore drill for a configured store.

## Context

A restore proved freshness against a counter the caller supplied. Nothing outside the host held one, so a rolled back vault and journal could not be told from a current one (ADR 0005).

## Decision

1. **The record.** `ccsd_core::checkpoint::Checkpoint`: sequence, hash of the previous signed checkpoint, store ID, incarnation, vault counter, manifest hash, policy hash, roster hash, audit sequence and audit head. Canonical CBOR. The signature is Ed25519 over the domain `ccsd-checkpoint-v1` and the bytes. The key is the verifier's, never core's.
2. **Publish.** After each vault commit (`commit_vault_detail`, so init, import, rotation, migration and the restore's own commit), core calls `CheckpointStore::publish`. The commit stands if the store cannot be reached. Core records the lag, and `backup_vault` retries the publish and refuses with `CheckpointUnpublished` until it succeeds. A start with a store configured also marks the lag, so a crash between commit and publish is covered by the next backup.
3. **The service.** `ccsd_audit::checkpoint_service::CheckpointService` signs, retains each checkpoint in the write-once sink under a derived stream (never the audit stream) and keeps the live head (sequence and hash) in its own 0700 directory. A read checks every signature and link from sequence 1, then compares the chain with the live head. A chain shorter than the head, or an empty sink with a head, is `Stale`. A forged, reordered or gapped chain is `Invalid`. A sink one ahead of the head (a stop between the append and the head file) catches up. Nothing is published onto a stale or invalid chain. The process is `ccsd-checkpoint-store`, reached by `RemoteCheckpointStore` over a 0600 Unix socket, one request per connection, five second deadline.
4. **Restore.** `Freshness::External` takes the newest checkpoint from `Config::checkpoint`, checks the signature against the pinned verifier key and the store ID, then applies the existing rule: a backup counter below it is `StaleBackup`, an equal counter with another manifest hash is `Tampered`. A store that is down, never published, stale, forged or not configured is `CheckpointUnavailable`. Nothing is proven then. With `hardened` set, a caller supplied `Freshness::Checkpoint` and `DevelopmentReset` are `FreshnessRequired`. In development `DevelopmentReset` stays the explicit exception and the report says freshness is unproven.
5. **Daemon.** `ccsd --checkpoint-socket SOCKET --checkpoint-key HEX64 [--checkpoint-hardened]`. The flags go together.
6. **Numbers.** No wire type: the socket pair is private to core and the service, like the sink's, so 200 to 209 stay free. No refusal code: the three new `VaultFault` variants share code 20 with every vault fault. No audit action and no journal record type. Test-only cargo feature `test-defeat-checkpoint-head` on `ccsd-audit`.

## Consequences and alternatives

A rollback of vault, journal and sink is detected as long as the head directory is intact. Rejected: signing with core's audit key (a rooted host would forge its own freshness), and refusing the vault commit when the publish fails (an unavailable store would stop all secret writes).

## Validation

`checkpoint_tests.rs` (in-memory model with the same rules): every commit publishes a chained signed checkpoint, a fresh restore passes and reads freshness from the store, an older backup is `StaleBackup`, a down, empty, unconfigured or wrong-key store is `CheckpointUnavailable` and leaves the target empty, a hardened restore refuses a caller value and `DevelopmentReset`, development reset reports unproven, an unpublished commit refuses a backup until published. `audit/tests/checkpoint.rs` against the real sink: chain, restart, stale, forged, gapped, crash catch-up. Defeat run: with `skip_head_check` (feature `test-defeat-checkpoint-head`) a sink with its newest checkpoint removed reads as fresh. The same test then shows the live head refuses it. `checkpoint_process.rs`: real sink and store processes with disjoint 0700 directories and separate keys, the restore refusals above, and the stale sink defeat on the real files. `checkpoint_daemon_process.rs`: the real `ccsd` publishes a checkpoint for a vault commit, a dead store does not undo the commit, the flags go together. Tier: local two-process, one UID (a second user needs sudo, which is root, and was not used), advisory.

Not proven: a real two-host network, a real object-lock store, a hardware seal, separate machines, a second user, a writer that can change both the sink and the head directory (the head file is unsigned), a crash by process kill between commit and publish, a wire message for the restore (the offline ctl command is [ADR 0033](0033-ctl-restore-with-external-freshness.md)), the verifier key across rotation.

## References

[ADR 0005](0005-sealing-and-recovery.md), [ADR 0010](0010-denial-durability-and-fencing.md), [ADR 0023](0023-offhost-audit-sink-and-verifier.md), [ADR 0027](0027-fencing-wired-into-daemon-and-restore.md).
