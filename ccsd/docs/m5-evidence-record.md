# CCSD M5 completion evidence record

**Tier: local two-process.** Advisory evidence. Separate processes on one host, one UID, disjoint 0700 directories and keys, software seal, fixtures for everything external. Feature `ccsd-m5-completion-evidence-record`, plan row [M5](plan.md). This record states what ran and what did not. It does not claim hardened deployment.

## How to run it

```sh
export PATH=~/.local/bin:~/.bun/bin:$PATH
bash ccsd/scripts/m5-suite.sh [LOG_DIR]       # from the repository root, no root needed
ONLY="fencing install" bash ccsd/scripts/m5-suite.sh    # a subset by step name
RETRY=1 bash ccsd/scripts/m5-suite.sh         # rerun a failed step once, label a pass FLAKY
M5_ADVISORY=1 bash ccsd/scripts/m5-suite.sh   # exit 0 on a host with no fastenv-ns launcher, skips still listed
```

The script runs 29 steps in order with `cargo test`, each against the real `ccsd`, `ccsd-seal-service`, `ccsd-audit-*`, `ccsd-ctl` and broker binaries, prints one line per step (result, seconds, test count) and a final `RESULT` line, and exits non-zero if any step fails or runs no tests, or if a test was skipped and `M5_ADVISORY=1` is not set ([isolated-child cases](#isolated-child-cases)). It writes `LOG_DIR/record.txt` and one log per step. The advisory lane `bash scripts/ci-gates.sh ccsd-evidence` runs this script and the two-build check `ci/ccsd-repro-check.sh` and keeps both records (see [CI.md](CI.md), "M5 release evidence lane"). It is opt-in and in no merge gate. The ordinary CI lane also runs the same test files when `ci/select-packages.sh` selects their package. The exception is the five isolated-child tests in `proxy_transport.rs`: `ci/not-run-in-ci.tsv` lists them as not run in CI ([isolated-child cases](#isolated-child-cases)).

The `ccsd-evidence` lane sets `M5_ADVISORY=1` (`scripts/ci-gates.sh`). On a host with no `fastenv-ns` launcher, a pass of that lane does not prove the five isolated-child tests: they are skipped and then not proven. A pass proves them only when the run included the `p2-proxy` step and its `RESULT` line counts no test as `SKIPPED BY NAME`.

## Result

Run on 15 November 2026 from commit `719fa23d1` (main). After the verifier persisted-heights feature merged (`c097285de`), the steps `verifier-alarm` (now 5 tests), `audit-sink-verifier` and `audit-ship` were rerun on the merged tree and passed; the other 26 steps were not rerun after that merge in a clean worktree with a new `CARGO_TARGET_DIR`, as UID 1003, one host, while other workers shared the machine.

**RESULT: PASS, 29 steps, 388 s total, tier local two-process.** 0 failed, 0 flaky, 0 steps that ran no tests. Test counts below are the `cargo test` passed counts per step (the `lib` step runs 186 ccsd-core unit tests selected by M5 module name). Every step is tier local two-process, one UID. This run predates 25 November 2026: since then the `identity-gateway` step holds 11 tests, because the test that only recorded a probe for another account is removed.

```text
PASS   operator-seal        28s    3 tests  ccsd-core::operator_seal_process
PASS   seal-wire             6s    3 tests  ccsd-core::seal_wire_process
PASS   seal-migration        1s    2 tests  ccsd-core::seal_migration_process
PASS   audit-sink-verifier    8s    9 tests  ccsd-audit::verifier
PASS   audit-epochs          0s    5 tests  ccsd-audit::epochs
PASS   audit-two-process     1s    1 tests  ccsd-audit::two_process
PASS   audit-ship           60s    6 tests  ccsd-audit::ship_process
PASS   audit-shipper-wire    5s    4 tests  ccsd-core::audit_shipper_process
PASS   sink-failure         61s    5 tests  ccsd-core::sink_failure_process
PASS   verifier-alarm        6s    3 tests  ccsd-audit::alarm_process
PASS   checkpoint-lib        1s    5 tests  ccsd-audit::checkpoint
PASS   checkpoint-process    0s    2 tests  ccsd-audit::checkpoint_process
PASS   checkpoint-daemon     1s    3 tests  ccsd-core::checkpoint_daemon_process
PASS   freshness-restore     3s    3 tests  ccsd-core::freshness_restore_process
PASS   fencing               6s    1 tests  ccsd-core::fencing_process
PASS   fence-wire            4s    5 tests  ccsd-core::fence_wire_process
PASS   fencing-partition     7s    5 tests  ccsd-core::fencing_partition_process
PASS   install               5s    6 tests  ccsd-core::install_process
PASS   release-artifacts    18s    2 tests  ccsd-core::release_artifacts
PASS   shard-access          2s    9 tests  ccsd-core::shard_access_enrollment_process
PASS   shard-recovery       61s    7 tests  ccsd-core::shard_recovery_process
PASS   identity-gateway      3s   12 tests  ccsd-core::identity_gateway_process
PASS   key-rotation         64s    8 tests  ccsd-core::key_rotation_failure_process
PASS   core-lib-m5          18s  186 tests  ccsd-core::lib
PASS   p5-approval           1s    4 tests  ccsd-core::team_process
PASS   p5-approver-cli       1s    1 tests  ccsd-core::approver_cli
PASS   p6-monitor            3s    5 tests  ccsd-core::monitor_process
PASS   p3-provider           1s   12 tests  ccsd-core::provider_broker_process
PASS   p2-proxy             13s   34 tests  ccsd-core::proxy_transport
```

Defeat run: `assert!(false)` added to `a_software_vault_migrates_to_a_service_process_and_survives_its_restart` (`seal_migration_process.rs`), then `ONLY=seal-migration bash ccsd/scripts/m5-suite.sh`: the step printed `FAIL`, named the failing test, the final line was `RESULT: FAIL` and the exit status was 1. The change was reverted.

The 15 November run above skipped the five [isolated-child cases](#isolated-child-cases), so it does not prove them.

## Isolated-child cases

Five tests in `proxy_transport.rs` run a Python child under the installed `fastenv-ns` launcher (the fastenv host grant). The launcher gives the child a fresh network namespace with loopback only, and a file tree that holds only the system folders (and, for the relay cases, the CA file).

**Which hosts run them.** The `p2-proxy` step runs them with `FASTENV_HOST_GRANT=1` when the launcher file is present (`/usr/local/libexec/fastenv/fastenv-ns`, or the path in `FASTENV_THROWAWAY_NS`). The step fails if one of the five has no `ok` line, and a present launcher that cannot do the work fails them by name. This host, which is the developer host and the CI host, has the launcher, so a direct run proves them here. The `monorepo-ci` image has none: there the suite prints `SKIPPED BY NAME` for each, exits 1 unless `M5_ADVISORY=1`, and counts them as not proven on the `RESULT` line. The ordinary CI lane does not run them and lists them in `ci/not-run-in-ci.tsv` ([CI.md](CI.md)).

| Test | What it checks |
| --- | --- |
| `test_e04_the_isolated_child_has_no_direct_route_to_the_observer_or_any_address` | With no relay, the child cannot connect to a listener on host loopback or to a documentation address (`203.0.113.9:80`). The listener counts no connection |
| `test_e05_the_isolated_child_cannot_reach_core_or_the_proxy_and_holds_only_a_handle` | The child cannot connect to core's socket or read the proxy process's `/proc` environment or arguments. Its output, which prints its environment and arguments, holds no credential. The proxy still answers a request from the host afterwards |
| `test_e04_the_isolated_child_reaches_the_proxy_only_through_the_launchers_relay` | Through the launcher's relay the child completes CONNECT, verifies TLS against the per-run CA and gets a 200. The upstream sees the request once, with the injected credential. The child cannot reach the host listener, the documentation address, the proxy's host address or core's socket, and cannot list the folder that holds core's socket and the store. The credential is in none of the child's standard output or error, nor in the proxy process's arguments or environment |
| `test_defeat_run_without_the_relay_the_child_cannot_reach_the_proxy` | The same child with the relay left out cannot reach the proxy. It gets no response and no connection, and the upstream and the host listener see nothing |
| `test_defeat_run_a_child_that_does_not_trust_the_per_run_ca_gets_no_interception` | With the relay and a CA that is not the proxy's, CONNECT succeeds and TLS verification fails. No response arrives and the upstream sees no request |

Not checked by these five: an attempt to open a store file by its path, memory or descriptor inspection, a child UID that differs from the proxy's, and a real agent sandbox, SDK or provider.

On 25 November 2026 `bash ccsd/scripts/m5-suite.sh` ran on this host as UID 1003, from the tree of this change: `RESULT: PASS, 29 steps, 385s total`, nothing skipped. The `p2-proxy` step ran 39 tests, the five above among them.

Defeat runs of the same day, each with `ONLY=p2-proxy`:

- `FASTENV_THROWAWAY_NS` naming a missing file: five `SKIPPED BY NAME` lines, `RESULT: FAIL`, exit 1.
- The same with `M5_ADVISORY=1`: the same five lines, `RESULT: PASS` with `5 tests SKIPPED BY NAME (advisory mode, not proven)`, exit 0.
- `FASTENV_THROWAWAY_NS=/bin/false`, a present launcher that cannot do the work, with `M5_ADVISORY=1`: all five failed by name, nothing was skipped, exit 1.
- A test name that no test has, added to the script's list: the step printed `isolated-child case did not run` and `FAIL`, exit 1. The change was reverted.

## Peer checks on one host uid

Owner decision of 25 November 2026: this host, which is also the CI host, never gets a user ID map or a second login account ([engineering strategy](../../docs/engineering-strategy.md) section 5). So every run is one host uid by design. `m5-suite.sh` prints that line in its record header. No ccsd test or script calls sudo or waits for another account.

Each peer check compares the kernel's `SO_PEERCRED` UID (`ccsd/crates/peercred`) with a configured UID. A test proves it by role swap. Unless a row says otherwise, both branches run over a real socket: the test connects as its own UID, and the configuration names that UID for the accept branch and another UID for the refuse branch.

Some rows say **supplied UID numbers**. Those tests, or the named branch of them, hand core a UID number that the test chose. No socket and no kernel credential take part, and neither side need be the test's UID. They prove the role rule only. The daemon reads the credential of its socket in one place (`serve_connection` in `core/src/daemon.rs`) and passes that UID to the role checks. The core socket row covers that read and its allow-list. It does not run each role rule over the socket.

**Not tested, by design:** the kernel's DAC rule against another account (a 0600 or 0660 socket and a 0700 directory refusing a different user). That is kernel behaviour, not ccsd code. ccsd's part is the mode and the group it sets, which the tests read back with `stat`.

Paths are in `ccsd/crates`. All tests named here passed on this host as UID 1003 on 25 November 2026.

| Peer-checked socket | Accept branch | Refuse branch |
| --- | --- | --- |
| Seal service: core checks the service's UID | `a_socket_held_by_another_uid_is_refused_before_any_byte_is_sent` (its second half), `core/src/operator_seal_peer_tests.rs` | the same test: core expects another UID and sends no byte |
| Seal service: the service checks the client (`--allow-uid`) | `the_service_answers_only_its_allowed_uid`, same file | the same test: a service that allows another UID hangs up |
| Checkpoint store: core UID | `the_core_uid_with_the_pinned_key_publishes_and_reads`, `audit/tests/checkpoint_auth.rs` | `a_foreign_uid_cannot_publish_or_read_and_the_chain_is_unchanged`; defeat `defeat_run_without_the_peer_check_a_foreign_publish_raises_the_counter` |
| Checkpoint store: operator UID | `the_operator_uid_may_read_and_never_publish` (the read), same file | the same test (the publish) |
| Verifier to core: the verifier checks core's UID | `a_restart_ships_the_earlier_epoch_and_the_verifier_learns_the_new_key_from_core`, `audit/tests/ship_process.rs` | the same test: `fetch_epochs` with another core UID |
| Core socket: `--allow-uid` | `create_inspect_and_sign_prove_possession`, `core/tests/key_ops.rs` | `peer_not_on_the_allow_list_cannot_create_or_sign`; key ownership `key_is_usable_only_by_its_owner_uid` (supplied UID numbers) |
| Core role: administrator | `an_administrator_creates_a_key_and_a_non_administrator_is_refused`, `core/tests/signing_key_process.rs` | the same test |
| Core role: responder (supplied UID numbers) | `durable_denial_survives_clean_and_unclean_restart`, `core/src/runtime_tests.rs` | `only_a_responder_can_deny_or_reconcile`, same file |
| Core role: audit shipper, over the socket | `a_lying_shipper_does_not_advance_acknowledgement_with_a_pinned_issuer` (the test's UID is the shipper), `core/tests/audit_shipper_process.rs` | `only_the_shipper_uid_may_use_the_audit_messages`, same file (the daemon names no shipper) |
| Core role: audit shipper (supplied UID numbers) | `only_the_shipper_uid_reads_records_and_submits`, `core/src/receipt_ops_tests.rs` | the same test |
| Core role: monitor (supplied UID numbers: frames are encoded and decoded, then the handler gets a chosen UID) | `a_monitor_over_cores_wire_resumes_from_cores_cursor_and_stores_the_leak_once`, `core/src/monitor_wire_tests.rs` | `the_monitor_calls_are_refused_to_every_uid_that_is_not_a_monitor`, same file |
| Core role: MCP peer (a listed UID is held to three calls) | `core_refuses_everything_but_the_three_calls_to_an_mcp_uid_and_audits_each`, `core/src/mcp_tests.rs`: an unlisted UID is not gated (supplied UID number, passed to `mcp_admit`) | the same test, over the socket: the test's UID is listed and is refused other calls |
| Core role: provider broker | `an_installation_token_is_minted_honored_listed_and_revoked_at_the_fixture`, `core/tests/provider_broker_process.rs` | `a_broker_core_does_not_trust_mints_nothing`, same file |
| Core role: database broker | `the_broker_process_holds_the_password_and_core_authorizes_it_over_the_socket`, `core/tests/pg_broker_process.rs` (the broker runs under this UID here) | `a_broker_under_the_wrong_uid_is_refused_and_gets_no_password`, same file |
| Database broker's workload socket | `a_workload_process_queries_through_the_broker_and_never_holds_the_password`, `core/src/pg_broker_tests.rs` | `a_workload_of_another_uid_is_refused`, same file |
| Monitor's proxy event socket | `a_proxy_that_dies_is_a_source_unavailable_and_one_that_ends_cleanly_is_not`, `core/tests/proxy_event_transport.rs` | `a_peer_with_another_uid_is_refused_and_a_foreign_file_at_the_path_is_not_removed`, same file |
| fastenv socket: core checks who serves it | `a_complete_enrollment_pins_the_serving_uid_and_the_receipt_key`, `core/src/fastenv_watch_tests.rs` | `a_missing_or_foreign_socket_is_refused_by_name`, same file |
| Audit sink client: the verifier checks who serves the sink, before a byte | `a_fake_sink_under_a_uid_that_is_not_the_sinks_is_refused`, `the_refusal_comes_before_a_byte_is_sent`, `audit/tests/sink_peer_auth_process.rs` | `defeat_without_the_peer_check_the_fake_sinks_record_is_receipted`, same file |
| Audit verifier server's allowed UIDs, and sink and verifier 0660 group path (`--allow-uid`, `--socket-gid`) | `the_verifier_server_answers_only_allowed_uids`, `the_sink_and_verifier_bind_0660_to_the_socket_gid`, `audit/tests/sink_peer_auth_process.rs` | `a_socket_gid_they_cannot_set_leaves_no_socket`: exit status 2, the gid named, no file left |
| Seal service 0660 group path (`--socket-gid`, mode and group, not a peer check) | `the_socket_gid_path_binds_0660_to_a_supplementary_group`, `core/tests/seal_service_socket_group_process.rs`; library call `the_socket_mode_is_0600_or_0660_for_a_named_group`, `core/src/operator_seal_peer_tests.rs` | `a_socket_gid_the_service_cannot_set_leaves_no_socket`: exit status 2, the gid named, no file left |

The group test picks a supplementary group of the test process. An account with no other group, such as the CI image's user, uses its effective group, so there the mode is the only thing the chown run changes.

Commands:

```sh
cargo test -p ccsd-core --test key_ops
cargo test -p ccsd-core --lib operator_seal::peer_tests
cargo test -p ccsd-audit --test checkpoint_auth
cargo test -p ccsd-audit --test ship_process
cargo test -p ccsd-core --test seal_service_socket_group_process
cargo test -p ccsd-audit --test sink_peer_auth_process
cargo test -p ccsd-core --test signing_key_process --test provider_broker_process --test pg_broker_process --test proxy_event_transport --test audit_shipper_process
cargo test -p ccsd-core --lib -- runtime::tests runtime::receipt_ops_tests monitor_wire::tests mcp::tests fastenv_watch::fastenv_watch_tests pg_broker::pg_broker_tests
```

## Criteria, tests and what each proves

Completion evidence of plan row M5: all applicable P1 to P10 checks, two-host shard access, enrollment and recovery tests, sink, identity and key rotation failures, external freshness restore, independent security review, complete release evidence in CI policy. Paths are in `ccsd/crates`. Defeat runs are named where a test has one.

| Criterion | Test (file:line) | What it proves at this tier | Code under test |
| --- | --- | --- | --- |
| Operator seal backend (M5 deliverable) | `core/tests/operator_seal_process.rs:322` vault works through the service and core fails closed when it dies; `:427` a revoked instance cannot read; defeat `binding check skipped` | The KEK lives only in a separate seal-service process. Core holds none and does not fall back. A revoked instance reads nothing | `core/src/operator_seal.rs:123` |
| Seal migration and KEK rotation | `core/tests/seal_migration_process.rs:202`, `core/tests/seal_wire_process.rs:283` | A software vault moves to the service and survives a restart. A rotate, migrate, restart and backup restore cycle serves | `core/src/seal_migration.rs`, `core/src/vault_reseal.rs` |
| Sink and verifier, verified receipts (ADR 0011) | `audit/tests/verifier.rs:63` sink refuses overwrite, truncate, delete by on-disk mode; `:155` no receipt for a fork; `audit/tests/two_process.rs` | The sink appends only. The verifier signs a receipt only for a retained, chained record. Core accepts only that receipt | `core/src/receipt.rs:393`, `audit/src/sink.rs`, `audit/src/verifier.rs` |
| Sink failure | `core/tests/sink_failure_process.rs:359` every bad receipt leaves acknowledgement unchanged; `:438` lies then silence denies grants; defeat `hash match removed` | A lying or silent sink or a compromised verifier key never advances acknowledgement. Grants are denied after the deadline and a valid receipt lifts the denial | `core/src/receipt_ops.rs:248`, `core/src/shipper.rs:44` |
| Shipper | `audit/tests/ship_process.rs` (killed shipper restarted, no record lost); `core/tests/audit_shipper_process.rs:267`; defeat `test switch` | A killed shipper is restarted with no loss. A lying shipper does not advance acknowledgement. Only the shipper UID uses the audit messages | `core/src/shipper.rs:44`, `audit/src/shipper.rs` |
| Verifier alarm | `audit/tests/alarm_process.rs:179`; defeats `never scans` and `resets its heights` | A running verifier alarms when an old incarnation advances. Frozen heights persist across a verifier restart, a restarted verifier alarms for records retained while it was down, and a damaged heights file refuses receipts by name | `audit/src/alarm_watch.rs:56` |
| Writer fencing (ADR 0010, 0025, 0027) | `core/tests/fencing_process.rs:235`; `core/tests/fence_wire_process.rs:576`, defeat `:749`; `core/tests/fencing_partition_process.rs:957` defeat | An old running writer is fenced out. A restored store activates only with evidence (infrastructure, attestation, expiry wait or the audited exception). A daemon that serves before activation is detected | `core/src/fencing.rs:910`, `core/src/fence_ops.rs` |
| External freshness restore | `core/tests/freshness_restore_process.rs:447`; defeat `:459`; `audit/tests/checkpoint_process.rs`, `audit/tests/checkpoint.rs:78`; `core/tests/checkpoint_daemon_process.rs` | An old backup and a stale sink snapshot are refused. A lost sink is refused in hardened and reported unproven in development. The daemon publishes a checkpoint per commit | `core/src/checkpoint.rs`, `core/src/restore_cli.rs:84`, `audit/src/checkpoint_service.rs` |
| ctl restore with fencing and the hardened profile (ADR 0039) | `core/tests/ctl_restore_fencing_process.rs`; defeat `defeat_the_unfenced_restore_serves_without_evidence` | `ccsd-ctl restore` with a fencing config and the operator seal leaves the store fenced (code 130) with the evidence owed printed. No fencing config refuses. `--profile hardened` refuses `--development-reset` and `--development-unfenced`. Activation from the CLI path is not proven here | `core/src/restore_cli.rs` |
| Isolation installation | `core/tests/install_process.rs:81` store mode 0755 aborts by name; `:151` each control reported from real facts; defeat `store directory check skipped` | Hardened startup aborts by name when a control fails and never falls back to development. `install plan` changes nothing | `core/src/install.rs:106`, `:244`, `:293` |
| Verified, reproducible artifacts | `core/tests/release_artifacts.rs:92`, defeat `:wrong key`; `ccsd/scripts/repro-build.sh`, `ci/ccsd-repro-check.sh` (by hand) | A genuine signed manifest passes and each defect is refused by name. Two builds in two directories compared by digest when the script is run by hand | `core/src/artifacts.rs:123` |
| Remote identity gateway (fixture) | `core/tests/identity_gateway_process.rs:180` reports disabled; `:274` expiry stops the next request; `:333` forged envelope refused; defeat binding skipped | The fixture gateway: wrong trust domain, expiry, bundle removal, forged and replayed envelopes and trust removal are refused. Without a gateway remote access stays disabled | `core/src/identity_gateway.rs` |
| Key rotation failure (D-06) | `core/tests/key_rotation_failure_process.rs:763` receipt key, `:1079` KEK, `:1154` kill during KEK rotation, `:1350` roster; defeat `retired receipt key` | Each key rotates alone, the retired one is refused, a kill leaves one valid vault. Not built: seal service KEK rotation, audit key rotation without a restart, a workload key across a restart (`ccsd-m5-key-rotation-gaps-service-kek-audit-key-workload-key`) | `core/src/vault_reseal.rs` |
| Shard access and enrollment (D-01, D-02, D-04, D-08) | `core/tests/shard_access_enrollment_process.rs:556`, `:853`, `:967`, `:1149`, `:1173`; defeats same-identity and no-expiry | Two live shards with separate keys: cross-shard reuse fails. A cloned volume cannot unseal under a new identity. An expired or reused enrollment token is refused. Wrong shard, socket or audit destination is rejected | `core/src/operator_ops.rs`, `core/src/runtime.rs` |
| Shard recovery (D-05, D-09) | `core/tests/shard_recovery_process.rs:695`, `:813`, `:1012`, `:1260`; defeat fallback key | A provisioning crash reconciles with no second writer. A replaced host activates only after fencing evidence. A lost seal backend, corrupt store, lost quorum or silent sink fails closed on that shard while the other continues | `core/src/fencing.rs`, `core/src/seal_client.rs` |
| Independent security review | `audit/tests/checkpoint.rs`, `audit/tests/sink_stall.rs`, `audit/tests/verifier.rs` (the review's reproduced findings) | An agent review, not a human audit, of commit `676103703`: [code-reviews/2026-11-15-m5-independent-security-review.md](code-reviews/2026-11-15-m5-independent-security-review.md). Three findings fixed, seven filed, the one that blocked M5 (M2, `ccsd-m5-seal-client-authenticates-service`) is fixed: core checks the seal service's UID and a pinned key ([ADR 0038](adr/0038-seal-client-authenticates-service.md), `core/src/operator_seal_peer_tests.rs`, `core/tests/operator_seal_process.rs`), one UID by design | `core/src/operator_seal.rs`, `audit/src/checkpoint_service.rs` |
| Complete release evidence in CI policy | `scripts/ci-gates.sh` mode `ccsd-evidence`; `ci/ccsd-repro-check.sh`; `ccsd/scripts/m5-suite.sh`; [CI.md](CI.md) | A named advisory lane runs the two-build check and the 29-step suite, keeps both records, and exits non-zero if either fails. It is opt-in, not scheduled and in no merge gate (the repository has no scheduler). The lane's run is in "The CI lane run" below | `scripts/ci-gates.sh`, `ccsd/scripts/repro-build.sh` |

## P1 to P10 mapping

| Check | Applicable | Test (file:line) | Status |
| --- | --- | --- | --- |
| P1 separate core and guard | yes | `operator_seal_process.rs:322` (KEK in another process, core fails closed), `install_process.rs:81` (store mode and owner abort hardened start) | Partly proven. No ccsd test has a guard in a user namespace try to open a store file. The [isolated-child cases](#isolated-child-cases) probe the core socket and the proxy's process files, and one is refused when it lists the folder that holds the store. They run on a host with the installed launcher |
| P2 wire injection | yes | `proxy_transport.rs:378` (credential injected by the proxy over TLS, not in child inputs), `:1800` (private and metadata addresses never reached) | Proven with a fixture upstream. The [isolated-child bypass cases](#isolated-child-cases) run on a host with the installed launcher. They do not run in the CI image |
| P3 bounded leases | yes | `provider_broker_process.rs:696` broader scope rejected and token revoked, `:701` longer expiry rejected, `proxy_transport.rs:905` revoked session refused | Proven against a fixture provider. A real provider's TTL and revocation are not proven (`ccsd-m2-working-execution-path`) |
| P4 attribution and audit | yes | `sink_failure_process.rs:359`, `verifier.rs:155`, `checkpoint.rs:78`, `freshness_restore_process.rs:447` | Proven with a local file sink. Real object-lock retention is not proven |
| P5 approval | yes | `team_process.rs:319` full ceremony, `:450` self-approval refused, `approver_cli.rs:118`, `key_rotation_failure_process.rs:1350` stale roster epoch | Proven with software approvers. Hardware approvers are not proven (`ccsd-m3-hardware-approver-ceremony-optional`) |
| P6 leak response | yes | `monitor_process.rs:536` attributable leak denies its lease, `:637` defeat, `:437` monitor kill pauses new sessions | Proven with fixture captures on a spool directory |
| P7 recovery | yes | `fencing_process.rs:235`, `fencing_partition_process.rs:957`, `freshness_restore_process.rs:447`, `seal_wire_process.rs:283`, `shard_recovery_process.rs:813` | Proven locally including the partitioned old writer (SIGSTOP, not a cut network). Real power-cut and full-disk runs are not proven |
| P8 operational transparency | yes | `install_process.rs:151` per-control report, `identity_gateway_process.rs:180` remote identity disabled reason, `install_process.rs:81` (no promotion to hardened on a failed control) | Partly proven. A single status report of sealing mode, provider expiry, shipping lag and fallback delivery is not asserted as one output |
| P9 independent shards | yes | `shard_access_enrollment_process.rs:556`, `:853`, `:967`, `:1173`, `shard_recovery_process.rs:1260` | Proven on one host with separate processes and keys. Host-bound recovery on separate hosts is not proven, and D-02 shows a host reader sees both shards |
| P10 agent command secrecy | yes | `proxy_transport.rs:378` only a handle reaches the child, the proxy injects the credential | Partly proven. No real agent sandbox, no transcript or model-request capture. The ccsd-mcp tests are outside this suite |

No check is marked not applicable. Every check that depends on a real isolation boundary, a real provider or real hardware carries a Not proven entry below.

## The CI lane run

`bash scripts/ci-gates.sh ccsd-evidence` ran on 15 November 2026 from `main` at `214584c1f` plus this feature's change, in the `monorepo-ci` image as UID 1003 (`--network none`, the image the repository's documented `docker run` uses, with its rustc cache mounts). The image has no Docker daemon, and this lane needs none. Two runs, both on a warm build directory:

- **First run, RED, as designed.** The two-build check failed in 80 s: `sha256sum` could not find `ccsd-idgw-fixture`. `ccsd/scripts/repro-build.sh` took every `[[bin]]` of `ccsd-core`, but that fixture needs the feature `test-fixture-identity-gateway` and is never built by `--bins`. The check had not passed since the fixture was added. The suite on the same run passed (29 steps, 457 s). The lane exited 1 and printed that it is advisory. This is the lane doing its job. `repro-build.sh` now skips bins with `required-features`.
- **Second run, GREEN.** The two-build check passed in 49 s: nine binaries (`ccsd`, `ccsd-pg-broker`, `ccsd-monitor`, `ccsd-proxy`, `ccsd-provider-broker`, `ccsd-mcp`, `ccsd-seal-service`, `ccsd-ctl`, `ccsd-approver`) matched by sha256 across two directories, then the signed set of 11 files verified. The suite passed: `RESULT: PASS, 29 steps, 377s total`. The lane printed `ci-gates (ccsd-evidence): OK` and exited 0.

**Defeat run.** An assertion that cannot pass was added to `a_software_vault_migrates_to_a_service_process_and_survives_its_restart` (`seal_migration_process.rs`), and the lane ran with `ONLY=seal-migration`. The two-build check passed (48 s). The suite printed `FAIL seal-migration`, named the failing test, and printed `RESULT: FAIL, 1 steps`. The lane printed `ccsd-evidence: FAIL (advisory evidence, not a merge gate)` and exited 1. The change was reverted. The first run above is a second, unplanned defeat: a broken reproducibility check turned the lane red.

Not run: the cold-build cost (the build directory was warm, so 49 s is a lower bound), a run in a freshly built `monorepo-ci` image (the existing `monorepo-ci:latest` was used), and any scheduled or merge-triggered run (none exists).

## Not proven

- No ccsd test has a guard in a user namespace try to open a store file. The CI image has no `fastenv-ns` launcher, so no run in it proves the [isolated-child cases](#isolated-child-cases): only a direct run on a host with the launcher does. The kernel's DAC rule against another account is not tested by design ([peer checks on one host uid](#peer-checks-on-one-host-uid)).
- Software seal only. No hardware or host seal (TPM, HSM, cloud KMS).
- No real two-host network and no separate machines: partitions are SIGSTOP or a killed process, not a cut link.
- No real object-lock sink and no separate administrative domain for the sink.
- No real SPIFFE workload API, no real CI issuer, no real provider, no hardware approvers.
- No human security review. The agent review of 15 November 2026 ([record](code-reviews/2026-11-15-m5-independent-security-review.md)) names what it did not read. Open findings: `ccsd-m5-erase-confirms-seal-revoke`, `ccsd-m5-checkpoint-publisher-authentication`, `ccsd-m5-review-low-findings`.
- The release evidence lane is opt-in and advisory. Nothing starts it on a schedule or on a merge, so a person must run it. Run in the CI image, it does not run the isolated-child cases.
- Open limits in key rotation (`ccsd-m5-key-rotation-gaps-service-kek-audit-key-workload-key`).

Two-host and PKCS#11 seal evidence at local tiers is in [Two hosts and a PKCS#11 seal](#two-hosts-and-a-pkcs11-seal-11-december-2026). Real separate machines, a hardware seal and an object-lock sink stay optional swaps. They never gate M5 (owner decision of 15 November 2026, `docs/engineering-strategy.md` section 4, "Optional external items").

## Two hosts and a PKCS#11 seal, 11 December 2026

Feature `ccsd-m5-two-host-evidence-optional`, owner decision of 11 December 2026 (`docs/engineering-strategy.md` section 4, "Optional items built against local real counterparts"). Advisory. Both runs are hand runs, declared in `ci/not-run-in-ci.tsv`.

- **Host tier: `two-container-local`.** The tier `two-vm-local` did not run: fastenv microVMs need firecracker, which is not installed on this host.
- **Seal tier: `pkcs11-software-token`.** SoftHSM2 2.7.0, built user-local.
- **Commit:** `f5ad781054c2b2766cf5b9d00129ae13667c3b0e`, run on 11 December 2026 as UID 1003, Docker 29.1.3, image `debian:stable-slim`, kernel 6.8.0-147-generic.
- **Logs:** [two-host-2026-12-11.log](hand-runs/two-host-2026-12-11.log) and [pkcs11-seal-2026-12-11.log](hand-runs/pkcs11-seal-2026-12-11.log).

### The two hosts

Each test makes its own pair of containers on its own private Docker bridge network with no egress (`docker network create --internal`). Each host has its own network namespace, address, mount namespace, writable layer, bind-mounted 0700 directory (its disk), hostname and random host identity. The evidence check `two_host_evidence` refuses a pair that shares any of these, or where one host can see the other's disk. It names the tier from the hosts' `boot_id`. The pair of the shard access test, for example:

| Host | Container | Address | Host identity | Network namespace |
|---|---|---|---|---|
| A (shard A) | `c2h-access-4072760-a` | 10.231.22.10 | `b444d77bb0c795db5996c27e9d4bf765` | `net:[4026533746]` |
| B (operator host and shard B) | `c2h-access-4072760-b` | 10.231.22.20 | `a3255b8482d7788ed094bbcf9f378236` | `net:[4026533872]` |

The log lists every pair. **One kernel is shared**: both hosts report `boot_id` `0ccf7c42-5aaa-416b-9102-157484f2e9c9`. A kernel or host root compromise reaches both hosts, so this is not L2 ([testing-design.md](testing-design.md)).

Host B runs the seal service, the audit sink, the verifier and the checkpoint store. Host A runs shard A. ccsd's wires are Unix sockets, so a relay on each host carries them over TCP across the bridge. The relay has no TLS and no authentication. The kernel peer UID checks on the far side see the relay's UID, the same single UID. The pinned keys authenticate across the hosts: the seal service key, the checkpoint keys and the receipt issuer key. A partition is `docker network disconnect` of host A. The repair reconnects host A with its own address.

### Results

**RESULT: PASS, 9 of 9 tests, 375 s** (`two_host_process.rs`, one of them the relay entry).

| Test | What it proves across the two hosts |
|---|---|
| `two_hosts_shard_access_enrollment_and_containment` | D-01, D-02, D-04 and enrollment. Each shard serves its own value, and shard A reaches its seal over the network. Two instance identities are enrolled at one service. A's path and A's policy are refused on B. No KEK and no plaintext are in host A's view, and neither host sees the other's disk. A positive control proves the scan finds a planted marker. A's volume cloned onto host B under a new identity is refused. |
| `two_hosts_recovery_after_a_partition_and_a_lost_seal_service` | D-05 and D-09. A partitioned shard A does not start (`ServiceNotAuthenticated`), while B serves. It starts after the repair. With the seal service down on host B, shard A does not start. It returns with the same key and the same enrollment. |
| `two_hosts_a_partitioned_sink_denies_grants_after_the_deadline_and_a_receipt_lifts_it` | Sink failure. Receipts reach host A from the verifier on host B. A partitioned host A denies grants with code 22 after 59.998 s. After the repair, the backlog ships to host B and a receipt lifts the denial. |
| `two_hosts_the_service_kek_rotation_waits_for_a_partitioned_shard` | Key rotation failure. A partitioned shard A cannot rewrap. The promote is refused `RotationIncomplete`, and the KEK does not move. After the repair, A rewraps over the network, the promote and erase proceed, and both shards reopen. |
| `two_hosts_a_replaced_host_takes_a_new_identity_and_the_old_one_is_refused` | Identity failure. Host A's backup is restored on host B into incarnation 2 under a new identity. The old identity is revoked and cannot enroll again. The returned host A does not start. The new identity serves, and shard B and the service KEK are unchanged. |
| `two_hosts_external_freshness_restore_refuses_a_stale_sink_snapshot` | External freshness restore. Shard A publishes checkpoints to host B. On host B the old backup is refused `StaleBackup`, and the newest restores with freshness proven. A stale sink snapshot put back on host B is refused `CheckpointUnavailable`. |
| `defeat_run_two_hosts_a_store_without_the_head_check_believes_the_stale_snapshot` | DEFEAT. With the store's head check off, the same stale snapshot passes, so the test above would fail. |
| `defeat_run_one_network_namespace_and_one_identity_is_refused_as_two_host_evidence` | DEFEAT. Host B in host A's network namespace, with host A's disk and identity, is refused for five reasons: namespace, address, hostname, identity and disk. |

### PKCS#11 seal

`Pkcs11Seal` (`crates/core/src/pkcs11_seal.rs`) implements `SealBackend`. Its AES-256 wrapping key is generated in the token and is sensitive and never extractable. It wraps the KEK, and every call asks the token to unwrap it. The run (`tests/pkcs11_seal_qualification.rs`) records the following:

- **Module:** `$HOME/.local/lib/softhsm/libsofthsm2.so`, "SoftHSM / Implementation of PKCS11" version 2.7, cryptoki 3.2.
- **Tokens:** two SoftHSM v2 tokens. Each wrapping key reads `CKA_SENSITIVE` true, `CKA_EXTRACTABLE` false, `CKA_NEVER_EXTRACTABLE` true and `CKA_LOCAL` true. `CKA_VALUE` is unreadable.
- **Qualification:** all 7 checks of `seal_qualification::qualify` pass: capabilities, round trip, 5 of 5 binding fields, 210 bit flips with 105 truncations and 1 extension, 64 distinct nonces, seals outside the binding, and the other instance. The software seal passes the same suite in every `cargo test`. Its defeat, with the binding check off, fails it.
- **DEFEAT, token removed:** a new open is refused `Unavailable`. A seal opened before the removal fails its next unseal, seal and health check. When the token returns, the same blob opens.

### Not proven

- Separate machines or kernels. One kernel is shared, so host root is not contained.
- The tier `two-vm-local`.
- A cut between real switches.
- TLS or mutual authentication on the network path. ccsd's wires have none, and the relay is a test transport.
- A second UID.
- A hardware seal. SoftHSM2 keeps its keys in files of this UID.
- The PKCS#11 seal inside the running daemon.
- A real object-lock sink.

