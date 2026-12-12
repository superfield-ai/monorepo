# M5 hardened deployment: AI agent security review at a current commit

**Date:** 11 December 2026. **Feature:** `ccsd-human-security-review-optional`. **Tier:** `ai-agent-review`. **Commit reviewed:** `4baccebb9` (`4baccebb9ca2deda61471fd55554dbc7b7440a4b`, main, merge of `melt-separate-accounts-for-ccsd-brokers-and-workloads`). Fixes in this record are in commit `e96cfb12b` on branch `feature/ccsd-human-security-review-optional`, which reaches main when the branch merges.

**Who reviewed.** An AI agent, not a human. The lead reviewer is the superfield-auto develop agent `superfield-auto-s2-ccsd-human-security-review-optional` (Claude, model `claude-opus-5-5`). It sent four reviewer agents of the same model, each with a fresh context and one part of the scope, then checked every finding it kept against the code and fixed or filed it. No human has reviewed this code for this record. No external firm and no cryptographer took part. The owner decision of 11 December 2026 ("Optional items built against local real counterparts", [docs/engineering-strategy.md](../../../docs/engineering-strategy.md) section 4) is why an agent runs this review now. A human sign-off is added below when one exists.

## Scope

A fresh review at `4baccebb9`, not a copy of the [15 November agent review](2026-11-15-m5-independent-security-review.md). That review was read first so its findings were not reported again. Its claimed fixes were checked on the current code.

- **Seal service and client:** `core/src/operator_seal.rs`, `operator_seal_rotation.rs`, `seal_client.rs`, `seal.rs`, `bin/ccsd-seal-service.rs`, `peercred/src/lib.rs`. ADR 0022, 0037, 0038.
- **Seal migration and erase:** `core/src/seal_migration.rs`, `migration.rs`, the seal and erase parts of `custody.rs`.
- **Receipt verification:** `core/src/receipt.rs`, `receipt_ops.rs`. ADR 0011, 0024.
- **Sink and verifier:** `audit/src/sink.rs`, `verifier.rs`, `verifier_server.rs`, `shipper.rs`, `frozen_store.rs`, `alarm_watch.rs`, the `ccsd-audit-*` binaries.
- **Checkpoint store:** `audit/src/checkpoint_service.rs`, `core/src/checkpoint.rs`, `ccsd-checkpoint-store`. ADR 0031.
- **Writer fencing and restore:** `core/src/fencing.rs`, `fence_ops.rs`, `fencing_config.rs`, `restore_cli.rs`, the restore part of `custody.rs`. ADR 0010, 0033, 0039.
- **Isolation install:** `core/src/install.rs`, the hardened start in `bin/ccsd`, how the four M5 sockets are bound.

## Not reviewed

- The AEAD, HKDF and key-wrap construction, the ES256 audit signing and the canonical CBOR codec were not reviewed line by line.
- The proxy, provider, monitor, MCP, key rotation beyond the seal KEK, and the CI image are out of scope.
- No real second UID, second host, hardware seal or object-lock sink was used. Race behavior was reasoned from code. Three findings (C1, R2, R3) were reproduced with scratch programs before the fix.

## Method

Each reviewer read its files against the ADRs for authority substitution, replay, rollback, TOCTOU, fail-open paths, unbounded input and integer overflow, and listed findings with `path:line` on `4baccebb9`. The lead reviewer reread the code at each cited line before keeping a finding. A finding with a fix under about 40 lines and a test is fixed in this branch. A larger one is filed as a plan feature in the `customer-path-refiled` group, where the 15 November findings were filed. Each fix has a test.

## Findings

Severity is the reviewer's judgement of impact on the M5 hardened-deployment claim. The closer is a commit or a plan feature id.

| # | Severity | Finding (path:line on `4baccebb9`) | Closer |
| --- | --- | --- | --- |
| S1 | Medium | `ccsd-ctl restore --seal-socket` never set `cfg.seal_peer` (`core/src/restore_cli.rs:167-169`), so the restore's custody calls ran as `SealPeer::own()` with no pinned-key hello (`custody.rs:926`, `:1040-1043`) and sent every plaintext data key to whatever bound the socket. The fencing config's authenticated peer reached only the fence probes. `--seal-socket` was also never compared with the config's `seal_socket` | Fixed in `e96cfb12b`: with a fencing config the restore uses its peer and refuses a different socket (`restore_cli::seal_setup`, tests `a_fenced_restore_talks_to_the_seal_service_as_the_pinned_peer`, `a_seal_socket_other_than_the_fencing_configs_is_refused`) |
| S2 | Low | `erase_file` ignored every error (`core/src/seal.rs:231-240`), so `erase_retired_seal` committed a `SealRetire` audit record and the service answered success while the old KEK file stayed | Fixed in `e96cfb12b`: the erase fails when the file survives, and both callers pass the error up (test `an_erase_that_leaves_the_key_file_is_an_error`) |
| C1 | High | With publisher authentication on, a body at incarnation newest+1 was never compared on its counter (`audit/src/checkpoint_service.rs:256-266`, `jump_too_far` `:131-140`). One publish of `{incarnation: n+1, counter: 0}` by a holder of core's publisher seed reset the freshness floor, so every old backup passed `Freshness::External`. Reproduced | Fixed in `e96cfb12b`: under authentication a later incarnation must raise the counter, as a proven restore always does (test `a_later_incarnation_may_not_lower_the_counter`) |
| C2 | Medium | An older incarnation's publish is refused only when its counter is also lower, and restore compares the counter only (`custody.rs:945-975`). A fenced-out writer can become newest, and its superseded lineage restores as a second incarnation of the same number | Filed: `ccsd-review-checkpoint-old-incarnation-and-pinned-restore-trust` |
| C3 | Medium | `ccsd-ctl restore` takes `--checkpoint-key` and `--checkpoint-socket` from argv (`restore_cli.rs:114-115`), so an operator's own checkpoint store proves any stale backup fresh, and `RemoteCheckpointStore::call` checks no peer (`core/src/checkpoint.rs:372-374`) | Filed: `ccsd-review-checkpoint-old-incarnation-and-pinned-restore-trust` |
| C4 | Medium | The checkpoint service re-reads and re-verifies the whole chain on every call, and the sink's sequence list is capped at 1 MiB, so past 131,072 checkpoints every publish and restore fails | Filed: `ccsd-review-sink-sequences-paging` |
| F5 | Low | `quorum_count` deduplicated signers by key id, so one public key pinned under two ids met a 2-of-2 quorum alone (`core/src/fencing.rs:429-447`). The fencing config accepted duplicated quorum keys and a zero credential lifetime under hardened, which satisfies the expiry wait at once (`fencing_config.rs:95-101`) | Fixed in `e96cfb12b`: signers are distinct by public key, the config refuses a key listed twice and a zero lifetime under hardened (tests `one_key_under_two_ids_counts_once_toward_the_quorum`, `a_duplicated_quorum_key_or_a_zero_wait_is_refused`) |
| R1 | Medium | The verifier decides that a newer incarnation exists from sink directory names (`audit/src/verifier.rs:327-337`, `:371`), and the sink creates a directory for any id a peer names. One junk append at incarnation `u64::MAX` refuses every receipt for the live stream for good and freezes it | Filed: `ccsd-review-verifier-newer-incarnation-from-authenticated-source` |
| R2 | Medium | `OP_SEQUENCES` returns a whole stream's list and `RemoteSink::call` refuses a reply over 1 MiB (`audit/src/sink.rs:494-497`, `:551`), so past 131,072 records the shipper, the verifier's freeze pass and the checkpoint service fail on every pass. A sink peer can force it. Reproduced | Filed: `ccsd-review-sink-sequences-paging` |
| R3 | Medium | The 15 November fix for the idle sink connection (M5) set a 5 s timeout per read, not per request (`sink.rs:514-523`, `verifier_server.rs:148-153`). A peer that sent one byte every 4 s held the single-threaded sink 20 s with 5 bytes, and a full batch for days. Reproduced | Fixed in `e96cfb12b`: `sink::read_by` sets the time left before each read, so one request has one 5 s deadline, in the sink and the verifier server (test `a_trickling_connection_does_not_stop_the_sink_from_serving_the_next_one`) |
| R4 | Medium | The sink and verifier bind 0600 with no `--socket-gid`, so shipper, sink and verifier must share one UID and the shipper's UID can read the verifier seed. The verifier's `RemoteSink` checks no peer credentials (`sink.rs:540-541`) | Filed: `ccsd-review-audit-socket-group-and-sink-peer-auth` |
| R5 | Low | Sequences from a peer were added unchecked: `audit_pull` computed `start + 1 - base` with `after = u64::MAX` from the shipper (`core/src/receipt_ops.rs:361`), and `append_batch` computed `first + i` (`sink.rs:123`, `:245`). A debug build panics and poisons the state lock, a release build wraps to sequence 0 | Fixed in `e96cfb12b`: checked arithmetic, and a batch that would pass `u64::MAX` is `TooLarge` (test `a_batch_that_would_overflow_the_sequence_is_refused`) |
| I1 | Medium | `ccsd --profile hardened` starts with the development software KEK and no external checkpoint: `--seal-service` and `--checkpoint-socket` are optional under hardened (`bin/ccsd/args.rs:259-265`, `:861-878`) and no install control checks `kek_dir` | Filed: `ccsd-review-hardened-start-requires-seal-and-checkpoint` |
| I2 | Medium | The 15 November L2 fix is incomplete: `no-writable-executables` passes a core-owned program of mode 0555, the sticky exemption applies to files, and the audit shipper the daemon runs is never checked (`install.rs:229-247`) | Filed: `ccsd-review-install-paths-and-socket-hardening` |
| I3 | Medium-low | The store and socket directory checks look at the final directory only, not its parents (`install.rs:91-123`), and core's clients check no peer | Filed: `ccsd-review-install-paths-and-socket-hardening` |
| I4 | Low-medium | `no-capabilities` read only CapEff and the euid (`install.rs:185-194`). A root wrapper that called `seteuid` keeps a saved UID of 0 and a full CapPrm and passes | Fixed in `e96cfb12b`: the check also refuses a real, saved or group id of 0 and any permitted or ambient capability (tests `a_permitted_or_ambient_capability_counts_as_held`, `this_unprivileged_test_process_passes_the_real_capability_check`) |
| I5 | Low | `bind_private` removes whatever is at the target path (`peercred/src/lib.rs:214`) | Filed: `ccsd-review-install-paths-and-socket-hardening` |
| I6 | Low | The seal service's `--socket-gid` chown and chmod act on the path after the rename and follow a planted symlink (`operator_seal.rs:692-707`) | Filed: `ccsd-review-install-paths-and-socket-hardening` |
| I7 | Low | The `socket-file-mode` control passes when the socket is absent and core's socket is bound with a plain bind under the process umask (`daemon.rs:198`) | Filed: `ccsd-review-install-paths-and-socket-hardening` |
| L6 | Low (open since 15 November) | `SealService::save` renames, then syncs the directory. A failed sync leaves memory rolled back and disk ahead (`operator_seal.rs:304-307`). It fails closed for revoke | Filed: `ccsd-review-install-paths-and-socket-hardening` |

## Earlier findings rechecked

- **M2 (seal client authenticates the service):** holds. The client checks `SO_PEERCRED` on the connected socket before it sends a byte and proves the pinned key with a fresh nonce. S1 above is the one path that bypassed it.
- **M3 (erase confirms revoke):** holds. `finish_erase` needs `confirm_revoked()` to return true, and no receipt is issued otherwise.
- **M4 (restore fencing):** holds. Restore refuses without `--fencing-config` unless `--development-unfenced`, and freshness defaults to `External`.
- **M5 (idle sink connection):** incomplete, see R3.
- **M6 (checkpoint publisher authentication):** holds for the peer UID, the pinned key, the pinned store and the upward jump. C1 was the gap in its counter rule.
- **L2:** incomplete, see I2. **L12:** holds, `bind_private` leaves no umask window.

## Checked and found sound

- Receipts: Ed25519 over a NUL-terminated domain and canonical versioned CBOR capped at 256 bytes, key chosen by id from the pinned set, store, incarnation, epoch, sequence, hash and skew all checked.
- Fence evidence: bound to store, old instance, new incarnation and a per-restore nonce under distinct domains, with a bounded validity window. The state machine allows only legal transitions, and the fence log appends, syncs and cuts a torn tail only.
- Seal registry: a revoked instance is never registered again, a duplicate live holder is refused, KEK rotation waits for every live instance, and key files are created 0600 with `create_new`.
- Sink objects are `create_new` 0400 in 0500 directories, and stream ids render as fixed hex, so a peer cannot traverse paths.
- Test-only defeat switches compile only under their `test-defeat-*` features.

## Closing

S1, S2, C1, F5, R3, R5 and I4 are fixed in `e96cfb12b` with tests. Defeat runs: with its fix reverted, the test of S1, S2, C1, F5, R3 and R5 each failed. I4's tests check the status parser and the real host only, so no defeat run was made for it. C2, C3, C4, R1, R2, R4, I1, I2, I3, I5, I6, I7 and L6 are filed as six plan features. No finding is left without a closer. This record is an AI agent review at the tier `ai-agent-review`. It is not a human audit, and it does not by itself make the hardened-deployment claim.

## Human sign-off

None. No human has reviewed this record or the code at `4baccebb9`. When a human signs, replace this paragraph with one line in the form `- **Signed:** <name>, <day> <month> <year>, commit <sha in backticks>`, naming the commit they reviewed. `python3 ccsd/crates/audit/tests/check-review-record.py` checks this record: every finding has a closer, the reviewed commit resolves, and a human reviewer needs a signed line.
