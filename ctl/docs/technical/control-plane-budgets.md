# Control-plane budgets (`control-plane-budgets`)

Source of the numbers: `docs/code-reivew/20260917-134455-astra/01-authority-and-production-contract.md`,
"Proposed budgets, subject to measurement". This page records what flowd
now **enforces** (one config key per limit, one named refusal per key) and
what has been **measured** on a named host. Measured numbers are targets
and evidence that the targets are reachable; they are not guarantees.

## 1. The `control_plane:` block

`~/.config/flowd/config.yaml` (`docs/technical/daemon.md` §5.1). The struct is
`flowd_authority::budgets::ControlPlaneBudgets`, re-exported as
`forge_flowd::control_plane::ControlPlaneBudgets`. Omitting the block gives
the defaults below; `load_flowd_config` refuses an unknown key, a zero, a
connect/TLS budget larger than the deadline, an output event budget larger
than the body budget, or a recheck interval over 1000 ms — naming the key.

| key | default | enforced in | refusal |
|---|---|---|---|
| `control_rpc_deadline_secs` | 5 | server: `FlowdService::with_control_deadline` wraps every control handler (`GetServerInfo`, `GetExecution`, `CancelExecution`, `WatchOperation` setup, `CreateChildSession`, `RotateCredential`, `RevokeSession`). Client: `GrpcFlowdClient::within_control_deadline` + `grpc-timeout` on each control request | `DEADLINE_EXCEEDED control_plane.control_rpc_deadline_secs exceeded: ...` / `ClientError::BudgetExceeded` |
| `connect_timeout_secs` | 3 | client `connect_channel`: tonic `Endpoint::connect_timeout` (TCP connect) | `ClientError::BudgetExceeded("control_plane.connect_timeout_secs ...")` |
| `tls_handshake_timeout_secs` | 3 | client `connect_channel`: `tokio::time::timeout(connect + tls_handshake, Endpoint::connect())`; when that fires TCP connect already finished inside its own budget, so the handshake is what overran | `ClientError::BudgetExceeded("control_plane.tls_handshake_timeout_secs ...")` |
| `max_request_body_bytes` | 1 MiB | `FlowdService::check_request_budgets` on every RPC (encoded length of the decoded message); tonic `max_decoding_message_size` is set to **2x** this as the memory backstop so bodies between the budget and the backstop still get the named refusal | `INVALID_ARGUMENT control_plane.max_request_body_bytes exceeded: N bytes ...` |
| `max_metadata_bytes` | 16 KiB | `FlowdService::check_request_budgets` (sum of key + value bytes) | `INVALID_ARGUMENT control_plane.max_metadata_bytes exceeded ...` |
| `max_output_event_bytes` | 64 KiB | `DurableStore::append_event`, before the lock and before any write | `DurableError::BudgetExceeded` → `INVALID_ARGUMENT control_plane.max_output_event_bytes exceeded ...` |
| *(retained output per attempt)* | 64 MiB | **not a key here** — it is `execution_profiles[].output_retained_bytes` (`crates/flowd/src/profile_limits.rs`, `OutputLimitExceeded`) | — |
| `max_watchers_per_session` | 2 | `FlowdService::register_watcher` at `WatchOperation` setup; the slot is held by a `WatcherGuard` for the life of the stream task and released when the client drops the stream | `RESOURCE_EXHAUSTED control_plane.max_watchers_per_session exceeded: 3 watchers ...` |
| `max_delegation_depth` | 4 | `DurableStore::create_child_session`, checked before `may_delegate` (the deepest level has `may_delegate == false` *because* of this budget) | `PERMISSION_DENIED control_plane.max_delegation_depth exceeded: 5 levels ...` |
| `result_retention_secs` | 604800 (7 d) | `DurableStore::sweep_expired_results(now)`, run by the `flowd-retention-sweep` thread (`forge_flowd::control_plane::spawn_retention_sweeper`, every `retention/100` clamped to 1 s..1 h). Admission and `LookupRequest` already refuse expired replays; the sweep is what actually frees the records (operation file, admission file, idempotency entry, idle event channel). `DurableConfig::with_control_plane` copies this into the internal `result_retention_seconds`, so there is one operator key | sweep log line; replay of a swept key is `NOT_FOUND` |
| `max_credential_overlap_secs` | 60 | `DurableStore::rotate_credential`: a longer requested overlap is **refused**, not clamped as before | `INVALID_ARGUMENT control_plane.max_credential_overlap_secs exceeded: 61 seconds ...` |
| `watch_authz_recheck_millis` | 1000 (max 1000) | the `WatchOperation` stream task's `tokio::time::interval`; each tick calls `SessionStore::check_session_alive`, and a revoked or expired session ends the stream with the authority's `PERMISSION_DENIED` | stream error |
| `max_concurrent_control` | 50 | `FlowdService::control_permit` (`control_semaphore`) | `RESOURCE_EXHAUSTED control_plane.max_concurrent_control exceeded ...` |
| `context_max_namespaces` | 16 | `ContextHost::store`, before a new namespace's store is created (`ctx-flowd-service`, `docs/technical/context-service.md`) | `RESOURCE_EXHAUSTED control_plane.context_max_namespaces exceeded: ...` |
| `context_max_records_per_namespace` | 10000 | `ContextHost::publish_source`, only when the record id is new (a new revision of an existing record is not a new record) | `RESOURCE_EXHAUSTED control_plane.context_max_records_per_namespace exceeded ...` |
| `context_max_record_bytes` | 1 MiB (never above `max_request_body_bytes`) | `ContextHost::publish_source` and the namespace store's own object limit | `RESOURCE_EXHAUSTED control_plane.context_max_record_bytes exceeded ...` |
| `context_max_artifact_bytes` | 8 MiB | `StageArtifact` while chunks arrive (a stream past it is cut off, not buffered) and the store's artifact limit | `RESOURCE_EXHAUSTED control_plane.context_max_artifact_bytes exceeded ...` |
| `context_max_artifacts_per_namespace` | 1024 | `ContextHost::stage_artifact`, before the commit; re-staging bytes already held is not a new artifact | `RESOURCE_EXHAUSTED control_plane.context_max_artifacts_per_namespace exceeded ...` |
| `context_max_events_per_capture` | 100 | `ContextHost::capture`, before any event is accepted; also caps the adapter's declared admission | `RESOURCE_EXHAUSTED control_plane.context_max_events_per_capture exceeded ...` |
| `context_max_selector_bytes` | 256 | every source, stream, producer, revision, key, namespace and evidence selector a request names | `RESOURCE_EXHAUSTED control_plane.context_max_selector_bytes exceeded ...` |
| `context_max_history_commits` | 100000 | before any mutation: the namespace's commit position plus what the request would add | `RESOURCE_EXHAUSTED control_plane.context_max_history_commits exceeded ...` |
| `context_max_evidence_read_bytes` | 1 MiB (never above `max_request_body_bytes`) | `ContextHost::read_evidence`, from the stored size before the read; refused, never truncated | `RESOURCE_EXHAUSTED control_plane.context_max_evidence_read_bytes exceeded ...` |
| `context_capture_concurrency` | 4 | capture and publication requests in flight (`ContextHost` capture reservation) | `RESOURCE_EXHAUSTED control_plane.context_capture_concurrency exceeded: ...` |
| `context_read_concurrency` | 16 | evidence and artifact reads in flight (read reservation) | `RESOURCE_EXHAUSTED control_plane.context_read_concurrency exceeded: ...` |
| `context_maintenance_concurrency` | 1 | status and other maintenance requests in flight (maintenance reservation) | `RESOURCE_EXHAUSTED control_plane.context_maintenance_concurrency exceeded: ...` |

Every refusal string starts with `control_plane.<key>` (`LimitExceeded`'s
`Display`), so a client can find the limit without parsing prose; the
client maps a named server deadline to `ClientError::BudgetExceeded` and
keeps a bare deadline as the recovery-triggering `ClientError::Timeout`.

## 2. Control capacity is reserved separately from execution slots

Two layers, two counters, neither touched by the other:

1. **Adapter** (`crates/flowd-proto-grpc/src/lib.rs`): `FlowdService` has
   `build_semaphore` (`MAX_CONCURRENT_BUILDS = 10`) and
   `control_semaphore` (`control_plane.max_concurrent_control`). Every
   control handler goes through `admit_control`, which acquires **only**
   `control_semaphore`; `BeginExecution` acquires **only**
   `build_semaphore`; `SubmitRun`/`PerformGate` acquire neither (their
   capacity is the durable run slot below). `with_control_plane_budgets`
   re-sizes the control semaphore and leaves the build one alone.
2. **Authority** (`crates/flowd-authority/src/durable.rs`, `admit_locked`):
   a run admission counts only `capacity_reserved` operations against
   `max_concurrent_operations - control_reserved_slots`; a control
   admission (`is_run == false`) records `control_slot: true` and is never
   counted against run capacity.

Test: `control_concurrency_and_execution_slots_are_independent`
(`crates/flowd-proto-grpc/src/lib.rs`) holds all ten build permits and
shows `GetServerInfo` and `CancelExecution` still admitted with the build
count unchanged, then holds the only control permit and shows the refusal
names `control_plane.max_concurrent_control` while `BeginExecution` is not
admitted through the control counter.

## 3. Measurement

Harness: `crates/flowd/src/control_plane.rs`, `mod bench`,
`measure_control_plane_p95` (`#[ignore]`). Run:

```text
CONTROL_PLANE_BENCH_OUT=$HOME/tmp/control-plane-bench.md \
  cargo test -p forge-flowd control_plane::bench -- --ignored --nocapture
```

It serves `FlowdService` over **plaintext HTTP/2 on loopback** (no TLS, so
this is the service + carrier floor, not the installed daemon over TLS),
with an instant-ack execution backend, and times 2000 calls after 200
warm-up calls: `GetServerInfo` warm, then `CancelExecution` with all ten
build slots held to stand in for "saturated builds". Spec p95 targets:
100 ms control, 250 ms cancellation ack.

### 3.1 First measurement from this host (measured target, not a guarantee)

Measured 2026-10-01 by the harness above, first run on this host.

Host: 12th Gen Intel(R) Core(TM) i9-12900, 16 hardware threads, Linux 6.8.0-136-generic

Conditions: plaintext HTTP/2 over loopback (no TLS), in-process `FlowdService` with an instant-ack backend, cargo `debug` profile, 2000 samples after 200 warm-up calls; cancellation measured with all 10 build slots held.

| Measurement | n | p50 (ms) | p95 (ms) | p99 (ms) | p95 target (ms) |
|---|---|---|---|---|---|
| warm control RPC (`GetServerInfo`) | 2000 | 0.753 | 1.097 | 2.720 | 100 |
| cancellation ack (`CancelExecution`, build slots saturated) | 2000 | 0.950 | 1.406 | 3.103 | 250 |

What this does and does not say: the targets are met by two orders of
magnitude on this host under these conditions, so the 5 s deadline has
ample headroom for TLS, a loaded disk and a real executor. It says nothing
about a remote client, a busy CPU, or the installed daemon over TLS — a
real-TLS, real-execution number belongs with the production acceptance
run (`docs/technical/daemon.md` §7.5), and no such number is claimed here.

## 4. Tests

| limit | test |
|---|---|
| defaults, validation, unknown keys | `flowd_authority::budgets::tests`, `forge_flowd::config::tests::control_plane_block_*` |
| `control_rpc_deadline_secs` | `control_deadline_is_enforced_by_name_on_the_server` (proto-grpc), `client_control_deadline_is_enforced_by_name`, `named_server_deadline_keeps_its_key` (client) |
| `connect_timeout_secs` / `tls_handshake_timeout_secs` | `tls_handshake_timeout_is_enforced_by_name` (client) |
| `max_request_body_bytes` | `request_body_is_accepted_at_the_limit_and_refused_by_name_past_it` |
| `max_metadata_bytes` | `metadata_is_accepted_at_the_limit_and_refused_by_name_past_it` |
| `max_output_event_bytes` | `output_event_size_is_accepted_at_the_limit_and_refused_by_name_past_it` (authority) |
| `max_watchers_per_session` | `watchers_per_session_are_accepted_at_the_limit_and_refused_by_name_past_it`, `watch_streams_events_until_terminal` |
| `max_delegation_depth` | `delegation_depth_is_accepted_at_the_limit_and_refused_by_name_past_it` (authority) |
| `result_retention_secs` | `retention_sweep_on_a_fake_clock` (authority), `retention_sweeper_thread_removes_a_completed_result` (flowd) |
| `max_credential_overlap_secs` | `credential_overlap_is_honoured_at_the_limit_and_refused_by_name_past_it` (authority) |
| `watch_authz_recheck_millis` | `watch_rechecks_authorization_on_the_configured_interval` |
| `max_concurrent_control` / independence | `control_concurrency_and_execution_slots_are_independent` |
