# ADR 0019: Shard enrollment and migration

**Status:** Proposed. Written before the code, as [testing design](../testing-design.md) "Before enabling the relevant capability" requires. Evidence is two local store directories and synthetic secrets, and no real host, credential or provider (owner direction of 14 November 2026).
**Process evidence (15 November 2026, `ccsd-m5-shard-access-enrollment-tests`):** `crates/core/tests/shard_access_enrollment_process.rs` refuses a reused bundle (`TargetNotEmpty`, `Tampered` under a new one-time key) and a begin receipt with another manifest hash or migration id (`MigrationMismatch`), in the test process, one UID, advisory. The expiry was added by `ccsd-m5-enrollment-token-expiry` (see "Enrollment token expiry" below). `ccsd_core::runtime` re-exports `BeginReceipt`, `TargetSession`, `MigrationStanding` and `ReceiveReport` for that test.
**Recovery evidence (15 November 2026, `ccsd-m5-shard-recovery-tests`):** D-05 and D-09 in `crates/core/tests/shard_recovery_process.rs` on two live shards, one UID, advisory: a provisioning crash reconciles to the same store with one writer and one enrollment, and a replaced host activates only after fencing evidence. Not proven: two hosts, a second UID, a partitioned host A.
**Date:** 2026-11-15
**Scope:** [ADR 0005](0005-sealing-and-recovery.md) ("Failure, restore, and migration"), [ADR 0010](0010-denial-durability-and-fencing.md) (store incarnation, writer fencing), [architecture §5](../architecture.md), [testing design D-04, D-05, D-07 and the shard migration paragraph](../testing-design.md), [plan M6](../plan.md).
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** None. Makes the migration paragraph of ADR 0005 concrete for one case: the whole shard moves to a store with its own KEK. It does not change ADR 0010.

## Context

Only a ciphertext backup and a restore drill exist. Restore needs the old KEK and the old writer's fencing evidence, and it activates the new store at once. That is right for a lost host. It is wrong for a planned move, where the old host is alive, the new host has its own KEK, and the move must be abandonable until the new copy is proven. Two failures are easy to build: erasing the old copy before the new one verified, and leaving both able to serve.

## Decision

### Terms

* **Source** is the store that holds the shard. **Target** is the store that will. They have the same store ID. The target's store incarnation is the source's plus one (ADR 0010).
* **Enrollment** is the target's one act before a migration: it creates its own KEK (`SoftwareSeal::create`) and a one-time X25519 key pair (`TargetSession`). Since 12 December 2026 (`ccsd-software-seal-retired`, ADR 0022 item 7) a target under `--seal-service` creates no KEK: `migrate_receive` registers a new service instance for the store at the import's incarnation after the bundle verifies. The operator carries the public key to the source. The source journals its SHA-256, so the operator can compare it with the target's. The KEK never leaves the target host.
* **Authoritative** names the one store that may hold the secrets as the live copy: the source until its `ERASED` record exists, the target after. At most one store serves at any instant. At some instants none does.

### Steps and durable records

Every step is an administrator call. The source journals before it acts.

| # | Where | Step | Durable record | Effect |
|---|---|---|---|---|
| 1 | source | `begin` | journal `BEGUN` (type 40, kind 1), audit action 40 | The source is **fenced**: every grant, import, release, policy apply and backup is refused with `Migrating`. Replay of the journal restores the fence at every start. |
| 2 | source | `export` | key file, then journal `EXPORTED` (kind 2), audit 41 | Returns the **bundle**. May repeat with a new target key while fenced. |
| 3 | target | `receive` | key file, then journal `RECEIVED` (kind 5), then vault commit, audit 44 | The target verifies the bundle, opens every data ciphertext, seals the keys under its own KEK as incarnation + 1, and holds the vault **inactive** (`Migrating`). Returns the **activation receipt**. |
| 4 | source | `erase` | journal `ERASED` (kind 3, carries the content digest), then delete, audit 42 | Needs a valid activation receipt. Deletes the vault file and overwrites and deletes the KEK. Every start finishes an interrupted delete. |
| 5 | target | `activate` | journal `ACTIVATED` (kind 6), audit 45 | Needs a valid **erase receipt**. The target now follows the ordinary rules and starts in `ReconcileRequired` until a responder confirms. |
| | source | `abort` | journal `ABORTED` (kind 4), audit 43 | Only while fenced and not erased. Unfences. |

The old copy is erased only after the new one verified, because step 4 needs the receipt that step 3 returns only after every ciphertext opened. The target serves only after the old copy is erased, because step 5 needs the receipt that step 4 returns only after the `ERASED` record is durable. An abort cannot follow step 4, and no target activates without step 4, so an abort never leaves two writers.

### What the bundle holds

The vault's data ciphertext is authenticated under a per-version data key (DEK), and its additional data names the store, path, version and entry ID. It does not name the incarnation or the KEK, so it is copied unchanged. Each DEK is opened under the source KEK and sealed under a **transport key** only the two stores can derive.

* The source generates a one-time X25519 key pair at export and agrees with the target's public key. HKDF-SHA256, with the migration ID as salt, derives two 32-byte keys: an AEAD key (XChaCha20-Poly1305, the existing `seal` primitive) and a MAC key (HMAC-SHA256). Both come from `ring`, already a dependency. No dependency is added.
* The bundle is `"CCSDMIG1" || u32 length || body || 32-byte tag`. The tag is HMAC-SHA256 over a domain string and the body. The body is canonical CBOR: `[1, migration id, store id, source incarnation, source counter, source manifest hash, content digest, sender public key, [entries], team?]`. Each entry is the vault's entry encoding with its `wrapped_dek` field replaced by `nonce(24) || AEAD(DEK)`. The AEAD's additional data is `[domain, migration id, store id, entry id, path, version]`.
* No KEK, no plaintext value and no unsealed DEK is in the bundle. A KEK is not a migration input on either side.
* The **content digest** is SHA-256 over every entry's ID, path, version, state and ciphertext. It is the same on both sides.
* The **begin receipt** `[migration id, source counter, source manifest hash]` travels by the operator from step 1 to step 3. The target refuses a bundle that does not match it, or that names another store.
* The **activation receipt** is `[migration id, content digest, new incarnation, entries verified]` plus a MAC tag, under a domain `received`. The **erase receipt** has the same body under a domain `erased`. Each side keeps the MAC key in `migration.key` (mode 0600) until the migration ends, so a lost receipt is derived again. The MAC key is not a KEK and opens nothing.

### Refusals

A migration is refused, with the reason named, when:

* the caller is not an administrator, the store is not `Normal`, or the vault is not ready;
* **any denial stands** on the source: at `begin`, and again at `export` and `erase`. A denial after the fence is not carried to the target, so the source refuses to move and the operator aborts or clears the cause. Carrying denials is not implemented;
* the shard is a team shard (the migration needs a quorum, which is not implemented) or holds a Tier 2 secret or an open rotation job (a candidate or retiring version);
* the target is not empty, its store ID differs, the bundle fails its tag, a ciphertext fails to open, or the content digest differs.

### Fencing this ADR relies on

This ADR does not use the ADR 0010 state machine. It uses a **cooperative fence**: the live source, running the code, journals the fence and then refuses everything. That is sound only because the source is alive and obeys. A source that is down, partitioned or not running this code is the ADR 0010 case. Use restore with fencing evidence and not this migration.

Derivatives the source issued before the fence (provider credentials, leases the providers hold) live to their own expiry. The fence stops new ones. This is the same residual window as ADR 0010 item 2, and it is not closed here.

### Crash behavior

Every step journals before it acts and is safe to repeat.

* A crash before `ERASED` leaves the source authoritative. The operator retries the step or runs `abort`. A target that holds no vault, or only the `RECEIVED` record, is wiped and received again. A target that holds the vault re-derives its receipt.
* A crash after `ERASED` leaves the target authoritative. The source finishes the delete at its next start. The operator gives the activation receipt to `erase_receipt` and the result to `activate`.
* A crash between target bootstrap and the `RECEIVED` record leaves an empty store with no vault. It serves no secret.

### Wire messages

Wire message types 140 to 150 are reserved in `ccsd-protocol` for these calls: begin and begun (140, 141), export and bundle (142, 143), receive and received (144, 145), erase and erased (146, 147), activate (148), abort (149) and standing (150). Their bodies are the values above. No daemon serves them. The operations are library calls on `Runtime` (`migrate_begin`, `migrate_export`, `migrate_receive`, `migrate_erase`, `migrate_activate`, `migrate_abort`, with `migrate_begin_receipt`, `migrate_receipt` and `migrate_erase_receipt` to recover a lost receipt). Journal type 40 and audit actions 40 to 45 carry no key and no secret. `VaultFault` gains `Migrating`, `Erased` and `MigrationMismatch`, all under refusal code 20.

## Consequences and alternatives

The move is a short outage, not a handover: between steps 1 and 5 nothing serves. That is deliberate. Serving from both, or serving from the target before the source erased, would make a partitioned or replayed step a dual writer. A cloned source volume or a backup taken before the move keeps its old exposure ([ADR 0005](0005-sealing-and-recovery.md)). Erasing the KEK removes only this host's copy. A rolled-back journal on the source would lose the fence. Detecting that needs the external registry of ADR 0010, which is not built.

Rejected: reusing restore with the source KEK (it exports the KEK, which the target must not hold); re-encrypting every secret on the source (it produces plaintext on the source and the wire); a timed lease on the source's fence (a partitioned host cannot be trusted to observe it); activating the target before the erase (two writers); erasing at export (a target crash loses the shard).

## Validation

`ccsd/crates/core/src/migration_tests.rs`, two local directories as two hosts. The moved secrets, a new incarnation and a target KEK that differs from the source. Neither KEK nor plaintext in the bundle, the receipts or any target file. Every changed byte of a sample of the bundle refused with the target left empty. Wrong receipt, store, target key, non-administrator, non-empty target. A refusal during a denial and for a denial after the fence. A fence that survives restart. A crash at each failpoint, forward to completion and backward to the source, with at most one serving at every instant. The stale backup, refused at restore. Defeat run 1: erasing at export loses the shard on a target crash. Defeat run 2: removing the fence lets both serve.

Not proven: two real hosts, real network, the partitioned-source case, derivatives issued before the fence, journal rollback of the source, team and Tier 2 shards, and the wire messages.

## Enrollment token expiry (15 November 2026, `ccsd-m5-enrollment-token-expiry`)

The enrollment token is the begin receipt plus the bundle sealed to the target's one-time key. It is bound to the migration ID, the shard (store) ID, the manifest hash and the target public key (the bundle is sealed to it). It now carries an expiry in clock seconds, `ENROLLMENT_TOKEN_TTL_SECS` (3600) after issue. The expiry is in `BeginReceipt::expires_at` and in the MAC covered bundle header (bundle format 2), so a receipt holder cannot extend a bundle's life. `migrate_receive` reads the target's own clock and refuses with `VaultFault::EnrollmentTokenExpired` when the clock is past either copy, before it writes anything, so the target stays empty. At the expiry second the token still works. The refusal shares the vault refusal code 20: no new wire type, journal type, audit action or refusal code number. A re-issued `migrate_begin_receipt` gets a new window, because the expiry is not journaled.

Consumed durably before success: the target's received journal record and vault commit land before `migrate_receive` returns the activation receipt, and the one-time key is consumed by the call. A retry on the same target is `TargetNotEmpty`, and the recorded result is `migrate_receipt` on the reopened target. The token cannot unseal a vault: it holds no key, and the bundle and receipts hold no KEK. Tests: `migration_tests.rs` (expired, boundary, pushed out receipt expiry, consumed token, defeat run) and `tests/shard_access_enrollment_process.rs` (expired token, no secret in the output, defeat run with feature `test-defeat-enrollment-expiry`). Not proven: a second host or UID, a token carried over a wire, the two clocks being in step (an unsynchronized target clock changes when the token expires), and an expiry that survives a source crash (it does not: the receipt is re-issued).

## The erase receipt follows an observed revoke (15 November 2026, `ccsd-m5-erase-confirms-seal-revoke`)

Finding M3 of the independent security review: under the operator seal service `finish_erase` ignored the revoke result, so `migrate_erase` could return the signed erase receipt while the service still held the instance unrevoked. A copy of the old vault could then still be unwrapped.

Decision. `finish_erase` returns a result (`EraseIncomplete::SealRevoke` or `Unlink`). Under the seal service it revokes, then reads the registry state back with a probe seal (`OperatorSeal::confirm_revoked`). The probe seals a throwaway value under a binding for a store the instance cannot hold. `AuthorizationDenied` means the service treats the instance as revoked or unknown, and only that confirms the erase. `InvalidBinding` or success means the instance is live. An unreachable service is an error, never a confirmation. A revoke refused because the instance is unknown is settled by the probe. The software KEK path reports a vault or KEK file that stayed after the unlink.

`migrate_erase` journals `ERASED` first, as before, then runs `finish_erase`. If it is incomplete the call returns `VaultFault::EraseIncomplete` and no receipt. The store stays in the erased state, serves nothing, and cannot be aborted. `migrate_erase_receipt` runs `finish_erase` again and issues the receipt only when it completes. A start also runs it and does not fail on a dead service. Each incomplete attempt writes a `MigrationErase` audit record with outcome `OUTCOME_ERASE_INCOMPLETE` (4). The fault shares vault refusal code 20.

No new wire type, journal type, audit action or refusal code number. One new audit outcome value (4). One UID is expected: the service is a thread in the test process, advisory evidence only. Tests: `migration_erase_tests.rs` (service stopped then restarted, restart with the service down, a live service, the unlink failure, and a defeat run that ignores the revoke and issues a receipt with the instance live). Not proven: a service killed by a signal in the middle of a revoke, a service that answers the probe falsely, a second user or host, and the probe under an authenticated seal client (ADR 0038): the probe must keep using the client's own credentials. A service that is permanently lost leaves the erase unfinished by design.

## References

[ADR 0005](0005-sealing-and-recovery.md), [ADR 0010](0010-denial-durability-and-fencing.md), [testing design D](../testing-design.md), [plan M6](../plan.md).
