# ADR 0039: ccsd-ctl restore fences the old writer, and the hardened profile has no freshness opt-out

**Status:** Proposed. Built and run as real `ccsd-seal-service`, `ccsd-audit-sink`, `ccsd-checkpoint-store`, `ccsd-ctl` and `ccsd` processes on one machine and one UID. No real infrastructure.
**Date:** 2026-11-15
**Scope:** [ADR 0033](0033-ctl-restore-with-external-freshness.md), [ADR 0027](0027-fencing-wired-into-daemon-and-restore.md), [ADR 0029](0029-seal-migration-wire-and-operator-restore.md), [ADR 0031](0031-external-checkpoint-store.md), feature `ccsd-m5-ctl-restore-fencing-and-hardened-freshness`, finding of the [independent security review](../code-reviews/2026-11-15-m5-independent-security-review.md).
**Reviewers / acceptance evidence:** `ccsd/crates/core/tests/ctl_restore_fencing_process.rs`, `ccsd/crates/core/tests/freshness_restore_process.rs`, advisory, local two-process, one UID.
**Supersedes / superseded by:** None. It lifts "restore with fencing or the operator seal from ctl" from the not-proven list of ADR 0033.

## Context

`ccsd-ctl restore` hard-coded `FencingEvidence::DevelopmentUnfenced` and no fencing config, so the shipped operator path never fenced the old writer. Hardened freshness was opt-in by `--checkpoint-hardened`, so the default run accepted `--development-reset`. P7 (recovery) was proven by library calls only.

## Decision

1. **Fencing is the default.** `ccsd-ctl restore --fencing-config FILE` loads the same file as `ccsd --fencing-config` (ADR 0027). The evidence kind follows the file's mode (`infrastructure`: `TrustedInfrastructure`, `manual`: `ManualAttestation`). `Runtime::restore` writes `fence.log` and the new store starts `fenced`. The report prints `writer_fence <state>`, the new incarnation, the nonce signers must name, and `evidence_owed` (item 1 parts and item 2). A daemon opened on that store with the config refuses every call with `Fence(Fenced)` (code 130) until evidence activates it.
2. **No fencing config means refusal.** Without `--fencing-config` the command refuses (`old writer would not be fenced`) and leaves nothing, unless `--development-unfenced` is given. Then it prints `old_writer NOT FENCED`. The two flags together are a usage error.
3. **The operator seal.** `--seal-socket SOCKET` sets `Config::seal_service`. `--prior-seal-instance HEX32` names the old store's service instance. The fencing config's `old_instance` is the default, as in `Runtime::restore`. The new instance is the config's `new_instance`.
4. **The hardened profile is not optional.** `--profile hardened` forces the hardened checkpoint profile (the `--checkpoint-hardened` flag is then redundant), needs `--checkpoint-publisher-seed-file` (ADR 0031), loads the fencing config under the hardened profile (it refuses `unfenced_activation`), and refuses `--development-reset` and `--development-unfenced` before it touches the store. A store whose checkpoint setup is hardened (`--checkpoint-hardened` alone) already refuses `--development-reset` in `Runtime::restore` (`FreshnessRequired`, ADR 0033).
5. **Numbers.** No wire type, refusal code, audit action or journal record type. New flags only.
6. **Code.** All in `restore_cli.rs`. `programs/ccsd_ctl.rs` changed its usage text only.

## Alternatives

Make fencing optional with a warning: rejected, that is the finding. Default `--profile` to hardened: rejected, it would break the development flow and the daemon refuses hardened on macOS (ADR 0030).

## Validation

`ctl_restore_fencing_process.rs`: the real seal service, sink, hardened checkpoint store and `ccsd-ctl`. Host A (operator seal, hardened checkpoint) stores a secret and is backed up. (1) A restore with fencing and `--seal-socket` prints `writer_fence Fenced` with evidence owed, writes `fence.log`, and a `ccsd` on the store refuses `SecretRelease` with code 130. (2) Without a fencing config, and in the hardened profile without one, the command refuses and leaves no `fence.log` or journal. (3) `--profile hardened` refuses `--development-reset` and `--development-unfenced`. (4) A hardened-profile restore with fencing restores with freshness proven from the store. Defeat run: `--development-unfenced` (what a build that skipped the refusal would do) leaves no `fence.log`, and a daemon on that store passes the fence gate (it refuses only at the policy check, code 3, because a restore carries no policy). The fenced store refuses at the gate with 130. `freshness_restore_process.rs` passes `--development-unfenced` for its development restores.

Tier: local two-process, one UID (a second user needs root and was not used), advisory.

Not proven: activation of the CLI-restored store by evidence (the library partition test `fencing_partition_process.rs` submits evidence; the CLI test stops at fenced), a real two-host network, a hardware seal, a second user, a daemon under `--profile hardened` serving the restored store (the test daemon runs development; its fence config profile differs from the CLI's hardened one only where the daemon starts), a real provider.

## Related

[ADR 0027](0027-fencing-wired-into-daemon-and-restore.md), [ADR 0029](0029-seal-migration-wire-and-operator-restore.md), [ADR 0031](0031-external-checkpoint-store.md), [ADR 0033](0033-ctl-restore-with-external-freshness.md).
