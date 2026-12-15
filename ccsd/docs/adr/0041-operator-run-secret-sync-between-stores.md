# ADR 0041: Operator-run copy of named static secrets between two stores

**Status:** Proposed. Built and proven on a development host with one UID, two local stores and the software-sealed development vault. No second host, no real ssh tunnel, no second UID and no hardware seal.
**Date:** 2026-12-14
**Scope:** [PRD §3, §5, §7 and §8](../prd.md), [testing-design §8.1, §8.4 and §8.5](../testing-design.md#8-suite-d--vault-shard-creation-deployment-and-access), [architecture "The operator's command"](../architecture.md#the-operators-command), [ADR 0012](0012-released-static-secrets.md) "Store", [ADR 0001](0001-approval-protocol.md) action `Export`, [ADR 0019](0019-shard-enrollment-and-migration.md) transport, plan feature `ccsd-secret-sync-between-stores`.
**Reviewers / acceptance evidence:** Pending. Tests named under Validation. Advisory.
**Supersedes / superseded by:** None. Amends the PRD exclusion of fleet distribution for this one operator-run verb, ADR 0012 "Store" with a second path that makes an entry releasable, and ADR 0001 with the payload of a sync export.

## Context

An operator types each external credential over ssh into `ccsd-ctl secret store` on a deploy host, once per life of that store, and types all of them again when the store is rebuilt. The carbonext consumer asked on 14 December 2026 for a way to enter credentials once on a control host's store and later have a named subset of them copied to a deploy host's store. `ccsd-ctl` had no verb that copies anything between stores. ADR 0019 migration is a move into an empty non-team target with the same store ID, and serves no wire message.

The design was stress tested by three reviewers before it was filed (findings R1 to R14, S1 to S15 and C1 to C12, the table under Validation). Version 1 of the design kept a standing subscription and erased by omission. Both were broken by the review and are gone.

## Decision

### Shape

One operator-run verb. No daemon, no schedule, no listener, no standing subscription and no long-lived sync key. Nothing happens unless the verb runs. It is a copy, not replication.

```
ccsd-ctl secret sync --from-socket SRC --to-socket DST --prefix P --owner-uid UID
                     [--check] [--adopt] [--accept-source-incarnation N] [--revive PATH]...
                     [--request-out DIR | --bundle FILE]
ccsd-ctl --socket PATH secret retire --path P
```

`SRC` is the source core's local socket. `DST` is the target core's socket, usually an ssh-forwarded Unix socket (the pattern of ADR 0022 item 8). The set is every Tier 0 `ccsd-static-release` entry of the source whose path is under `P` by whole segments, and since 15 December 2026 every Tier 1 `ccsd-password-hash` entry too (see the amendment below): `/x/staging` covers `/x/staging/k` and never `/x/staging-old/k`. `P` is a valid ADR 0004 policy path with no wildcard. `/`, `/ccsd`, `/melt/db` and anything under them are refused by name at the command and again at both cores. One prefix per environment: no credential is shared between two environments (testing-design 8.1).

### Wire

Version 1, new type numbers 230 to 240 (`ccsd-protocol` module `sync_wire`). Types 140 to 150 stay reserved for ADR 0019 and unserved. No body carries a value in the clear. Entry frames carry ciphertext only, so no new field is `SecretBytes`.

| Type | Name | Body | Reply |
|---|---|---|---|
| 230 | `SyncOfferRequest` | `[prefix, mode, key_hash]`; mode 0 a new offer, 1 the rows only (for `--check`), 2 the live offer named by `key_hash` | `SyncOffer` |
| 231 | `SyncOffer` | `[store_id, incarnation, public_key, expires_at, rows]`; a row is `[path, version, owner_uid, source_store_id, source_incarnation, source_version, state]` | none |
| 232 | `SyncExport` | `[offer, prefix, revive, mode, bundle]`; mode 1 export, 2 write the approval request, 3 list names and versions | `SyncExported`, `SyncApprovalRequest` or `SyncSourceList` |
| 233 | `SyncExported` | `[store_id, incarnation, sender_public, count]`, followed by `count` frames of type 234 on the same request ID | none |
| 234 | `SyncEntry` | `[path, source_version, kind, sealed_a, sealed_b]`; kind 1 a value, 2 a retire row | none from the source; `ControlOk` from the target |
| 235 | `SyncSourceList` | `[store_id, incarnation, rows]`; a row is `[path, version, state]` | none |
| 236 | `SyncImport` | `[key_hash, source_store_id, source_incarnation, sender_public, owner_uid, adopt, accept_source_incarnation, revive, count]` | `ControlOk` |
| 237 | `SyncCommit` | `[key_hash]` | `SyncCommitted` |
| 238 | `SyncCommitted` | `[installed, retired, vault_counter]` | none |
| 239 | `SecretRetire` | `[path]` | `VaultVersion` (the retired version) |
| 240 | `SyncApprovalRequest` | `[request, payload, key_hash]` | none |

A sealed entry is split over two byte strings, because a 65,536-byte value and its tag are longer than `MAX_STRING_LEN`. `MAX_STRING_LEN` and `MAX_PAYLOAD_LEN` are unchanged.

### Exchange

1. **Offer.** The target core answers its store ID, incarnation, a one-time X25519 public key (`TargetSession`, as ADR 0019) and the rows it holds under the prefix: each local static entry with its active version and owner, and each synced path with its provenance. It keeps the private key in memory, found by the SHA-256 of `ccsd-secret-sync-key-v1\0` and the public key (the recipient key hash), for at most 600 seconds (`MAX_VALIDITY_SECS`), one live offer per prefix. A newer offer for the same prefix replaces it. A restart loses it. It records the vault counter at the offer.
2. **Export.** The source core refuses unless the caller is an administrator, the store is `Normal`, not fenced (ADR 0027) or migrating (ADR 0019), no store-wide denial stands, and the audit gate of ADR 0032 holds. In team mode it also needs an `Export` bundle bound to this exact run (below). It computes the set, refuses it above 1024 entries or 32 MiB, and writes one journaled, signed audit record before the first frame leaves: the record binds the target store ID, target incarnation, recipient key hash and the name digest of each path, and holds no value. Then it answers one sealed entry for each active version the target lacks and one retire row for each path that is `Retired` at the source and active at the target.
3. **Import.** `ccsd-ctl` hands the frames to the target, which stages them in memory under the offer and, on `SyncCommit`, opens and checks every one, then commits them as one journaled vault commit of the new kind `VAULT_SYNC_IMPORT` (10). One signed record covers the commit. One signed record per installed or retired path follows, with the path's name digest and source version. A start after a crash between the two writes the per-path records the commit is owed, from the provenance the commit wrote.

Each value is opened only inside the source core and sealed again only inside the target core. `ccsd-ctl` and the tunnel see ciphertext, store IDs, paths and versions. No value is written to a file, an argument, the environment or an output.

### Transport

The source makes its own one-time X25519 key per export. An all-zero shared secret (a low-order public key) is refused. HKDF-SHA-256 with the salt `ccsd-secret-sync-v1` derives one XChaCha20-Poly1305 key from the shared secret, with the info the canonical array of both store IDs, both incarnations and both public keys. Each entry's additional data is the canonical array of the domain `ccsd-secret-sync-entry-v1`, the path, the source version and the row kind. A frame replayed under another offer, toward another target store ID or incarnation, with its path or version swapped, fails to open and the whole import commits nothing.

This is a new construction in the ADR 0019 pattern, not a reuse of its derivation: `migration.rs` salts HKDF with the migration ID only and seals data keys of one store ID. ADR 0019 rejects re-encrypting every secret on the source because it produces plaintext on the source. A sync does open each value in source core memory, as a release does. It is bound to the target's store ID and the exact versions, and testing-design 8.5 asks that "destination keys encrypt anew". The target reseals each value under its own KEK as a new version.

### Target rules

- **Provenance in the sealed vault manifest.** Per synced path: source store ID, source incarnation, source version, state (active or retired), the target incarnation of the last sync and the vault counter of the last change. It is an optional eighth manifest field after the team anchor. A vault with no provenance encodes byte for byte as before, with and without a team anchor. It survives backup, restore, seal migration, KEK rotation and journal compaction.
- **Version floor.** A value whose (source version, source incarnation) pair is not above what the target holds for the path is not installed. The pair orders by source version first and by source incarnation second, so a source restored from an older backup at a higher incarnation never replaces a newer target version: the path reads `ahead-of-source` until the source writes past it. An equal pair is a no-op. A lower pair in a frame is refused and the import commits nothing.
- **Retire only on an explicit retire row.** A path the source no longer lists changes nothing at the target. `--check` reports it as `absent-at-source`.
- **A retired synced path stays retired** across source incarnations, unless the operator names it with `--revive PATH`.
- **One source per path.** A path with provenance from store A refuses an import from store B.
- **A source incarnation change is explicit.** A higher source incarnation than the target holds for any path is refused until `--accept-source-incarnation N` names it. A lower one is always refused, so a fenced old writer (ADR 0010) cannot sync after the new one has. An accepted incarnation is written on every row of that source under the prefix in one commit, also when no value changes, so the next sync needs no second acceptance and the old incarnation is refused from then on (`secret_sync_tests::an_accepted_source_incarnation_is_recorded_when_nothing_changes`).
- **Local writes.** `SecretStore` on a path that has provenance is refused by name. A local path with no provenance that the sync would write is refused unless `--adopt` is given and its owner UID equals `--owner-uid`. `--owner-uid` names the target owner: the source cannot set it.
- **After a target restore** synced entries are held: `SecretRelease` answers `unknown secret` until one successful sync at the new target incarnation. A restore therefore cannot serve a value the source retired after the backup.
- **Capacity.** The target refuses an import that would take the vault past `MAX_ENTRIES` (4096, retired entries counted) before any write. Each value change costs one entry for good, because nothing prunes retired entries: a store that holds `n` synced paths takes at most `4096 - n` value changes in its life.
- **State.** An import is refused when the target is not `Normal` (`ReconcileRequired` included), is fenced or migrating, or a store-wide denial stands. A local `secret store` at the target between the offer and the commit makes the commit refuse by name.
- **Authority.** The import needs an administrator and no quorum, also in team mode: it is the authority of `SecretStore`, which the target administrator already has.

### Team-mode export

The source export uses ADR 0001 action `Export` (3), with `target` the prefix, `target_version` 0, `recipient_key_hash` the offer's key hash, and a canonical payload `[target_store_id, target_incarnation, [[path, version], ...]]` with the exact source version of every value and retire row. The existing single-path `Export` with an empty payload keeps its bytes. The 64 KiB `MAX_APPROVAL_PAYLOAD` lowers the entry cap of a team-mode run to what fits.

A team-mode run is two invocations, as `incidents clear` and `seal migrate` are. The first, with `--request-out DIR`, asks the target for an offer, asks the source for the Export request of that offer, writes it into `DIR`, prints its file name and the recipient key hash, and exits 0 with nothing exported. The approvers sign it with `ccsd-approver`, whose `show` prints the target store ID, target incarnation, recipient key hash and every path and version. The second invocation, with the same flags and `--bundle FILE`, asks the target whether the offer named by the bundle's key hash is live and only then exports. An offer that expired, was replaced or was lost in a restart is refused `sync offer expired` before any frame leaves the source, and the bundle is not consumed. A consumed bundle is refused on a second export, also after a restart. The source refuses a bundle whose target, key hash or (path, version) list differs from what it would export. A development-mode source takes neither flag: either is a usage error, exit 2.

### `--check`

Read-only at both ends. It prints one line per path under the prefix, `PATH STATE`, with one of `same`, `behind`, `ahead-of-source`, `absent-at-source`, `retired-at-source`, `local-no-provenance`, names and versions only. Exit 0 when every path is `same`, 1 on drift, on a refusal or on an unreachable socket (named on standard error, no state line printed), 2 on a usage error. The source's list of names and versions is given to an administrator with no quorum, as an audited read that holds no value.

### `secret retire`

`ccsd-ctl secret retire --path P` retires the active version of a static secret on any store under the state lock, crypto-erases it, journals and audits it (`VaultRetire`). It refuses a non-administrator, a path with no active static secret, and a path under `/ccsd/signing-keys/`. On a target it marks the path's provenance retired, so a later sync does not bring it back without `--revive`.

### Refusals

`RuntimeRefused` codes 150 to 169, one per fault, each with its reason text: `sync offer expired`, `synced path refused for local store`, `source incarnation not accepted`, `source incarnation lower`, `version floor`, `other source owns path`, `local path needs --adopt`, `owner mismatch`, `retired path needs --revive`, `set over cap`, `vault full`, `export approval missing`, `export approval mismatch`, `reserved prefix`, `invalid prefix`, `sealed entry did not open`, `target changed since offer`, `invalid transport key`, `no active static secret`, `import frames do not match`. No reason repeats a value. Audit actions 120 (`SyncExport`), 121 (`SyncImport`) and 122 (`SyncEntry`).

### Old builds

A vault with the provenance field and a journal with the `VAULT_SYNC_IMPORT` commit are refused by an older `ccsd` as corrupt. A store that never synced keeps today's bytes, so a binary rollback is safe until the first import.

## Consequences and alternatives

An operator types a credential once. A rebuilt store gets its set back with one command and no value read from standard input. A restored store cannot serve a value retired after its backup.

Costs and residual risks: a value is plaintext in source core memory during an export, as during a release. In development mode a source administrator who swaps the recipient key exports to itself, which development mode already allows for Tier 0. Retiring does not pull a value back from a workload that read it (ADR 0012). Each value change consumes a vault entry for good. A partition stops a retire from arriving: the operator retires at the target with `secret retire`.

Rejected: a standing subscription with an enrolled key (S1, S2: unauthenticated key exchange), "absent means erase" (R2, S14), a digest of sealed bytes as the version (R5), a target quorum (C3: it protected nothing beyond `SecretStore`), a UID map (C12), `ccsd-ctl secret copy` of one entry with the plaintext in `ccsd-ctl`. Out of scope: a path map between environments, pruning retired entries, a retire-only sync under a store-wide denial, and hand-over of synced paths to a new source other than `secret retire` then `--adopt`.

## Validation

Every test runs in CI with two local store directories, the shipped `ccsd`, `ccsd-ctl` and `ccsd-approver`, one UID, development or team mode. None needs a second UID, a container, a network or a real host. Each stress finding maps to the test that answers it. `secret_sync_tests::the_adr_finding_table_names_existing_tests` fails when a test named here no longer exists.

The design record gives no text for R9 to R11, R13, R14, S8, S15, C4, C6, C9 and C11. They are mapped to the crash, race, binding, scan, store-refusal, audit, check and retire cases the feature's criteria name.

| Finding | Test |
|---|---|
| R1 | `secret_sync_process::a_restored_target_holds_synced_entries_until_one_sync` |
| R2 | `secret_sync_process::a_path_the_source_no_longer_lists_is_not_erased` |
| R3 | `secret_sync_process::an_older_source_backup_keeps_newer_target_versions` |
| R4 | `secret_sync_crash_process::target_audit_survives_a_kill_after_the_commit_record` |
| R5 | `secret_sync_tests::the_version_floor_refuses_a_lower_pair_and_skips_an_equal_one` |
| R6 | `secret_sync_process::a_65536_byte_value_syncs_byte_for_byte` |
| R7 | `ctl_secret_retire_process::retire_works_on_a_target_while_the_source_is_stopped` |
| R8 | `secret_sync_process::adopt_takes_a_local_path_with_the_same_owner` |
| R9 | `secret_sync_crash_process::a_kill_before_the_target_commit_record_changes_nothing` |
| R10 | `secret_sync_crash_process::a_kill_after_the_target_commit_record_rolls_forward` |
| R11 | `secret_sync_process::racing_syncs_leave_each_path_active_once` |
| R12 | `secret_sync_process::a_lower_source_incarnation_is_always_refused` |
| R13 | `secret_sync_crash_process::a_target_restart_between_offer_and_import_refuses_the_import` |
| R14 | `secret_sync_process::a_local_store_between_offer_and_commit_refuses_the_commit` |
| S1 | `secret_sync_tests::a_low_order_key_is_refused` |
| S2 | `secret_sync_team_process::a_swapped_recipient_key_is_refused` |
| S3 | `secret_sync_team_process::approval_is_bound_to_exact_versions` |
| S4 | `secret_sync_tests::the_adr_finding_table_names_existing_tests` |
| S5 | `secret_sync_process::a_lower_source_incarnation_is_always_refused` |
| S6 | `secret_sync_process::revive_brings_back_a_retired_path` |
| S7 | `secret_sync_process::happy_path_copies_three_values_byte_for_byte` |
| S8 | `secret_sync_tests::a_replayed_or_relabelled_frame_does_not_open` |
| S9 | `secret_sync_tests::the_target_refuses_an_import_past_the_vault_cap` |
| S10 | `secret_sync_process::the_prefix_matches_whole_segments` |
| S11 | `secret_sync_process::adopt_refuses_a_local_path_of_another_owner` |
| S12 | `secret_sync_tests::a_replayed_or_relabelled_frame_does_not_open` |
| S13 | `secret_sync_tests::the_audit_gate_refuses_an_export` |
| S14 | `secret_sync_process::a_path_the_source_no_longer_lists_is_not_erased` |
| S15 | `secret_sync_process::no_value_reaches_an_output_a_log_a_store_file_or_a_socket` |
| C1 | `secret_sync_tests::the_adr_finding_table_names_existing_tests` |
| C2 | `secret_sync_team_process::approval_is_bound_to_exact_versions` |
| C3 | `secret_sync_team_process::a_team_mode_target_imports_with_no_bundle` |
| C4 | `secret_sync_process::secret_store_refuses_a_synced_path` |
| C5 | `secret_sync_process::happy_path_copies_three_values_byte_for_byte` |
| C6 | `secret_sync_process::the_source_audit_record_binds_the_target_and_no_value` |
| C7 | `secret_sync_team_process::a_quorum_bundle_for_this_run_exports` |
| C8 | `secret_sync_tests::a_replayed_or_relabelled_frame_does_not_open` |
| C9 | `secret_sync_process::check_prints_each_state` |
| C10 | `secret_sync_process::entries_outside_the_set_are_not_copied` |
| C11 | `ctl_secret_retire_process::retire_marks_the_active_version_retired` |
| C12 | `secret_sync_process::adopt_refuses_a_local_path_of_another_owner` |

## Amendment, 15 December 2026: the set includes Tier 1 `ccsd-password-hash` entries

Owner approved on 15 December 2026, from a carbonext finding (plan feature `ccsd-secret-sync-copies-hash-release-entries`). A first administrator's password is a Tier 1 entry under `ccsd-password-hash`, whose only release is its Argon2id hash ([ADR 0012](0012-released-static-secrets.md), "The administrator's hash release"). The set of "Shape" left it out, so a person typed it into each deploy host's store on every rebuild. The owner's rule is that setup runs with no person.

- **The set** is every Tier 0 `ccsd-static-release` entry and every Tier 1 `ccsd-password-hash` entry of the source under `P`. Any other provider or tier stays out, as before. `--check` lists a hash entry like any synced path.
- **Wire.** A hash entry travels as a `SyncEntry` of the new kind 3 (`SYNC_ENTRY_HASH_VALUE`). The body is unchanged. The value is the vault entry ADR 0012 keeps, opened only inside the source core and sealed to the offer's key, as kind 1 is. The kind is in the entry's additional data, so a relay that relabels a hash entry as a static value breaks the seal and the whole import commits nothing. No hash is computed for the transport: the target derives a fresh-salted hash at each release, as the source does.
- **Target.** A kind 3 row is installed at Tier 1 under `ccsd-password-hash`, never at Tier 0. A row whose kind differs from the class of a version the target already holds for the path is refused by name (`Vault(BadName)`), and the import commits nothing. So the target's only release of the entry stays the hash release: the static and environment releases answer `unknown secret`, as at the source.
- **Rules unchanged.** The version floor, provenance, one source per path, the source incarnation rule, retire rows, `--revive`, `--adopt` and the restore hold apply to a hash entry as written above. The restore hold now also covers the hash release. A local `vault import` of a synced path is refused `synced path refused for local store`, as `secret store` is, and takes the path over once it is retired. `secret retire` retires a hash entry too.
- **Old builds.** An older target refuses a kind 3 row as `import frames do not match`, and that import commits nothing. Both ends run the same build in practice.

Tests: `secret_sync_process::hash_entries::a_tier_1_password_hash_entry_syncs_and_releases_only_its_hash`, `secret_sync_process::hash_entries::check_lists_a_hash_entry`, `secret_sync_process::hash_entries::the_version_floor_holds_for_a_hash_entry`, `secret_sync_process::hash_entries::a_retire_reaches_a_synced_hash_entry`, `secret_sync_process::hash_entries::adopt_rules_hold_for_a_hash_entry`, `secret_sync_process::hash_entries::a_restored_target_holds_a_synced_hash_entry_until_one_sync`, and the set selection in `secret_sync_tests::the_set_holds_tier_0_static_and_tier_1_hash_entries_only` and `secret_sync_tests::a_hash_row_installs_at_tier_1_and_a_relabelled_one_does_not_open`.

## References

[PRD](../prd.md), [testing-design §8](../testing-design.md), [architecture](../architecture.md), [ADR 0001](0001-approval-protocol.md), [ADR 0004](0004-policy.md), [ADR 0010](0010-denial-durability-and-fencing.md), [ADR 0012](0012-released-static-secrets.md), [ADR 0019](0019-shard-enrollment-and-migration.md), [ADR 0022](0022-operator-seal-service.md), [ADR 0032](0032-complete-audit-deadline-gates-and-restart-shipping.md).
