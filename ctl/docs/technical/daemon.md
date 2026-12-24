# flowd: the daemon

The definitive specification is paired with the [Astra implementation
status](../architecture-status.md). The installed daemon must be qualified
separately from in-process gRPC library tests; canned operation responses do
not prove authority-owned execution.

**Status: definitive specification, 2026-09-03.** This is what to build.
The reasoning that led here — why an in-process module could not be a
boundary, why one daemon rather than two — lives in
[`flowd.md`](flowd.md) (revision section) and
[`capability-grants.md`](capability-grants.md); the confinement model it
enforces is [`universal-isolation.md`](universal-isolation.md); the fleet
it lives inside is [`multimaster-forge.md`](multimaster-forge.md). Nothing
here is superseded text. Where this document and an older one disagree,
this one wins.

Identifiers in backticks exist at HEAD unless marked *(new)*; every *(new)*
identifier names the ledger feature that creates it.

## 1. What flowd is

One per-node daemon, binary `flowd` *(new: `flowd-bound-scaffold`)*, running
as its own system user. It holds the things that must never exist inside
the agent's uid — secret plaintext, the docker socket, the node's push
credentials — and performs the actions that need them, under operator
policy, on behalf of `forgectl` and `workctl`. It answers exactly two kinds
of request over a local unix socket: **run this step confined**, and
**perform this gate action**. It has no status endpoint, no query surface,
no cross-node state, and no knowledge of the plan DAG.

The three binaries and their jobs:

| | Owns | Never does |
|---|---|---|
| **flowd** | Operator policy; grant resolution; secret delivery; container spawn; output scrubbing; the gate audit log; the run ledger; the trunk push credential | Read or reshape the plan; schedule; loop; talk to another node |
| **forgectl** | The plan model and its DAG; recording git/CI/review facts; `spec`/`plan`/`replan`; readiness computation; the CLI | Spawn a container; hold a secret; push trunk; loop; sleep |
| **workctl** | The agent loop; worker lifecycle; vendor invocation; the supervisor | Open flowd's socket directly; grant itself anything; link `forge-git` |

`workctl` reaches flowd only through `forgectl`'s library seam
(`forge_ci::exec::RunExecutor`) for run steps and through the `forgectl`
binary for gate actions. The boundary is one hop wide and stays that way.

## 2. Boundary claims, stated precisely

flowd runs as a different uid from the agent. `SO_PEERCRED` tells it *which
uid* is asking, never *whether that uid is the operator or an agent acting
as the operator* — both are the same uid in this repo's normal operating
mode. Every claim below follows from that.

The claims are the system install's (§9.0), where flowd runs as its own
`flowd` account. A same-user flowd (§5.0, the default) runs as the agent's
uid: it still confines every CI step, but none of the **Prevented** claims
hold against that uid, and it reports the `developer` profile (§9.1) so its
evidence never satisfies a protected merge policy. The closed-account profile
has its own, shorter list of claims (§9.5).

**Prevented** (the agent's uid cannot do these at all):

- Read a secret's plaintext. Sources live in `secrets/` beside flowd's
  `config.yaml`, mode `0600`, owner `flowd`. Values reach a container through a directory the agent's
  uid cannot traverse, and reach nothing else.
- Reach the docker socket on the CI/flow path. flowd's uid is in the
  `docker` group; the agent's is removed from it. `docker inspect` of a
  confined step's `Config.Env` and `Mounts` is therefore not available to
  the agent — the leak `flowd.md` mitigated is closed.
- Advance shared trunk. The push credential for the arbiter/`origin` is
  flowd's. `merge-feature` pushes only through a `Gate` request, and flowd
  pushes only a sha its **own run ledger** (§7.3) records as having passed
  this project's CI workflow — a `set-ci` verdict written into the local
  plan store by the agent does not move trunk.
- Edit the gate audit log or the run ledger. Both are under
  flowd's `log_root`, owner `flowd`, append-only from flowd's side.

Each **Prevented** line above has one row here, in the same order, naming the
tests whose guard it is (`guard-defeat-table`). Deleting the guard turns the
named test red. A test id is `<file>::<test fn>`, and
`tests/guard_defeat_table_doc.rs` refuses an id that names no test.

| Prevented | Guard | Defeated by | Profile |
|---|---|---|---|
| Read a secret's plaintext | A secret source looser than `0600` refuses startup by name. A per-run secret is one `0400` file. The worker cannot list `secrets/`. | `crates/flowd/src/selfcheck.rs::a_secret_source_file_looser_than_0600_is_refused_by_name`, `crates/flowd/src/secrets.rs::write_secret_dir_writes_one_0400_file_per_secret`, `crates/flowd/tests/protected_install_container.rs::the_worker_reaches_only_the_socket_and_the_intruder_not_even_that` | protected only |
| Reach the docker socket | The installer puts only the `flowd` account in `docker`. The worker's `docker info` fails. An unattended agent sandbox that mounts the socket is refused. | `crates/flowd/tests/install_profile.rs::protected_dry_run_plans_account_groups_custody_paths_and_units`, `crates/flowd/tests/protected_install_container.rs::the_worker_reaches_only_the_socket_and_the_intruder_not_even_that`, `workctl/src/tests/unattended.rs::an_unattended_sandbox_refuses_mounts_that_reach_flowd_or_the_ledger` | protected only |
| Advance shared trunk | `merge-feature` with no passing run-ledger line refuses. A developer receipt never lands a protected push. | `crates/flowd/src/gate/tests.rs::merge_feature_with_policy_but_no_ledger_line_refuses_naming_sync_all`, `crates/flowd/src/ledger.rs::has_passing_run_is_false_with_no_ledger_at_all`, `crates/flowd/tests/protected_install_container.rs::a_conditional_push_lands_through_the_protected_gate_and_refuses_developer_evidence_and_a_moved_trunk` | protected only |
| Edit the gate audit log or the run ledger | Both files are created `0600`. The worker's append to `runs.jsonl` is denied. | `crates/flowd/src/ledger.rs::the_ledger_file_is_created_mode_0600`, `crates/flowd/src/ledger.rs::the_gate_audit_file_is_created_mode_0600`, `crates/flowd/tests/protected_install_container.rs::the_worker_reaches_only_the_socket_and_the_intruder_not_even_that` | protected only |

Every row is protected only: the claims assume flowd's uid is not the
agent's. The `protected_install_container.rs` tests run only inside the
protected-install container and skip elsewhere. The other tests run on every
host. On the same-user profile two checks keep the claims from being relied
on. A same-user install that declares `profile: protected` refuses to start
(`crates/flowd/tests/install_profile.rs::a_same_user_install_declaring_protected_refuses_to_start_by_name`).
A developer receipt never satisfies a protected gate
(`crates/flowd/src/receipt_tests.rs::developer_receipts_cannot_satisfy_a_protected_gate`).

**Made visible and deliberate, not prevented** (the agent's uid can still
do these, but only through policy the operator wrote and with a record it
cannot alter):

- Perform any gate action policy allows. If `policy.yaml` says uid 1000 may
  `merge-feature` in project `ctl` until Friday, an agent under uid 1000 that
  decides to merge will be allowed to — and the audit line will say so.
- Write `set-ci`, `set-default-branch`, `import --force` into
  its own local plan store. These are files the agent's uid owns; flowd's
  role is policy plus audit. Their fleet-level effect is bounded by the
  previous bullet: they do not by themselves move trunk.

**Unchanged**:

- `spec`, `plan`, `replan` stayed local, on the old capability variable,
  until they were removed on 4 November 2026: forgectl gates no plan edit
  now (`architecture.md`, Capabilities). Reshaping a plan the agent can
  already edit by hand is the agent's legitimate work.
- The plan store, worktrees and the code repo stay the agent's files.
  flowd never writes into them.
- Everything `multimaster-forge.md` derives from isomorphic,
  coordinator-free nodes. flowd is per-node; it holds nothing another node
  needs and answers nothing another node asks.

## 3. Identity, files, permissions

flowd runs as the invoking user by default (§5.0), so every file below is
that user's, under `HOME` and the XDG base directories. The protected
install lays the same files out under the system tree, owned by a `flowd`
account; that table is in §9.0 "System install", the only place it is
described.

| Path (same-user default) | Owner | Mode | Purpose |
|---|---|---|---|
| `~/.local/bin/flowd` | the invoking user | `0755` | The binary |
| `$XDG_RUNTIME_DIR/flowd/` | the invoking user | `0700` | The socket's directory (`$XDG_STATE_HOME/flowd/run/` with no `XDG_RUNTIME_DIR`) |
| `$XDG_RUNTIME_DIR/flowd/flowd.sock` | the invoking user | `0660` | The socket, reachable only through its `0700` directory |
| `$XDG_RUNTIME_DIR/flowd/runs/<run-id>/` | the invoking user | `0700` | Per-run secret directory (§6.4) |
| `~/.config/flowd/config.yaml` | the invoking user | `0600` | Grants and node settings (§5.1) |
| `~/.config/flowd/policy.yaml` | the invoking user | `0600` | Gate policy (§5.2) |
| `~/.config/flowd/secrets/` | the invoking user | `0700` | File-sourced secrets, each `0600` |
| `~/.config/flowd/push-key` | the invoking user | `0600` | SSH key for arbiter/`origin` trunk pushes |
| `~/.cache/flowd/` | the invoking user | `0700` | Build caches (`CacheMount`) |
| `~/.local/state/flowd/durable/` | the invoking user | `0700` | `durable_root`: the durable store (`operations/`, `idempotency/`, `sessions/`, atomic JSON files). flowd refuses to start, naming the path, when it cannot open it |
| `~/.local/state/flowd/context/` | the invoking user | `0700` | `context_root`: context service namespace stores and operation runtime |
| `~/.local/state/flowd/repos/<project>/` | the invoking user | `0700` | flowd's private clone for `merge-feature` (§7.1), kept in sync by fetch |
| `~/.local/state/flowd/log/gate-audit.jsonl` | the invoking user | `0600` | One line per gate request (§7.2) |
| `~/.local/state/flowd/log/runs.jsonl` | the invoking user | `0600` | The run ledger (§7.3) |
| `~/.local/state/flowd/log/ci/<date>/<run-id>.jsonl` | the invoking user | under `log/` (`0750`) | Per-run scrubbed output log |

The paths are defaults, not constants: each is a `config.yaml` key
(`socket`, `run_root`, `cache_root`, `log_root`, `repos_root`,
`context_root`, `durable_root`), and `policy.yaml`, `secrets/` and
`push-key` sit beside whichever `config.yaml` flowd loaded.

Startup self-check, refusing to start on any failure: every path in the
table has the listed owner and mode or stricter; `config.yaml` and
`policy.yaml` parse; every `SecretSource::File` exists and is `0600
flowd:flowd`; every `SecretSource::EnvVar` names a variable present in
flowd's own environment (set in the unit's `EnvironmentFile`, itself
`0600`); `docker` answers `--version`. If any `network_grants` entry exists,
flowd provisions (not merely checks for) the named egress network and its
own proxy itself, at startup, rather than refusing over their absence — see
§5.1's self-provisioning note. A failed self-check prints one
line naming the path and the required mode, exits 1, and `systemd` does not
retry — a misconfigured flowd is an operator's problem to see, not to have
papered over by restarts.

Caller identity: In legacy v1 mode, `SO_PEERCRED` on accepted Unix connections
yields `(uid, gid, pid)` to match `~/.config/flowd/policy.yaml`.
Following v2 platform qualification, ambient UID authority is retired: all v2 operations
require an opaque scoped session credential checked against the flowd session store.
OS identity (UID, GID/SID, PID) enriches audit logs and may restrict transport admission,
but never manufactures session authority.

Legacy listener modes:
- `disabled`: The legacy Unix socket is not bound. Required for isolated v2 enforcement claims.
- `session_routed`: The legacy Unix socket is bound, but routes all operations through mandatory
  opaque session checks. Same-UID peers lack authority without valid credentials.
- `legacy_uid`: Visibly legacy UID-gated path. Cannot make v2 enforcement claims, and cannot share
  protected trunk-push credentials or receipt signing keys that belong to external authorities.

Cutover from UID-derived authority (`retire-v1-uid-authority`):

Nothing changes until the operator opts in. With neither key below set, a
`legacy_uid` listener keeps matching `policy.yaml` on the caller's uid, and
flowd prints a startup line saying UID authority is active with no expiry.
`~/.config/flowd/config.yaml` has two settings:

```yaml
legacy_migration:
  expires_at: 1793000000   # unix seconds; UID authority ends here
uid_authority: allowed     # default; `retired` turns it off now
```

- `legacy_migration.expires_at` bounds the migration period. At and after
  that time the legacy listener is `session_routed`, with no restart needed
  (config is re-read per request). `0` is refused at load.
- `uid_authority: retired` ends UID-derived authority at once. A `legacy_uid`
  listener becomes `session_routed`, so every unix request needs a valid
  session token. A `disabled` listener stays disabled. Combining `retired`
  with an explicit `legacy_listener: legacy_uid` is refused at load.

Procedure:

1. Set `legacy_migration.expires_at` to the planned cutover time. Reload
   nothing: flowd re-reads config per request.
2. Qualify each client: it connects with a session token (v2 client or a
   `session_token` on unix requests) and passes its gate run.
3. When every client is qualified, set `uid_authority: retired`. Rollback is
   setting it back to `allowed`, which only works before `expires_at` passes.
4. Confirm with a unix request that carries no token: it is refused with
   `missing or invalid session token`.

Clients never downgrade on their own: after a TLS or authentication failure
the client refuses by name (`implicit_v1_downgrade_refused`) even inside the
migration period. Choosing v1 on purpose needs an unexpired migration period
(`v1_migration_expired` / `v1_not_permitted` otherwise). The gate's `merge-feature`
push credential is withheld from a `legacy_uid` listener and restored once the
listener is `session_routed`, so retire UID authority before relying on it.

Downgrade and fallback prohibition:
v2 authenticated failures never retry against a legacy v1 endpoint, and unavailable external
authorities never automatically fall back to local developer daemons.

## 4. Wire protocol

Unix stream socket. One request per connection; flowd closes after the
response. Framing: 4-byte big-endian length, then that many bytes of JSON
(`serde_json`). Maximum request size 16 MiB (a `SandboxConfig` and a
`FlowStep` are small; the cap exists so a broken client cannot pin memory).
Every request carries `protocol: 1`; a value flowd does not implement is
answered with `Error{kind: "protocol", ...}` and nothing else is read.

```jsonc
// ---- requests ----
{ "protocol": 1, "kind": "run_step",
  "step":      FlowStep,            // forge_flow::types::FlowStep, incl. id, run, env,
                                    // capabilities, secrets (new: flowd-secrets), cache
  "sandbox":   SandboxConfig|null,  // forge_core::types::SandboxConfig the caller would
                                    // use; null = no container (refused unless step
                                    // requests nothing — see §6.1)
  "project":   "ctl",               // for SecretGrant.project matching
  "workdir":   "/abs/path/worktree",// the caller's worktree; bind-mounted rw
  "extra_env": [["NAME","value"]],  // caller-supplied literal env (today's extra_env)
  "run_id":    "20260903T191215Z-abc",
  "dry_run":   false }              // new: workctl-flow-show-dry-run, see below

{ "protocol": 1, "kind": "gate",
  "command":   "merge-feature",     // set-ci | merge-feature |
                                    // set-default-branch | import
  "project":   "ctl",
  "feature_id":"flowd-secrets",
  "repo":      "/abs/path/repo",
  "args":      { ... }  }           // command-specific, §7.1

// ---- responses ----
{ "kind": "refused", "reason": "step 'push-image' requests secret 'registry-token' and no grant matches",
  "fix": "add to ~/.config/flowd/config.yaml:\n  secret_grants:\n    - name: registry-token\n      project: ctl\n      step: push-image\n      source: {file: <path to the secret's file>}" }

{ "kind": "ran", "exit_code": 0, "stdout": "...", "stderr": "...",   // already scrubbed
  "duration_ms": 41200, "container_bytes": 1048576, "run_id": "..." }

{ "kind": "would_run", "sandbox": SandboxConfig,  // new: workctl-flow-show-dry-run, see below
  "secrets": ["registry-token"], "network": true }

{ "kind": "done", "output": "pushed arbiter/main 6926e54..c4927b5" }

{ "kind": "error", "error_kind": "protocol|docker|internal", "message": "..." }
```

**`dry_run` — the one non-acting request** (`workctl-flow-show-dry-run`).
`run_step` gains a `dry_run` boolean, `#[serde(default)] false` so every
pre-existing client keeps sending real requests unchanged. With `dry_run:
true`, flowd performs only the first three steps of §6's own sequence below
— the peer check, resolving `capabilities`/`secrets`/`network_grants`
against this node's real grants, and building the `SandboxConfig` it would
actually run with — and stops there: no secrets directory (§6 step 4), no
image resolution (§6 step 5), no spawn (§6 step 6), no run-ledger line (§6
step 10). The answer is either the ordinary `refused` above, with flowd's
real refusal reason, or the new `would_run`: the `SandboxConfig` it would
have run with, the secret *names* (never values) it would have granted, and
whether `network` would be granted. Nothing about `refused`/`error`'s own
shape or meaning changes for a `dry_run` request — only whether a `true`
decision is acted on afterward.

This exists for exactly one caller: `workctl flow show <id>` (and
forgectl's own `describe_lines`) auditing what this node would actually
grant a step, without spawning anything to find out — the introspection
`flow-ci-container-capabilities` promised before grants moved out of this
process entirely (§2, §10). It is **not** a general query surface: it
answers "would this exact step's exact request be granted right now,"
nothing more. It does not return `capability_grants`/`secret_grants`/
`network_grants` wholesale, does not accept a bare step id with no request
to resolve, and does not let a caller enumerate what *any* step might get —
only what *this* request, with its own `capabilities`/`secrets`/`sandbox`,
resolves to. §1's "no status endpoint, no query surface" claim about flowd
still holds: a `dry_run` request is still a `run_step` request naming one
concrete step, just one flowd is told not to act on.

Semantics the client must honour:

- `refused` is a *policy* answer and costs nothing on flowd's side: no
  container was started, no credential touched. `forgectl` maps it to the
  same shapes it uses today — `capability_refusal` (`crates/ci/src/exec.rs`)
  for a run step, exit `EXIT_CAPABILITY` (3, `forge_core::exit`) for a gate
  command — with `reason` and `fix` printed verbatim.
- `error` means flowd could not answer: docker down, a bug, a protocol
  mismatch. `forgectl` exits `EXIT_FAILED` (1) and prints the message.
- Socket unreachable (`ENOENT`, `ECONNREFUSED`, `EACCES`) is a refusal *by
  the client*, before any request: exit `EXIT_REFUSED` (6) with

  ```
  flowd is not running or not reachable at $XDG_RUNTIME_DIR/flowd/flowd.sock (EACCES).
    This command needs it: <command>.
    Check: systemctl status flowd; is uid 1000 in group flowd-clients?
  ```

  There is no fallback to an in-process path. The old
  `container_capability::resolve` call site is deleted, not kept behind a
  flag (`flowd-switch-run-executor`).
- **Amended (`flowd-v1-boundary-repairs`): a client that disconnects during
  a `run_step` does *not* abort it in v1.** The v1 execution path
  (`run_step_commands`, `Command::output()`) receives no client connection
  and runs every command to completion regardless of the caller's presence;
  flowd discovers the lost caller only when it writes the response, after
  the run finished and was recorded. The §8 row spells out the ledger
  consequence. A client that disconnects during a `gate` after flowd has
  begun acting does not abort it — the action is short and the audit line is
  written regardless.

### 4.1 Numeric budgets, concurrency limits, and runtime supervision (`flowd-v2-runtime-supervision`)

The v2 runtime supervision engine (`flowd-v2-runtime-supervision`, `docs/flowd-transports.md` §8.3 & §8.4) enforces explicit concurrency partitioning, latency budgets, and resource supervision:

- **Concurrency partitions**:
  - `MAX_CONCURRENT_BUILDS = 10`: bounds concurrent heavy container executions and confined builders admitted across projects to prevent CPU/IO exhaustion.
  - `MAX_CONCURRENT_CONTROL = 50`: dedicated semaphore capacity for small authenticated read and cancel operations (`GetServerInfo`, `CancelExecution`, `RenewExecutionLease`, session management). Small control operations are isolated from build workloads and cannot be starved.
  - `MAX_CONCURRENT_WATCHERS = 100`: dedicated streaming capacity for concurrent event watchers.
- **Latency and timing budgets**:
  - **Daemon startup and self-check budget**: `<= 2.0s`, on a host whose docker daemon answers promptly. Ensures fast daemon restart, crash recovery, and socket re-binding. On the developer host (16 cpus) on 27 November 2026, five starts at a load near 12 each completed in 0.11s to 0.12s, and five starts made by a `forgectl` command in 0.11s to 0.16s (`flowd-respawn-and-start-budget`). About three quarters of a start is serial `docker` command round trips, so a loaded host stretches it: of 158 earlier starts in that host's spawn log the median was 0.28s, one in ten took over 2.0s, and the longest took 20.6s. The budget is therefore not a bound a client may wait on; §9.2.1 gives that bound.
  - **Startup step timing** (`flowd-start-tail-latency`): before its `startup completed` line, flowd logs one line per startup step, `flowd: startup step <name> took <secs>s (at <secs>s)`, so a slow start names its slow step. The steps, in order, are `config`, `docker_api_reconcile`, `oci_registry`, `self_check`, `profile_qualification`, `execution_profiles`, `durable_probe`, `docker_probe`, `egress_network`, `socket_bind`, `orphan_reconcile`, `cache_sweep`, `egress_proxy`, `receipt_key`, `durable_store` and `v2_authority` (`crates/flowd/src/startup_timing.rs`; `crates/flowd/tests/startup_step_timing.rs` reads them back from the log). On 10 December 2026 the developer host (16 cpus) ran 50 starts of a release build at a load of 44 to 55, with a host-shaped config (egress network `bridge`, a network grant, an OCI registry with no pins, a docker_api binds root). All 50 completed within 2.0s: median 0.45s, slowest 0.76s; the socket was bound after a median 0.34s, at most 0.61s. The slowest step every time was `execution_profiles`, which asks docker what it can enforce (median 0.16s, at most 0.33s). CPU load alone did not reproduce the earlier 20.6s start; the step lines now name the step when one recurs.
  - **Connection and TLS handshake budget**: `<= 1.0s`. Bounds handshake duration and prevents client hangs under degraded network conditions.
  - **Control latency under heavy build load**: `<= 50ms`. Achieved by isolating control semaphore capacity from build execution and delegating all synchronous runtime backend calls to `tokio::task::spawn_blocking`, ensuring the async network event loop is never blocked.
  - **Watchdog termination grace period**: `5.0s`. The independent watchdog (§4.2) issues graceful termination (`docker stop -t 5`) followed by immediate hard termination (`docker kill`, `docker rm -f`) after 5.0 seconds, allowing processes to flush diagnostics while guaranteeing prompt resource reclamation.
- **Configured control-plane budgets** (`control-plane-budgets`): the `control_plane:` block in §5.1 supersedes the fixed numbers above where they overlap. `MAX_CONCURRENT_CONTROL` is the default of `control_plane.max_concurrent_control`; the request body ceiling is `control_plane.max_request_body_bytes` (1 MiB, named refusal) with tonic's decoder set to twice that as the backstop; the control latency numbers are *measured targets* recorded in `docs/technical/control-plane-budgets.md`, not guarantees.
- **Streaming and message sizing budgets**:
  - **Maximum RPC message size**: `16 MiB`. Accommodates structured RFC 8785 JCS manifests, candidate provenance, and bounded control envelopes while preventing memory exhaustion attacks.
  - **Streaming event chunk size**: `64 KiB`. Subprocess stdout and stderr are continuously drained, scrubbed across chunk boundaries via `SecretScrubber`, and streamed to clients in bounded 64 KiB chunks, ensuring responsiveness without excessive framing overhead.
  - **Output quota enforcement**: `OUTPUT_LIMIT_EXCEEDED` triggers process and container termination when total cumulative output exceeds configured limits (default 100 MiB), recording actual termination state before releasing slot reservations.

### 4.2 The independent execution watchdog (`execution-watchdog`)

Nothing inside flowd can bound an attempt when flowd itself is stuck or dead. `flowd-watchdog` (`crates/flowd-watchdog`, unit `flowd-watchdog.service`) is a separate process with its own unix socket, its own durable registry and no dependency on flowd being alive. Spec: `docs/code-reivew/20260917-134455-astra/02-durability-lifecycle-and-evidence.md`, "Disconnect, cancellation and watchdog".

**Files** (all beside flowd's own; nothing in `config.yaml` names them — flowd derives the socket and token paths from its own `socket:`):

| path | owner / mode | what |
|---|---|---|
| `$XDG_RUNTIME_DIR/flowd/flowd-watchdog.sock` (beside flowd's socket) | flowd's uid, `0660` | the protocol socket |
| `$XDG_RUNTIME_DIR/flowd/flowd-watchdog.token` | flowd's uid, `0600` | the renewal credential, regenerated at every watchdog start; flowd re-reads it per `Renew`. The socket's directory is never mounted into a container, so **the workload cannot renew** |
| `<durable_root>/watchdog/registry.json` (the watchdog's `--registry`) | flowd's uid, `0700` dir | the registry: one entry per armed attempt, rewritten atomically (temp, fsync, rename, dir fsync) on every change |

**Protocol**: one serde_json request per connection (client writes, half-closes; the watchdog answers and closes), tagged `"op"` / `"result"`:

| request | answer | rule |
|---|---|---|
| `Arm { attempt_id, runtime_name, runtime_identity?, max_deadline }` | `Armed { lease_until }` | `max_deadline` is absolute epoch seconds and **immutable**; the initial lease is the whole horizon. Re-arming with the same horizon is idempotent; any other horizon is `Refused` |
| `Renew { attempt_id, lease_until, token, runtime_identity? }` | `Renewed { lease_until }` or `Refused { reason }` | needs the token; `lease_until ≤ max_deadline` (shorten or extend, never beyond); refused once the entry is no longer `armed` |
| `Disarm { attempt_id, termination_confirmed }` | `Disarmed { termination_confirmed }` | `true`: the entry is closed. `false`: the watchdog probes docker itself; if anything is still there it enforces now and answers with what it could confirm |
| `Status` | `Status { degraded, entries[] }` | every entry with `status` (`armed`, `expired`, `terminated`, `degraded`, `disarmed`), `lease_until`, `max_deadline`, `detect_ms`, `confirm_ms`, `outcome` |

**What flowd does with it** (`crates/flowd/src/execution.rs`, `attempt_state.rs`, `watchdog.rs`):

- `BeginExecution`: after the slot is reserved and before any container (builder or step) exists, flowd arms `attempt_id`, the deterministic runtime name (`flowd-<instance>-<attempt>`) and the profile's attempt deadline. No `Armed`, no runtime: the attempt is refused by name (`no watchdog Armed ack (...)`) and the slot is given back. The record's `absolute_deadline` is exactly the armed horizon.
- `SubmitRun`: before `Running(step)` is persisted, flowd renews the lease to the step deadline (`min(now + step timeout, horizon)`). A refusal means no independent bound would cover the step, so the step is not started and the attempt leaves through `Stopping(Interrupted)`.
- `stop` (cancel, deadline, lease, failure, reconciliation): flowd disarms with `termination_confirmed = <its own supervisor said Absent>`.
- **The attempt's lease and a long step.** The lease (`lease_seconds`, 600 by default) bounds the time a caller may leave an attempt between two submissions. While a step runs, flowd itself holds the attempt: the reaper leaves a `Running` attempt alone, and the step's own deadline and the watchdog bound it. When the step ends, flowd reads the clock again and sets the lease to the step's end plus `lease_seconds`. A caller that is gone submits no next step, so its attempt is still abandoned once that lease is over. Before 23 December 2026 the lease was counted from the moment the step was submitted. A step longer than the lease then left a lease that was already over, and the reaper abandoned an attempt whose step had just passed (attempt `40acfc2c` on the development host's demo, step 21 minutes, lease 600 seconds). Fixed in `submit_step` (`crates/flowd/src/execution.rs`). Compile only, untested. It ran once on the demo.
- An attempt whose outcome is `Unknown` keeps its slot until its runtime is confirmed gone (`flowd-transports.md`: "Unknown is an unresolved outcome, not success or permission to replay; later verified evidence may resolve it"). The reaper and every start look at its runtime again without touching it. `CancelExecution` of the attempt asks the supervisor to end the runtime again and answers `unavailable` while it cannot be confirmed gone. Once it is confirmed gone, the attempt ends through `Stopping` as its recorded stop cause says (`failed`, `cancelled` or timed out), its workspace is removed and the slot is free. No path from `Unknown` reaches `Succeeded`, and nothing is run again: a retry is a new attempt. The reconcile budget runs from the moment the attempt's fate became uncertain, not from the start of the step. A refused `BeginExecution` names the holder and, when the holder is unknown, this call. Code: `resolve_unknown` in `crates/flowd/src/attempt_state.rs`. Compile only, untested, ran once on the forge demo on 23 December 2026.
- Startup reconciliation reads `Status`: an attempt the watchdog lists as `degraded` is adopted as degraded `Reconciling { resumable: false }` (then `Unknown` once the budget is spent), its slot held, never a passing state; a watchdog that cannot be asked marks the executor degraded.

**Enforcement timings** (healthy host): the ticker runs every 250 ms, so expiry is detected within ~1 s (measured: 133 ms); then `docker stop -t 5` (5 s grace), `docker kill`, `docker rm -f`, and `docker inspect` until absence is confirmed, within a further ~5 s (measured against a real `alpine sleep` container on this host: 3.2 s from detection to confirmed absence). Every docker call targets only the attempt's own containers: by the container id flowd reported, by the persisted runtime name, and by the `flowd.attempt=<id>` label the step and builder containers carry. The watchdog never renews on its own. If absence cannot be confirmed within the budget, the entry becomes `degraded`, `Status.degraded` is `true`, and the entry stays listed so capacity is retained; it is re-probed every tick and settles as `terminated` only once docker confirms absence. No hard bound is promised while the kernel or docker is failing.

**Watchdog startup** reconciles its registry against docker before it listens — expired entries are enforced, degraded ones re-probed — without asking or waiting for flowd. **flowd startup without the watchdog**: when nothing answers on the socket flowd runs the same watchdog server inside its own process (registry under its durable store's `watchdog/`), logs it, and reports itself degraded, because that bound dies with flowd; enable `flowd-watchdog.service` to clear it.

Not replaced: the older per-step `flowd watchdog --record <path>` supervisor (`WatchdogManager`) still runs as a secondary bound; it is spawned from flowd's own binary and is not what this section means by independent.

## 5. Configuration

### 5.0 Default paths: the same-user layout (`flowd-xdg-default-paths`)

flowd runs as the invoking user by default; root is an explicit opt-in. With no `--config`, flowd, `forgectl` and lazy-spawn all resolve the same XDG layout (`forge_core::config::FlowdLayout::user`). An XDG variable counts only when set, non-empty and absolute; otherwise the spec default applies.

| What | Default |
|---|---|
| `config.yaml`, `policy.yaml` | `$XDG_CONFIG_HOME/flowd/` (`~/.config/flowd/`) |
| `socket` | `$XDG_RUNTIME_DIR/flowd/flowd.sock` |
| `run_root` | `$XDG_RUNTIME_DIR/flowd/runs` |
| `cache_root` | `$XDG_CACHE_HOME/flowd` (`~/.cache/flowd`) |
| `log_root` | `$XDG_STATE_HOME/flowd/log` (`~/.local/state/flowd/log`) |
| `repos_root`, `context_root`, `durable_root` | `$XDG_STATE_HOME/flowd/{repos,context,durable}` |

With no `XDG_RUNTIME_DIR` (the spec names no default for it), the socket and run records fall back to `$XDG_STATE_HOME/flowd/run/`, so nothing leaves `HOME`. `forgectl`'s `flowd.socket` defaults to the same socket. Lazy-spawn passes `$FLOWD_CONFIG` when set, else the user `config.yaml`, whether or not it exists; it never falls back to the system config.

**Installing it** (`flowd-same-user-install`): `scripts/install-flowd.sh` with no arguments is the same-user install. It needs no root and no prefix: flowd, forgectl and workctl go to `~/.local/bin`, the table above is created owned by the invoking user, and `scripts/flowd.service` goes to `$XDG_CONFIG_HOME/systemd/user/flowd.service` (running `%h/.local/bin/flowd`, no `--config`). It runs `systemctl --user daemon-reload` and never enables or starts the unit; `--dry-run` lists only paths under `HOME` and the XDG directories. `flowd bootstrap operator` runs as the user who owns the config. The protected profile (`--system`, the same as `--profile protected`; system unit `scripts/flowd-system.service`) is an explicit opt-in that refuses without `--reason "<why>"`.

The system tree (§9.0 "System install", the only section that lists it) is the **protected** install profile's layout and is reached only explicitly: `scripts/install-flowd.sh --system --reason "<why>"` lays it down, and `flowd --system` (or `--config` at the system `config.yaml`, with `FLOWD_CONFIG` for lazy-spawn clients) loads it. `--system` and `--config` together are refused. A config that declares `profile: protected` fills every root it leaves unset from the system tree instead of the user layout. A process with no absolute `HOME` and no XDG variables has no user tree. flowd, `flowd grants`, `flowd bootstrap` and lazy-spawn then refuse by name ("no HOME or XDG directories to put flowd's files under; pass --config <file> (or set FLOWD_CONFIG)"), as does loading any config that leaves a root unset. They never fall back to the system tree. The `forgectl` client socket stays unset rather than defaulting to the system socket.

**The docker socket is the one carve-out.** A same-user run writes nothing outside `HOME` and the XDG directories, and reads only read-only system files (the dynamic linker cache, NSS files such as `passwd` and `group`, git's system config). It still connects to the docker daemon, which is a system service: flowd's docker client uses `DOCKER_HOST` when it is a `unix://` URL, else the daemon's standard socket `/var/run/docker.sock` (`crates/flowd/src/docker_api/engine.rs`), and every `docker` command flowd runs reads `DOCKER_HOST` the same way. flowd connects to that socket and never creates, chmods or binds it. Rootless docker needs no carve-out at all: set `DOCKER_HOST=unix://$XDG_RUNTIME_DIR/docker.sock` in flowd's environment. No confined step ever gets the socket: `docker_argv` emits no `docker.sock` mount, and `forge_core::ci_backend` refuses an operator `-v .../docker.sock` argument by name.

### 5.1 `config.yaml`

`~/.config/flowd/config.yaml` by default (§5.0). Every root key below is
optional: leave it out to get the §5.0 path. A value given here is used as
written, with no `~` or `$VAR` expansion, so it is an absolute path.

```yaml
# socket: <§5.0 default>             # e.g. $XDG_RUNTIME_DIR/flowd/flowd.sock
egress_network: forgectl-egress      # flowd creates this itself (docker network
                                      # create --internal <name>) if it does not
                                      # already exist — see the self-provisioning
                                      # note below. Naming it here is still
                                      # required iff network_grants is non-empty;
                                      # provisioning it by hand is not.
# cache_root: <§5.0 default>         # ~/.cache/flowd
# run_root: <§5.0 default>           # $XDG_RUNTIME_DIR/flowd/runs
# log_root: <§5.0 default>           # ~/.local/state/flowd/log

# Boolean gate: may this step have this capability at all on this node.
# Shape and matching identical to today's GlobalConfig.capability_grants
# (forge_core::container_capability::CapabilityGrant): step "" = every step.
capability_grants:
  - capability: network
    step: ""
  - capability: { image: "ci-deploy:latest" }     # new variant, flowd-bound-scaffold
    step: push-image
  - capability: { docker_arg: "--ulimit=nofile=65536" }
    step: ""
  # `project:` (optional, ci-docker-test-lane) narrows a grant to runs of one
  # project, matched against the run request's `project`; "" or absent = every
  # project. Step ids repeat across projects (ctl's and monorepo's CI steps
  # are both `ci`), so a grant meant for one project must name it. A
  # docker_api grant with no project is refused at config load, by name. A
  # project-named grant refuses another project's run by name. See
  # docs/technical/ci-docker-proxy.md.
  - capability: docker_api
    step: ci
    project: ctl

# What granting `network` means (flowd-network-egress). Required for any
# step that is granted network; a boolean grant with no matching entry
# refuses through the same missing-grant path as an ungranted secret.
network_grants:
  # `project:` (optional, ci-docker-test-lane), as on capability_grants: an
  # entry naming a project applies only to that project's runs, and another
  # project's run of the same step is refused by name. Absent = every project.
  - step: ""
    # proxy: omit this to use flowd's own self-provisioned proxy (the
    # default, and the only path that needs no host setup at all — flowd
    # provisions egress_network and this proxy itself, see the
    # self-provisioning note below). Set it explicitly only to point at an
    # operator's own bring-your-own proxy instead.
    allow: ["index.crates.io", "static.crates.io"]   # enforced: flowd renders
                                                     # this into its own
                                                     # proxy's real SNI
                                                     # allowlist when using
                                                     # the self-provisioned
                                                     # proxy (no longer
                                                     # documentary-only)
# Secrets (flowd-secrets). project is mandatory; "" is a load error; a
# fleet-wide grant is written "*" so the operator sees it.
secret_grants:
  - name: registry-token
    project: ctl
    step: push-image
    source: { file: /home/alice/.config/flowd/secrets/registry-token }
  - name: npm-token
    project: ctl
    step: publish
    source: { env_var: NPM_TOKEN }       # from flowd's own EnvironmentFile

push:
  remote: arbiter                       # or origin; the remote merge-feature pushes trunk to
  key: /home/alice/.config/flowd/push-key
  git_identity: "flowd <flowd@node-e691333>"   # committer identity for the merge commit flowd
                                              # creates, see §7.1

# Control-plane budgets (control-plane-budgets, docs/technical/control-plane-budgets.md).
# Every key is enforced where it is listed there; every refusal names its key
# (e.g. `control_plane.max_watchers_per_session exceeded: ...`). These are the
# spec's proposed defaults — omit the block to get exactly them. An unknown
# key, a zero, a connect/TLS budget larger than the deadline, or a recheck
# interval over 1000 ms is a load-time refusal naming the key. Per-attempt
# retained output is NOT here: it is `execution_profiles[].output_retained_bytes`.

control_plane:
  control_rpc_deadline_secs: 5          # server wraps every control handler; client sends it as grpc-timeout
  connect_timeout_secs: 3               # TCP connect, inside the deadline
  tls_handshake_timeout_secs: 3         # TLS handshake, inside the deadline
  max_request_body_bytes: 1048576       # 1 MiB; tonic's decoder limit is 2x this as a memory backstop
  max_metadata_bytes: 16384             # 16 KiB of key+value bytes
  max_output_event_bytes: 65536         # 64 KiB per appended operation event
  max_watchers_per_session: 2           # open WatchOperation streams per session
  max_delegation_depth: 4               # deepest CreateChildSession chain
  result_retention_secs: 604800         # 7 days; swept by the retention thread
  max_credential_overlap_secs: 60       # RotateCredential overlap ceiling, refused (not clamped) above
  watch_authz_recheck_millis: 1000      # a watch re-checks its session at least this often (max 1000)
  max_concurrent_control: 50            # control RPC permits, a separate counter from the 10 build slots
  # The context service (`ctx-flowd-service`, docs/technical/context-service.md). The
  # same block, so one enforced limit has one owner. Every refusal names its key.
  context_max_namespaces: 16
  context_max_records_per_namespace: 10000
  context_max_record_bytes: 1048576          # <= max_request_body_bytes
  context_max_artifact_bytes: 8388608
  context_max_artifacts_per_namespace: 1024
  context_max_events_per_capture: 100
  context_max_selector_bytes: 256
  context_max_history_commits: 100000
  context_max_evidence_read_bytes: 1048576   # <= max_request_body_bytes
  context_capture_concurrency: 4             # separate reservations: capture, reads, maintenance
  context_read_concurrency: 16
  context_maintenance_concurrency: 1
# Where the context service keeps namespace stores and its operation runtime.
# context_root: <§5.0 default>       # ~/.local/state/flowd/context

# PROTOTYPE ONLY (flowd-fastenv-sandbox-parity). What runs an attempt's steps. Absent is Docker.
# step_runtime:
#   kind: fastenv_exec
#   program: /path/to/fastenv        # built with its command-line verbs: fork, exec, discard
#   root: /path/to/fastenv-data      # the fastenv data root that holds the bases
#   step_seconds: 900                # the runner stops a step after this long
#   read_records: false              # true: each step leaves the record of the files it read in its checkout
#   build_store:                     # each owner's store of compiled crates, bound into every step
#     root: /path/to/build-store     # <root>/<owner>/store is read-only in a job
#     wrapper: /path/to/forge-rustc-cache
#     job_budget_bytes: 1073741824   # the size limit of an attempt's own store
#   profile:                         # every step runs under FastEnv's named profile. Absent: no disk or CPU time bound
#     name: ci-step
#     disk_bytes: 2147483648         # over the checkout and the writable mounts. Observed, not a hard quota
#     cpu_seconds: 3600              # CPU time of one step
#   sharp_selection:                 # a run that names a trunk commit gets Sharp's trace before its first step
#     program: /path/to/sharp        # bound read-only into the trace's own run
#     toolchain: /path/to/toolchain  # optional: bin/cargo, bin/rust-analyzer and the standard library's source
#     seconds: 300                   # Sharp gives up after this long, and everything runs
```

## The prototype step runtime over FastEnv

`step_runtime: {kind: fastenv_exec}` is for the forge prototype only (`docs/prototypes/forge-prototype-plan.md`,
section 12). It ran once on the forge demo on 23 December 2026 and has no test.

- It is off by default. flowd refuses to start with it unless the install is `developer`, and unless `fastenv probe`
  passes. A receipt of such a run is a developer receipt.
- Each attempt step is `fastenv fork`, `fastenv exec` and `fastenv discard`. ctl links no FastEnv crate
  (`ctl/crates/sandbox/src/fastenv_exec.rs`, `ctl/crates/flowd/src/step_fastenv.rs`).
- The project's `image` names a base of the fastenv data root as `fastenv:<base>`. Any other image is refused.
- The job sees the workspace at `/workspace`, and flowd's clone of the project read-only at its own path.
- Refused by name: a network other than `none` (`ci_step_network_refused`), a secret (`ci_step_secret_refused`), a
  Docker socket (`ci_step_docker_api_refused`), an environment variable, a named volume, a `dockerfile:` image, and
  an execution profile with `workspace_bytes`.
- The runner keeps one file per running step under `<run_root>/fastenv-steps`. The attempt supervisor reads it
  and stops the step's process group. No Docker call decides a step's fate.
- Not covered: the independent watchdog of section 4.2 still looks for a Docker container, so it does not stop
  such a step. The runner stops it after `step_seconds`. The v1 `run_step` path still runs Docker, and flowd still
  refuses to start when `docker version` does not answer.
- It is not the native backend of `ci-sandbox-backends.md`. That backend stays the way to parity.
- `read_records: true` adds `--read-record <run_root>/step-reads/<execution>.json` to each `fastenv exec`. The
  file is FastEnv's step read record (`crates/fastenv/src/forge_ci/step_reads.rs`): the files the step opened
  and the folders it listed in its checkout, taken by inotify. It does not hold a stat, an existence test or a
  failed lookup, a file of the image, the clock or a random number. `outside` is a digest of the base layer, the
  command, the limits and the binds. flowd's shadow predictions read it (`check_reuse`, below). Off by default.
  It ran on the forge demo on 23 December 2026 and has no test.
- `profile` runs every step under FastEnv's named profile `ci-step` (`fastenv exec --profile`,
  `crates/fastenv/src/exec.rs`). flowd passes the memory and process limits of its execution profile, `step_seconds`
  as the wall clock, and the profile's `disk_bytes` and `cpu_seconds`. FastEnv refuses the profile when one of the
  five bounds is missing, so no step runs half bounded. The disk bound counts the checkout and every writable mount.
  FastEnv walks them about ten times a second, so it is observed and a step can pass it by a few megabytes. It is not
  `workspace_bytes`, which promises a hard quota and stays refused here. A hard bound needs project quotas on the
  volume, which an operator mounts as root.
  FastEnv writes what the step used to `<run_root>/step-usage/<execution>.json` (`fastenv.exec-usage.v1`): CPU time,
  peak memory, peak processes, bytes written, wall time and the bound that ended it. flowd keeps it in the attempt
  record as `step_runs`, with the end of the step's scrubbed output (16 KiB), and `GetExecution` answers both as
  `step_runs_json`. It is an account. It is not in the receipt. A step that a bound ended fails with a reason that
  starts with `ci_step_disk_limit_exceeded`, `ci_step_memory_limit_exceeded`, `ci_step_cpu_time_limit_exceeded` or
  `ci_step_time_limit_exceeded`. Under a profile the runner's own stop comes 600 seconds after `step_seconds`,
  because FastEnv ends the step itself and then writes the account. Off by default. It ran on the forge demo on
  23 December 2026 and has no test.
- With this runtime `RegisterWorkflowVersion` refuses a flow file whose step asks for what FastEnv never gives a
  job, by a stable name at the start of the refusal (`forge_sandbox::fastenv_exec::refused`). `secrets:` answers
  `ci_step_secret_refused`: FastEnv's requirements keep a secret out of a job unless a broker hands it over
  (`crates/fastenv/docs/prd.md`, section 4.6), and no broker is built for a step. `capabilities: docker_api` or
  `nested_containers` answers `ci_step_docker_api_refused` (the same document, N-5, and
  `redesign-architecture.md`, I-5). `capabilities: network` answers `ci_step_network_refused`: a job of
  `fastenv exec` has loopback only, and FastEnv's one bounded way out is an endpoint an operator declares on its
  version 1 server (`redesign-architecture.md`, I-3). `image` and `docker_arg` answer `ci_step_capability_refused`.
  With Docker nothing changes: the operator's grants decide at run time. Both refusals of FastEnv's canon are
  deduced from it, not decided by the owner.
- `sharp_selection` gives a run Sharp's trace of its change (`ctl/crates/flowd/src/sharp_selection.rs`, forge plan
  section 4.6 and owner decision 24). ctl links no Sharp crate: flowd runs the `sharp` program. A run of a
  registered workflow version may name a trunk commit (`ExecutionSpec.selection_base_oid`), and words for a forced
  full run (`selection_force_full`). Before the attempt's first step flowd then runs `sharp ci-trace` once in the
  step runtime, with the program and the toolchain bound read-only and the project's own clone as the repository.
  The trace is kept in the attempt record as the JSON text Sharp printed, and `GetExecution` answers it as
  `selection_json`. A step whose flow file says `select: rust-tests` runs with `SUPERFIELD_SELECTION=all`, or with
  `SUPERFIELD_SELECTION=selected` and one `cargo test` argument list a line in `SUPERFIELD_CARGO_TEST_ARGS`. With
  an empty selection flowd does not start the step: it records exit 0, the runtime `not_reached` and one line of
  output. Every other step runs as before. When Sharp gives no trace, flowd writes one that runs everything and
  names the cause (`selection_not_configured`, `base_not_in_repository`, `sharp_did_not_run`,
  `sharp_gave_no_trace`). The operator's pinned gate never selects. `select:` and `inputs:` on one step are
  refused when the flow file is registered. The receipt is unchanged: it does not hold the trace, and a step that
  did not run counts as passed in it. Off by default. It ran on the forge demo on 24 December 2026 and has no
  test.
- `build_store` binds a store of compiled crates into every step (`ctl/crates/flowd/src/build_store_mounts.rs`,
  forge plan section 4.7). `<owner>` is the folder that holds the project's registered repository. A host program
  outside every job makes and fills `<root>/<owner>/store` as a trunk-only store of `forge-rustc-cache`. flowd binds
  it read-only at `/cache/rustc-store`, binds a store of the attempt's own read-write at `/cache/rustc-job`, binds
  the wrapper read-only, and puts the wrapper's settings in front of the step's command. The read-only bind is the
  protection: a job cannot write the shared store, whatever it sets. The attempt's own store is
  `<root>/<owner>/flowd-jobs/<execution>/store`, with a `job.json` that says when its last step ended. The host
  program counts it and removes it. One attempt of trunk's commit and the named workflow version takes the store
  that the host program opened for a build of trunk (`<root>/<owner>/warm/<commit>.json`), once. An owner with no
  trunk-only store gets no mount, and the step runs as before. Off by default. It ran on the forge demo on
  23 December 2026 and has no test.

## Unavailable execution profiles

At startup flowd checks each configured named execution profile against the
limits the local runtime can actually enforce. If a hard limit is unavailable,
flowd reports the profile as unavailable, names the unenforceable dimensions
and the runtime evidence, and suggests configuring a separately named weaker
developer profile under `execution_profiles:` in `config.yaml`. The diagnostic
also lists registered project consumers when policy provides them. This is a
profile-specific refusal: only runs that explicitly name the unavailable
profile are affected; runs that do not name it remain eligible.

When Docker does not report its backing filesystem, flowd says so explicitly
(`backing filesystem unavailable (Docker did not report Backing Filesystem)`)
rather than displaying an ambiguous `?`. Operators should resolve the Docker
storage and cgroup configuration before selecting the affected profile for a
protected run.

**Upgrade note — `network_grants` is a fail-closed migration, not a bug.**
Before `flowd-network-egress`, a bare `capability_grants: [{capability:
network}]` was sufficient on its own: granting `network` flipped a step's
container straight onto docker's own `bridge`, full outbound NAT included.
As of `flowd-network-egress`, that grant is no longer sufficient by itself —
it also requires a matching `network_grants` entry (above), naming which
egress-only docker network and forward proxy the grant actually means. An
operator who upgrades flowd on a node that already had a bare `network`
capability grant configured, with no `network_grants` entry added yet, will
see **every previously-granted step start refusing** the moment the new
flowd starts serving — a missing-`NetworkGrant` refusal, naming the exact
stanza to add, on every request that used to succeed. This is deliberate:
a step that used to get unrestricted `bridge` access does not silently keep
it just because nobody touched its config. Fix it by adding a
`network_grants` entry (scoped to the same step, or `step: ""` to cover
every step this node already grants `network` to) before or immediately
after upgrading — not by reverting the upgrade, which leaves the old
all-or-nothing exposure in place instead. §3's self-check no longer refuses
to *start* over a missing `egress_network` (`flowd-network-egress-self-
provisioned`: flowd creates it itself, and its own self-managed proxy,
the moment `network_grants` is non-empty; it pins the network's subnet,
because `egress_enforcement: policy_proxy` gives each container an address
with `--ip` and a docker daemon before 29 refuses that on a subnet docker
chose itself. It names the gateway too, since docker 28 records none for a
`--subnet` network otherwise. A network an operator created without `--subnet` is used as
found) — the one failure mode an
operator can still hit here is "this one step refuses" (no matching
`network_grants` entry), never a silent fallback to the old
grant-everything behavior.

**Relationship to `ci-command-network-grant`** (already merged, before this
feature): that feature is what lets a desugared `ci.command` step carry a
`capabilities: [network]` request through to flowd at all — before it
landed, `ci.command`'s synthetic step hardcoded an empty capability list, so
no grant, however configured, could ever reach it. This feature is a
different, later change: it does not touch whether a step's request
reaches flowd, only *what granting `network` means* once any step — a
`ci.command`-desugared one or an explicit `FlowStep`/`CiStep` — gets there.
Once both are live, granting this repository's own `ci.command` network
access (used for `cargo fetch` during CI, via this repository's own
`.forgectl.yaml` `ci.capabilities: [network]`) means granting it flowd's own
self-provisioned egress network and proxy plus a `network_grants` entry
naming `index.crates.io`/`static.crates.io` — no operator action beyond
writing that one `allow` list, since `flowd-network-egress-self-provisioned`
is what removed the "provision a real network and proxy by hand first"
step this section used to require.

Matching rules are the ones `container_capability::resolve` implements
today, ported unchanged: a request is a *set*; every requested capability
and every requested secret must match a grant (by exact step id or the `""`
wildcard; secrets additionally by `project` or `"*"`); any miss refuses the
whole set; an unknown capability name is a hard refusal naming the known
vocabulary (`known_capability_names`). Secret *names* are not a closed
vocabulary — a name with no grant fails the set-match, same outcome,
different reason string.

**Upgrade note — every node must upgrade past `flowd-secrets` before any
project commits `secrets:`.** A `FlowStep`'s `secrets:` is parsed under
`#[serde(deny_unknown_fields)]` (`../crates/flow/src/parse.rs`'s `StepYaml`); a
`CiStep`'s (`.forgectl.yaml`'s `ci.workflow[].secrets`) is checked the
sibling way this file's own keys always are — `crate::config_keys`'s
per-section inventory (`PROJECT_SECTIONS`), which refuses an unlisted key by
name rather than silently dropping it. Both mechanisms reach the same
result: an older `forgectl`/`flowd` build that predates this feature does
not know the `secrets:` key at all, and refuses to parse — not silently
ignore — a flow or `.forgectl.yaml` that names it. This is the same
fail-closed shape `network_grants`' own upgrade note above describes, but
sharper: that one is a *node* that keeps running until an operator adds a
grant; this one is a *node whose binary is simply too old to read the
record at all*, which means every node in a fleet must run a build that
includes this feature before any committed workflow first writes `secrets:`
on a step — the plan repo and flow files are shared, so the oldest node in
the fleet is what decides whether a `secrets:`-bearing commit parses
anywhere. Roll out flowd/forgectl fleet-wide first; only then commit the
first `secrets:` step.

**Operator note — `AmbientCapabilities=CAP_CHOWN` on `flowd.service`.**
§6.4's file-mount delivery chowns each secret file to the *caller's* uid
(not flowd's own) so the confined container — running `--user <uid>:<gid>`
— can read a file the caller cannot reach by host path. `chown(2)` to a uid
other than the calling process's own requires `CAP_CHOWN` on Linux; §9's
unit runs flowd as the unprivileged `flowd` user with no capability grant,
which is sufficient for every mechanism through `flowd-network-egress` but
not for this one. An operator upgrading to `flowd-secrets` must add
`AmbientCapabilities=CAP_CHOWN` (and `CapabilityBoundingSet=CAP_CHOWN`) to
`flowd.service` — §9's unit below has been updated to include it. Without
it, `write_secret_dir`'s chown fails and the run refuses
`error{internal}` before spawning anything (§8's "Secrets dir cannot be
created / chowned" row) — a loud, fail-closed break, never a silent
plaintext leak, but one every operator upgrading a real (non-dogfood,
separate-uid) install must actually do, not merely read about.

### 5.2 `policy.yaml`

`policy.yaml` sits beside the `config.yaml` flowd loaded:
`~/.config/flowd/policy.yaml` by default.

```yaml
gate:
  - uid: 1000                          # from SO_PEERCRED
    project: ctl                       # or "*"
    commands: [merge-feature, set-ci]   # subset of the gate family
    expires_at: 2026-09-05T18:00:00Z   # optional; absent = does not expire.
                                       # Mirrors the claim lease: a grant that
                                       # lapses on its own.
    features: ["*"]                    # optional; restrict to feature ids
```

A request matches an entry when uid, project, command and feature all
match and `expires_at` (if present) is in the future. No match → `refused`
with a `fix` that prints the exact entry to add. An expired entry is named
as expired in the reason, not treated as absent — an operator debugging
"why was this refused" should see the date.

Both files are re-read from disk on every request. They are small; this
bounds staleness of a revocation to zero requests rather than to a process
lifetime (the gap `flowd.md` closed for `ci-worker`'s per-iteration
re-read, applied to the daemon).

**`check_reuse`** lists the steps whose earlier result might stand for a run
(`flowd-reuse-receipt`, `crates/flowd/src/check_reuse.rs` and
`reuse_enforce.rs`). Absent, nothing is predicted. `mode: shadow` runs every
step and logs what a reuse would have done. `mode: enforce` is built and off,
compile only, untested. It loads only when all of this holds, and each gap is a
named refusal:

- The entry holds an `owner_approval` that names the project, exactly the
  entry's steps, the date, who approved, where the decision is written, and the
  sample: its first and last second and the comparisons of each step.
- flowd's own shadow log shows exactly that sample, with at least 14 days
  between the first and the last comparison of each step.
- No step has a miss since the sample began. A cleared miss still counts here.
- No predicted reuse since the sample began lacks a result, unless flowd's own
  record of the attempt shows that the step never started or exited with 0. The
  refusal names the execution. After the sample, an attempt that is still open
  when flowd starts does not refuse: a miss it records later stops the reuse.
- The install qualified as `protected`.

No approval exists, so nothing can turn it on today. In that mode each request
checks every precondition again, and one unknown means that the gate runs. A
reuse covers the whole gate or nothing. The signed `flowd.reuse-receipt.v1`
names the source run and the fingerprint. Platform takes it only for a project
with `reuse_decided_in`, only when it holds the source run's own receipt, and
never to land.
Open flake audits are unknown to flowd unless `flake_audits` names a file that
lists them, no older than one hour. Nothing writes that file today.

`registered_workflows: true` on a shadow entry also predicts for runs of a
registered workflow version (`crates/flowd/src/check_reuse_inputs.rs`). `steps`
may then be empty. Such a prediction is by declared inputs and is shadow only:

- A step of a flow file may declare `inputs:`, a list of paths of the checkout.
  A folder ends in a slash, `./` is the whole checkout, and no wildcard, absolute
  path or `..` is taken. At most 64. Registration refuses a bad declaration.
  A step that declares nothing is never predicted.
- Before a step runs, flowd digests the declared paths of the commit (path, mode
  and blob). It predicts a reuse when an earlier run of the same workflow version
  in the same environment passed the step on the same digest, and that run's
  step read record is usable: no open outside the declaration, no open of a file
  the commit does not hold, and no gap other than the ambient one and flowd's own
  read-only clone mount.
- The step always runs. After it, flowd records the read record, the time and
  the outcome: `hit`, `miss` or `ran`. A miss is written under `reuse-misses`
  with what flowd can say of its cause, and stops predictions for that step.
- It never sets `would_reuse`, so `mode: enforce` cannot read such a prediction,
  and `owner_approval` cannot name one. Canon lets only the operator's pinned
  gate be reused. `ReadReusePredictions` reports both samples under `approval`,
  with what the approval rule still misses.

`hosted_projects.images: {<project id>: <image>}` gives one hosted project an image that is not the template's.
The operator names each one. It ran on the forge demo on 23 December 2026 and has no test.

`hosted_projects.check_reuse: {max_age_hours: N}` gives every hosted project
that shadow entry. It has no mode. `ReadReusePredictions` also answers a session
with `operation.read` that may read the project's attempts, such as a project's
plan service. Before, it asked for `run.submit` and refused that session. All
of this ran on the forge demo on 23 December 2026 and has no test.

**`attempt_readers`** lets a named session read a project's attempts without
having begun them (`crates/flowd/src/attempt_readers.rs`). Absent, only the
session that began an attempt reads it.

```yaml
attempt_readers:
  - project_id: acme
    sessions: [forge-plan]
```

It opens two calls that only read: `GetExecution`, and `ResolveWorkflow`, which
says what manifest a registered version has at a commit. The session still needs
the action `operation.read`, and it does not need `run.submit`. Without an entry
`ResolveWorkflow` needs `run.submit`, as before. It is how
`forgectl-hosted-plan` reads the attempt it admits on without the session that
runs the attempts. Implemented, compile only, untested.

**`hosted_projects`** admits a project that no `projects` entry names
(`crates/flowd/src/hosted_projects.rs`). It is for a host program that makes
projects by itself, such as Platform (forge prototype plan, owner decision 21).
Absent, flowd knows only the projects the file names.

```yaml
hosted_projects:
  admissions_dir: /srv/platform/flowd-admissions
  repositories_root: /srv/platform/repos
  parent_sessions: [forge-hosted-plan, forge-hosted-executor]
  template:
    protected_destination: refs/heads/main
    image: <image>
    policy_version: "ci-policy/1"
    execution_profile: <profile>
```

- The host program writes `<admissions_dir>/<project id>.json` with `project_id`
  and `repository`, a path under `repositories_root`. The project id is a UUID.
  flowd reads the file on the project's first use and keeps the answer until it
  restarts. A path that leaves the root is refused.
- `template` is a `projects` entry without `project_id` and `repository`. Every
  admitted project gets it. `application` in a template is refused at load.
- A session registers workflows for such a project and reads its attempts only
  when three things hold: its parent is in `parent_sessions`, flowd bound it to
  that project at `CreateChildSession`, and it is not revoked. The parent
  sessions are enrolled by the operator with `may_delegate` and no project.
- `forgectl-hosted-plan --flowd-parent-credential <file>` and
  `flowd_platform_executor --per-project-sessions` make such a child per project
  and never show flowd the parent's token for a project call.
- The v1 gate reads `projects` only, so an admitted project has no v1 gate.
- A child that replaces another cannot continue or cancel the first one's
  attempt. The attempt holds the project's slot until its lease ends.

Implemented, compile only, untested. It ran once on the development host's demo.

## 6. Run step: the exact sequence

Today `ci_exec` (`crates/ci/src/exec.rs`) orders its guards: kind support →
image non-empty → refuse-without-docker + resolve-image → capability
resolve → capacity/slot → worktree → log → spawn. After
`flowd-switch-run-executor` the same order holds; the split is:

**Caller side** (`forgectl ci-exec`/`ci-worker`, or `workctl`'s flow engine,
via `RunExecutor::run_full_env_with_grants`):

1. Kind support — `RunExecutor::supports` still refuses `prompt` steps.
   Confinement — a `run` step with no container (no `container:` on the
   step and no image from the caller) is refused here, by name, before any
   socket is opened and before any command runs. There is no host-exec
   fallback. The one exception is the explicit unconfined permit, which only
   `workctl`'s hidden `--debug-no-sandbox` sets on `work`, `loop`, and
   `flow auto` (`ctl-refuse-unconfined-run-step`, owner decision 3 of
   `technical/control-flow-design.md`, 10 November 2026). `forgectl` has no
   such flag.
2. Capacity/slot — the caller's node-local slot accounting is unchanged.
3. Worktree — the caller creates it (git is the caller's), and passes the
   path as `workdir`.
4. Send `run_step`. Everything below is flowd.
5. On `ran`: write the caller's own log entry (already-scrubbed text),
   truncate to `RUN_OUTPUT_LIMIT` for `RunOutput::value()`, continue as
   today. On `refused`: `capability_refusal`. Tear down the worktree as
   today.

**flowd side**, in order, stopping at the first refusal:

1. **Peer check.** `SO_PEERCRED`; uid must be in `flowd-clients` (the
   socket mode already enforces this; checked again so the audit line can
   name the uid).
2. **Resolve the request set** against `capability_grants`,
   `secret_grants`, `network_grants` (§5.1). Any miss → `refused`. A
   request with a non-empty `capabilities` or `secrets` and `sandbox: null`
   → `refused`: "a capability without a container has nothing to grant it
   in" — no `prompt`-step exception, ever.
3. **Build the `SandboxConfig`** — the successor of `apply_granted_capabilities`
   and `sandbox_for_step`, now inside flowd. Start from the caller's
   `sandbox`; `network` granted → `network = <egress_network>` plus literal
   `HTTP_PROXY=`/`HTTPS_PROXY=` pushed into `docker_args` (the idiom
   `forge_sandbox::docker_argv` already uses for the private login `HOME`); `image`
   granted → replace `image`; `docker_arg` granted → append. Whenever that
   proxy env is pushed, `NO_PROXY` and `no_proxy` are pushed with it, holding
   `127.0.0.1,localhost,::1` merged into whatever value the step or the grant
   already set, after the `docker_arg` args so the merged value is the one
   docker keeps (`flowd-lane-proxy-sets-no-no-proxy`). Without them a client
   that honors the proxy for every destination — bun's `fetch`, 1.3.14 and
   1.4.4 — sends a step's request to a server the step itself started on
   `127.0.0.1` to the egress proxy, which refuses it with a bare 403. Cache mounts
   from `step.cache` are rooted under `cache_root` exactly as
   `universal-isolation.md` §"Per-step build caches" specifies.
4. **Secrets directory.** `mkdir -m 0700 <run_root>/<run-id>`; for each
   granted secret write `<run_root>/<run-id>/<name>`, mode `0400`, owner
   *the caller's uid* (from `SO_PEERCRED`). The caller's uid cannot reach
   these files by path (the parent is `0700 flowd`); the container process,
   running as that uid, can read them once bind-mounted. Append
   `--mount type=bind,src=<run_root>/<run-id>,dst=/run/secrets,ro` to the
   docker argv. `run_root` is under `RuntimeDirectory`, i.e. tmpfs: nothing
   touches durable disk. This is the same guarantee `flowd.md`'s
   tmpfs-plus-populate design gave, with one mount instead of two steps.
5. **Image.** `forge_sandbox::resolve_image` — pull or `dockerfile:` build —
   as today, but from flowd's uid.
6. **Spawn.** `forge_sandbox::docker_argv` → `docker run`, with `--user
   <uid>:<gid>` from `SO_PEERCRED` so files the step writes into `workdir`
   and the cache are owned by the caller, as they are today. `workdir` is
   bind-mounted at one stable in-container path, `/workspace`
   (`forge_sandbox::STABLE_WORKDIR`, `ci-target-cache-path-dependent-binaries`),
   for every checkout — a worktree or the trunk — because the shared target
   cache is only valid when the compiler saw the same paths in every run
   that fills it; a cached test binary built in one worktree otherwise reads
   `CARGO_MANIFEST_DIR` as another checkout's path. Values in the request's
   `env` that name the host `workdir` or a path under it
   (`FORGECTL_CI_REPORT`) are rewritten to the container's view; the caller
   keeps reading them at their host paths, and the run ledger and per-run
   log keep the host path. Commands are not rewritten. A linked worktree's
   `.git` is a gitfile naming a host gitdir, so its repository's common git
   directory is bind-mounted **read-only** at that host path
   (`forge_sandbox::git_common_dir_mounts`, `ci-worktree-git-unusable-in-container`):
   `git rev-parse HEAD`, `log`, `describe` and `clone file:///workspace`
   work in the step and HEAD is the run's sha, while nothing in the host's
   object store or any other worktree is writable to it; a main checkout
   needs no extra mount. Label the container
   `flowd.run=<run-id>` (§8, crash recovery). Capture stdout and stderr
   fully.
7. **Scrub.** For each resolved secret value, literal substring replacement
   with `***REDACTED:<name>***` in both streams, before anything is written
   or returned. Applied whenever the step had any secret, and skipped
   otherwise — scrubbing is not a mode switch a caller can turn off.
8. **Measure and remove.** `docker inspect --size` for `container_bytes`
   (flowd is the only thing that can inspect); `docker rm -f`.
9. **Clean.** `rm -rf <run_root>/<run-id>`.
10. **Record.** Append one line to the run ledger (§7.3) and write the
    scrubbed per-run log under `log_root/ci/`.
11. **Respond** `ran`.

### 6.1 Slot custody (`flowd-orphaned-steps-counted`)

**Root cause.** A node's slots are flock'd files that the client holds, so
slot custody belonged to the client, not the daemon. When the client died,
its lock died with it and the slot read as free, while flowd kept running
the container that client had submitted. Two runs then held one slot: on
2026-10-14 six CI containers ran at once on a node that reported 3/3 slots.

**Fix.** flowd takes custody of the slot as it starts the container. It
writes a custody record beside the slot and holds that record's lock until
the container has exited and the ledger line is written. A slot is held
when its file is locked or a live custody record names it. A dead client
leaves an orphaned step, which keeps its slot until flowd ends it. The
custody record is written while the client still holds the slot's lock, and
the client is checked again after the write; a client that died in between
is refused rather than run beside a new holder. Every client reads custody
only after it holds the slot's lock, so two clients cannot both take the
last slot.

**Ending an orphan.** `forgectl ci cancel <run-id>` asks flowd's
`cancel_run` request. flowd removes the container, writes the ledger line
with `stopped_by` set to `cancelled`, and releases the custody last. The
slot is free only after both.

## 7. Gate action

### 7.1 Sequence

1. Peer check as above. A command this daemon does not know is refused
   before policy is read, with the reason `unknown-command: flowd <version>
   has no gate command '<name>'` and an audit line. `adopt-merged` is such
   a command since its removal (`forgectl-adopt-merged-removed`, owner
   decision of 12 December 2026). Over v2 its wire value 7 is reserved and
   refused as an unknown gate action.
2. Policy match against `policy.yaml` (§5.2). No match or expired →
   `refused` with the entry to add. Audit line written **either way**.
3. Perform:

   | command | flowd does | `args` |
   |---|---|---|
   | `merge-feature` | Requires a run-ledger line: `project`, `sha == args.head_sha`, `workflow_hash == args.workflow_hash`, `exit_code == 0`. Missing → `refused` ("flowd has no passing run for 6926e54 under workflow hash …; run `forgectl sync-all <id>`"). Then, in a private clone under `~/.local/state/flowd/repos/<project>` kept in sync by fetch: fetch `args.branch` from the caller's repo path, verify it fast-forwards or merges cleanly onto the remote trunk tip `args.expected_trunk_sha`, create the merge commit as `push.git_identity`, `git push --force-with-lease=<trunk>:<expected_trunk_sha>` to `push.remote` with `push.key`. Return the new trunk sha. The caller then fetches, fast-forwards its own trunk, deletes the branch and updates the plan store — all in the caller's own files, as today. With `land_commit: true` (`forgectl-batch-ci-through-flowd`) `head_sha` is the tested commit itself, already composed on `expected_trunk_sha`: a batch tip, or a queued feature's speculative commit. flowd makes no merge commit and moves trunk to `head_sha` as it is, after the same ledger check and the same ancestry rule, so the commit pushed is the commit the ledger run tested. A request with `batch` and `members` is checked against the policy for every member, and its audit line names the batch and each member, on the push arm as on the `no_push` arm. | `head_sha`, `branch`, `workflow_hash`, `expected_trunk_sha`; optional `land_commit`, `batch`, `members` |
   | `set-ci`, `set-default-branch`, `import` | Policy + audit only; returns `done`. The caller performs the local write. (These write the caller's own plan store; flowd's contribution is that the act is policy-gated, expiring, and recorded where the caller cannot edit — see §2.) | command-specific echo |

   The merge is performed from flowd's own clone, not the caller's
   worktree, because flowd must not write into files the caller owns and
   because the thing being protected is *what reaches the remote*, not what
   the caller's local `main` says.

### 7.2 Gate audit log

`~/.local/state/flowd/log/gate-audit.jsonl`, one JSON object per request:

```json
{"ts":"2026-09-03T19:14:58Z","uid":1000,"pid":48213,"command":"merge-feature",
 "project":"ctl","feature_id":"flowd-daemon-design","outcome":"done",
 "detail":"pushed arbiter/main 6926e54..c4927b5","policy_entry":0}
```

`outcome` ∈ `done | refused | error`; a refusal carries the reason. The
file is append-only from flowd's side and unwritable by any other uid; that
is the whole of its tamper-evidence, and the document says so rather than
implying more.

### 7.3 Run ledger

`~/.local/state/flowd/log/runs.jsonl`, one line per completed `run_step`:

```json
{"ts":"2026-09-03T19:12:15Z","run_id":"20260903T191215Z-abc","uid":1000,
 "project":"ctl","sha":"6926e543","workflow_hash":"9f3c…","step_id":"ci",
 "exit_code":0,"duration_ms":41200,"secrets":["registry-token"],"network":true,
 "profile":"protected"}
```

`profile` is the install profile the node qualified for when it ran the
step (§9.1); a line without it is `developer` evidence.

This is what makes `merge-feature` a boundary rather than a permission
check: flowd ran the CI, flowd knows whether it passed, and flowd holds the
only key that moves trunk. The plan store's `ci_green` remains what
`forgectl check-merge-ready` displays; it is not what the push trusts.
`workflow_hash` is `ci_workflow_hash()` (`crates/core/src/config.rs`),
which after `flowd-secrets` folds `capabilities` and `secrets` names in, so
a step whose confinement request changed is a different hash and needs a
fresh green run.

### 7.4 Peer receipts and protected push authority

Implemented under `flowd-v2-peer-receipts-protected-push` (completing `flowd-transports.md` §7.2, §7.3):

1. **Receipt generation and signing (`signed-receipts`):**
   - Dedicated Ed25519 receipt key, distinct from TLS, the node identity key (`forge_core::node`) and the push credential (`check_key_distinctness` refuses to start on a shared path or shared bytes). Path: `receipt_key` in `config.yaml`, else the install profile's key custody path — protected: `~/.config/flowd/receipt.key` beside `config.yaml` (flowd account, `0600`); developer: `$XDG_CONFIG_HOME/flowd/receipt.key` (`~/.config/flowd/receipt.key`). Generated on first start as PKCS#8, `0600` in a `0700` directory; never rewritten. The key id is `rk-` + the first 16 hex of SHA-256 of the public key; startup logs key id, path and public key for the operator to copy into `trusted_executors`.
   - Issued only from `Succeeded` with cleanup confirmed (`ReceiptKey::sign_attempt`; `attempt_state::finalize`): no other state can produce a receipt.
   - Signs the domain-separated canonical payload: `flowd.execution-receipt.v2` + NUL + the RFC 8785 JCS bytes of the payload (`forge_flowd_protocol::receipt_canon`, canonicalizer `JCS_VERSION` pinned in the payload). Payload text from outside the process is parsed with duplicate-key and unknown-field rejection; every field is required (absent is an error, `expected_trunk_oid = ""` and `build = null` are the explicit "not bound" spellings). No secret values.
   - Binds: project, candidate object id and format, expected trunk tip (the destination's tip at candidate verification), execution and attempt ids, full manifest digest + format + schema, policy revision, ordered required step results, build provenance, platform, execution profile, install profile, issuer and receipt key id, timestamps, outcome and cleanup state. One receipt covers one whole attempt: step successes from different attempts cannot be assembled.
   - Implementation: `ring` 0.17 `ED25519` (already in the lockfile; `ed25519-dalek` was not added). `receipt::verify_strict` is the only verifier; see the module doc for what it covers relative to dalek's `verify_strict`. Not independently qualified.
   - Golden vectors (canonical bytes, digest, signature under a fixed test key) are pinned in `receipt_canon` and `receipt_tests.rs`; canonicalization drift fails CI.
   - Public manifest published alongside without secrets.
2. **Gate verification:**
   - The verifier takes the project's trusted key set (`trusted_executors`, `revoked_keys`): an unknown or revoked key id is refused before the signature is examined; a valid signature from an unknown key never passes.
   - Rejects a bad signature, disallowed profiles, stale receipts (beyond `receipt_freshness_seconds`), future timestamps, mismatched project/source/format/trunk, manifest digest or format mismatch, and policy revision mismatch.
   - Requires full step sequence from **one single successful attempt** (no stitching retries or nodes).
   - Protected gate rule: on a node that qualified as `protected`, `merge-feature` always requires a verified receipt, and a receipt whose `install_profile` is `developer` verifies but is refused (`InstallProfileNotProtected`). A developer node requires a receipt only when the project names trusted executors, and accepts developer receipts there.
3. **Protected push & destination CAS:**
   - Verifies target ref matches project `protected_destination` (full ref, e.g. `refs/heads/main`).
   - Verifies configured ancestry rule (`fast_forward_or_merge`, `fast_forward_only`, or `exact_parent`) in flowd's private clone.
   - Persists a `PushRecord` in `DurableStore` with `PushStatus::Pushing` before attempting network I/O.
   - Rechecks live gate policy immediately before issuing `git push --force-with-lease`.
   - Reconciles push outcome via authoritative `git ls-remote`:
     - Matching new OID → `PushStatus::Succeeded`, returns `Done`.
     - Stale trunk OID → `PushStatus::Failed`.
     - Moved trunk → `PushStatus::Conflict` (requires candidate rebuild and retest).
     - Inconclusive / network unreachable → `PushStatus::Unknown`, permanently recorded without automatic key reuse.

### 7.5 Production conformance audit & decisions recorded (`flowd-v2-decisions-recorded`)

The definitive v2 production conformance audit is recorded in [`flowd-transports.md` §11](../flowd-transports.md#11-production-conformance-audit--recorded-decisions).
All architectural, operational, and security decisions — single gRPC carrier over server TLS, pure-Rust in-repo capability authority, Kubelet-style atomic file-per-object checkpointing, JCS RFC 8785 canonicalization, Ed25519 receipt signing with `ring`, numeric budgets, rotation runbooks, and tested platform matrix across Linux/macOS/Windows — are verified with passing behavioral test suites (`tests/flowd_v2_conformance.rs`). Ambient OS UID authority is retired; all v2 operations require opaque session credentials.

## 8. Failure modes

| Situation | Behaviour |
|---|---|
| flowd not running | Client refuses by name, exit 6 (§4). Nothing is run or merged. |
| docker not running | flowd `error{docker}`; client exit 1. The step is not marked failed in the plan — it did not run (same as `refuse_without_docker` today). |
| Policy entry expired | `refused`, naming the entry and its `expires_at`. Audit line written. |
| No grant for a requested capability/secret | `refused`, zero cost, `fix` names the exact config to add. |
| Client disconnects mid-run | **Amended (`flowd-v1-boundary-repairs`): nothing is killed.** The v1 run path (`run_step_commands`, `Command::output()`) holds no client connection and cannot react to a disconnect: flowd runs the container to completion, cleans the secrets dir, and writes a normal ledger line with the real `exit_code`. Only the response write then fails (`EPIPE`). Disconnect-aborts-run is a v2 operation-lifecycle contract (`flowd-transports.md` §8.3); the amendment is pinned by `crates/flowd/src/server/tests.rs`'s disconnect-mid-run behavioral test. |
| Container exceeds the caller's timeout | The caller's timeout is the caller's; it disconnects; previous row applies (v1: the run still completes). flowd itself imposes no timeout. |
| flowd crashes mid-run | On next start, before accepting: `docker ps --filter label=flowd.run` → `docker rm -f` each; `rm -rf run_root/*` (tmpfs, so also empty after reboot). The caller saw a closed socket and treats the step as not-run. This is the docker-label reconciliation `flowd.md` shelved, landed as a startup step. |
| Secrets dir cannot be created / chowned | `error{internal}` before spawn; nothing ran. |
| `merge-feature` with no matching ledger line / receipt | `refused`; names missing receipt or unverified attempt; fix names `forgectl sync-all <id>`. |
| Receipt verification fails (revoked / untrusted / stale / profile) | `refused` with explicit `ReceiptVerificationError` reason. Audit line written. |
| Destination ref mismatch | `refused`; target ref differs from configured `protected_destination`. |
| Ancestry rule violation (merge commit on FF-only, or mismatched parent) | `refused` naming rule violation; no push attempted. |
| Pre-push live policy check failure | `refused`; marks durable push record `Refused`, aborts push. |
| Push credential missing, unusable, or the push fails after the local merge | The merge lands locally. The durable push record is `Pending`. The command exits 0. See the push-credential rule in section 9. |
| Push rejected (trunk moved) | `error{internal}`; reconciled via `ls-remote` as `PushStatus::Conflict`; candidate rebuild and retest required. |
| Push response lost / remote unreachable | `error{internal}`; reconciled via `ls-remote` as `PushStatus::Unknown`; no retry under new key. |
| `config.yaml`/`policy.yaml` unparseable at request time | `error{internal}` naming the file and line; flowd keeps serving other requests that do not need the broken file (a run step with no grants still runs). At startup the same condition refuses to start (§3). |
| Two clients, one slot | Not flowd's problem: capacity is the caller's (§6). flowd runs what it is asked to. |

## 9. Installation and operation

**Amended by [`lazy-spawn.md`](lazy-spawn.md).** The unit below, its install
script, and `enable --now` all remain fully valid — an operator who wants
flowd supervised, restarted on crash, and running whether or not anything
has asked it anything recently still gets exactly that by installing and
enabling it. `lazy-spawn.md` adds a second, unprivileged path alongside it
for fast local iteration (a client auto-spawns `flowd` on demand and it
self-exits after an idle window, `config.yaml`'s `idle_timeout_secs`): the
two compose rather than exclude each other, since a systemd-managed flowd is
already listening and simply never observes an idle timeout worth exiting
for. Where the two disagree about how the daemon starts and stops,
`lazy-spawn.md` wins; everything else about installing and running the unit
below is unchanged.

The default install is the same-user one (§5.0): `scripts/install-flowd.sh`
with no arguments, a `systemctl --user` unit, nothing outside `HOME`. What
follows in §9.0 is the explicit opt-in only.

### 9.0 System install (`--system`, `--profile protected`)

Reached only by `scripts/install-flowd.sh --system --reason "<why>"` (the
same as `--profile protected`) and by `flowd --system`, which loads the
system `config.yaml` below instead of the same-user one. Nothing defaults to
this tree, and no refusal or hint names it for a same-user run.

| Path (system install) | Owner:group | Mode | Purpose |
|---|---|---|---|
| `/usr/local/bin/flowd` | `root:root` | `0755` | The binary |
| `/run/flowd/` | `flowd:flowd-clients` | `0750` | `RuntimeDirectory`; tmpfs |
| `/run/flowd/flowd.sock` | `flowd:flowd-clients` | `0660` | The socket |
| `/run/flowd/runs/<run-id>/` | `flowd:flowd` | `0700` | Per-run secret directory (§6.4) |
| `/etc/flowd/config.yaml` | `flowd:flowd` | `0600` | Grants and node settings (§5.1) |
| `/etc/flowd/policy.yaml` | `flowd:flowd` | `0600` | Gate policy (§5.2) |
| `/etc/flowd/secrets/` | `flowd:flowd` | `0700` | File-sourced secrets, each `0600` |
| `/etc/flowd/push-key` | `flowd:flowd` | `0600` | SSH key for arbiter/`origin` trunk pushes |
| `/var/lib/flowd/cache/` | `flowd:flowd-clients` | `2770` | Build caches (`CacheMount`), setgid so container-written files stay group-readable |
| `/var/lib/flowd/durable/` | `flowd:flowd` | `0700` | `durable_root`: the durable store (`operations/`, `idempotency/`, `sessions/`, atomic JSON files). Laid out by the installer; flowd refuses to start, naming the path, when it cannot open it |
| `/var/lib/flowd/context/` | `flowd:flowd` | `0700` | `context_root`: context service namespace stores and operation runtime |
| `/var/lib/flowd/repos/<project>/` | `flowd:flowd` | `0700` | flowd's private clone for `merge-feature` (§7.1), kept in sync by fetch |
| `/var/log/flowd/gate-audit.jsonl` | `flowd:flowd` | `0600` | One line per gate request (§7.2) |
| `/var/log/flowd/runs.jsonl` | `flowd:flowd` | `0600` | The run ledger (§7.3) |
| `/var/log/flowd/ci/<date>/<run-id>.jsonl` | `flowd:flowd-clients` | `0640` | Per-run scrubbed output log |

Users and groups: system user `flowd` (no login shell, no home); group
`flowd-clients` — the operator adds the uid(s) that may talk to flowd, once;
`flowd` is a member of `docker`. The agent's uid is **not** in `docker`.

The watchdog's files on a system install: `/run/flowd/flowd-watchdog.sock`
(`flowd:flowd 0660`), `/run/flowd/flowd-watchdog.token` (`flowd:flowd
0600`) and the registry `/var/lib/flowd/watchdog/registry.json` (`0700
flowd:flowd` dir), as the system `flowd-watchdog.service` passes them.

`flowd.service`:

```ini
[Unit]
Description=flowd — operator grants, confinement and gate authority for forgectl/workctl
Requires=docker.service
After=docker.service

[Service]
User=flowd
Group=flowd
SupplementaryGroups=docker
# `flowd-secrets` §6.4: chowning a granted secret's per-run file to the
# *caller's* uid (not flowd's own, so the confined `--user <uid>:<gid>`
# container can read it) needs CAP_CHOWN — flowd otherwise runs fully
# unprivileged. Compatible with NoNewPrivileges=yes below: an ambient
# capability systemd grants before exec is not the setuid/file-capability
# escalation that flag blocks.
CapabilityBoundingSet=CAP_CHOWN
AmbientCapabilities=CAP_CHOWN
RuntimeDirectory=flowd
RuntimeDirectoryMode=0750
RuntimeDirectoryPreserve=no
EnvironmentFile=-/etc/flowd/env          # 0600 flowd:flowd; EnvVar secret sources
ExecStart=/usr/local/bin/flowd --config /etc/flowd/config.yaml
Restart=no                                # a failed self-check is for the operator to see
KillMode=mixed
TimeoutStopSec=900                        # let a running step finish
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=/var/lib/flowd /var/log/flowd /run/flowd
ProtectHome=read-only                     # worktrees under /home are bind-mounted by dockerd, not read by flowd

[Install]
WantedBy=multi-user.target
```

Install (once, as root; `flowd-bound-scaffold` ships this as
`scripts/install-flowd.sh`), in this order — **install, bootstrap, start,
verify the fingerprint, enrol controllers** (`clean-vm-install-test`):

1. **Install.** `scripts/install-flowd.sh --profile protected`: create user
   and groups; create the paths in §3 with their modes; `chgrp
   flowd-clients /run/flowd` is done by `RuntimeDirectory`; add the
   operator's uid to `flowd-clients`; remove it from `docker`. Write
   `config.yaml` (including `endpoint:`, `tls_cert:`, `tls_key:` and
   `installation:` for the v2 endpoint) and `policy.yaml`.
2. **Bootstrap.** `flowd bootstrap operator --config /etc/flowd/config.yaml
   --out <0600 file>` as root (or as `flowd`), before the first start. This
   mints the installation's first operator credential exactly as
   [`flowd-transports.md`](../flowd-transports.md) §6.1–6.2 describe and
   prints the server certificate's SHA-256 fingerprint. §9.4 has the
   details; it is never a network method.
3. **Start.** `systemctl enable --now flowd`. The first log line must read
   `install profile: protected (8 protected checks passed)` (§9.1).
4. **Verify the fingerprint.** On every client, compare the fingerprint
   printed at step 2 against the endpoint's certificate out of band
   (`openssl s_client ... | openssl x509 -noout -fingerprint -sha256`)
   before trusting it; a discovered address is a routing hint, never a
   trust anchor.
5. **Enrol controllers.** With the operator credential, `EnrollController`
   on the administrative service (`flowd-transports.md` §6.1). Worker
   sessions are children of a controller and are refused the
   administrative route by action.

### 9.0.1 Other profiles

A developer-profile install (`--profile developer --prefix <dir>`) has no
bootstrap step and behaves exactly as before: it reports `developer` by
design and nothing in §9.4 applies to it.

### 9.1 Install profiles (`protected-install-profile`)

Four named install profiles exist, and `scripts/install-flowd.sh --profile
<name>` lays down one of them:

| Profile | Installer does | Who runs flowd |
|---|---|---|
| `user` (default) | the §3 same-user layout under `HOME` and the XDG directories, owned by the invoking user; flowd, forgectl and workctl in `~/.local/bin`; a `systemctl --user` unit. No account, no root (§5.0). | the invoking user |
| `protected` (`--system`) | the system install of §9.0: the `flowd` user and the `flowd`/`flowd-clients` groups; the §9.0 system table with its owners and modes, key custody included; the system `flowd.service`, the `flowd-watchdog` binary and `flowd-watchdog.service` (§4.2; wanted by `flowd.service`, enable it with `systemctl enable --now flowd-watchdog`), and the watchdog registry directory. Root only, and only with `--reason`. | the `flowd` account, under systemd |
| `developer` | the same-user path of [`lazy-spawn.md`](lazy-spawn.md) §8: the §3 layout under a required `--prefix`, owned by the invoking user, no account, no unit, no root. | the invoking user, usually lazy-spawned |
| `closed-account` | the system install with no account of flowd's own (§9.5). Root only, and only with `--account` and `--reason`. It creates no user and no group. | the one product account, which is closed, under systemd |

`--dry-run` prints the plan for either profile (`plan: <kind> <path>
<owner:group> <mode>` lines) without root, a built binary, or any change to
the host.

**The active profile is qualified, never declared.** `config.yaml` has a
`profile:` field (`developer` or `protected`), but it only states intent.
At startup, after the §3 self-check, flowd runs the protected qualification
(`crates/flowd/src/profile.rs`) and reports `protected` only if every named
check holds:

| Check | Protected invariant |
|---|---|
| `separate_uid` | the process runs as the resolved `flowd` account, which is not root |
| `service_groups` | groups `flowd` and `flowd-clients` both resolve |
| `socket_dir_custody` | the socket's directory is `flowd:flowd-clients`, `0750` or stricter |
| `socket_custody` | the socket, if present, is `flowd:flowd-clients`, `0660` or stricter |
| `config_custody` | `config.yaml` is `flowd:flowd`, `0600` or stricter |
| `policy_custody` | `policy.yaml` is `flowd:flowd`, `0600` or stricter |
| `push_key_custody` | `push-key` is `flowd:flowd`, `0600` or stricter |
| `worker_isolation` | the worker (any `flowd-clients` member other than `flowd`) has no path to the socket except through its group, and none to the push key: nothing on the way to the socket is world-accessible, the key is readable by its owner only, is not in the worker group, and is not a symlink |

Anything else is `developer`, including this repo's own same-user dogfood
install. Startup prints exactly one line naming the result:

```
flowd: install profile: protected (8 protected checks passed)
flowd: install profile: developer (protected qualification failed: separate_uid: no `flowd` system account resolves on this host; ...)
```

A config that declares `profile: protected` and does not qualify refuses to
start (after printing that line) rather than downgrading silently; a config
that declares nothing or `developer` still reports `protected` when the
checks pass. A label can raise nothing and lower nothing.

The qualified profile is carried on everything flowd reports or produces:
`GetServerInfo`'s `profile` field (`flowd-protocol`'s `InstallProfile`,
`install_profile` on the gRPC `ServerInfo`), every `runs.jsonl` line (§7.3,
`profile`), and every v2 `AttemptRecord`. Absent on the wire or in an old
record means `developer`, and every signed receipt's `install_profile`
(§7.4): a protected gate refuses developer-profile receipts by this field.

Upgrade: replace the binary, `systemctl restart flowd`. In-flight run
steps finish (`KillMode=mixed` + `TimeoutStopSec`); new connections are
refused during the restart window and clients report exit 6. Rollback is
the previous binary. flowd has no schema to migrate: its only durable
state is two append-only logs and its config.

Log retention: `log_root/ci/` follows the same policy `forgectl ci prune`
applies to the caller-side logs today (`crates/ci/src/log.rs`); the two
`.jsonl` ledgers are never pruned by flowd — they are the audit trail, and
rotation is the operator's `logrotate`, with `copytruncate` forbidden
(append-only means append-only).

Observability is the two log files and `journalctl -u flowd`. There is
deliberately nothing else: no metrics port, no health endpoint. `systemctl
is-active flowd` is the health check.

### 9.2 The per-user development daemon (`consumer-first-gate`)

The systemd unit above is the production path. Beside it sits a second,
equally supported path for one developer on one machine: the **per-user
development daemon**. It runs as the invoking user, needs no `flowd` account,
no root and no unit, and reports the `developer` install profile (§9.1), so
its run evidence can never satisfy a protected merge policy. It is for taking
a new repository through its first gate, and for dogfooding.

Start it in one of three ways:

```
scripts/install-flowd.sh --profile developer --prefix ~/.local/flowd
flowd --config ~/.local/flowd/etc/flowd/config.yaml &    # explicit start
FLOWD_BIN=/path/to/flowd forgectl sync-all <feature>     # lazy spawn
```

The second line starts it by hand. The third lets the client start it: a
confined command that finds no socket resolves a `flowd` binary
([`lazy-spawn.md`](lazy-spawn.md) §3), spawns it and waits for the socket.
The daemon exits after `idle_timeout_secs` with nothing outstanding.

Every "flowd is not running" refusal names both paths: `systemctl status
flowd` for the system service and the commands above for this one.

Two first-gate rules apply on a node like this:

- **Setting the trunk branch needs no flowd client when no flowd is
  configured.** `set-default-branch` is a gate command only on a node that
  names a flowd (`flowd.socket` or `flowd.endpoint` set). A node that names
  none has no protected executor to ask, so the command edits the project
  config locally.
- **A missing or unusable push credential never blocks a merge.** Pushing
  trunk to the arbiter or `origin` is a backup, not part of landing work.
  When the node has no `push:` section, when the ssh remote's `push.key` is
  not a readable file, or when the push itself fails, `merge-feature` still
  lands the merge on the local trunk, records the push as pending, exits 0,
  and says so in one line that names the key path or the cause. Callers such
  as `workctl run --merge` must not treat that as a refusal, park the feature,
  or stop. `forgectl backup` is the retry. `merge-feature --no-push` stays as
  the explicit local-only form (§7.1). A node still refuses a merge for the
  reasons that concern the work: a missing run-ledger line, a workflow hash
  mismatch, or a failed live policy check.

A refused `merge-feature` for a missing run names both workflow hashes: the
one the merging checkout computed and the one(s) already recorded for that
commit, with the config file the merging side read. A run made from a
feature worktree whose CI config differs from trunk records under the
worktree's hash. The pinning is deliberate and is not weakened: merge from a
checkout whose config matches the run, or re-run `sync-all` there.

**Where the expected hash comes from.** `merge-feature` never trusts the
`workflow_hash` in its request. flowd reads `.forgectl.yaml` at
`args.expected_trunk_sha` from the caller's repo and computes the CI workflow
hash from it (`crates/flowd/src/gate_trunk.rs`). A request that sends a
different hash is refused, naming both hashes. A trunk flowd cannot read is
refused too, so a branch that edits `ci.command` cannot pass with its own
green run.

The gate checks order is fixed. First, when `push:` is configured, flowd reads
the destination's live `refs/heads/<trunk>` through the push remote. A value
other than `args.expected_trunk_sha` is refused as a moved trunk, with the
retest marker and "nothing was pushed", before any hash is computed. Only then
does flowd compute the hash, so a trunk sha the caller's repo does not hold is
never read for config.

**Receipt finding (`gate-hash-from-trunk-config`).** The execution receipt's
manifest does not bind `ci.command`. Its steps come from the gate flow file the
registered project pins by path and digest (`flowd-transports.md` 7.1), read
from trunk. The trunk-config hash check is the only binding of `ci.command`, so
the protected-node narrowing to the developer profile does not apply.

**Bootstrapping the first CI config.** The gate is pinned to trunk's CI
definition, so a new repository has nothing to pin to. `forgectl bootstrap-ci
<command>` is the one documented way to land the first config. It refuses
unless trunk has no `ci.command`, writes `.forgectl.yaml`, and commits it on
trunk with the trailer `Forgectl-Bootstrap: first-ci-config`. That trailer is
the evidence that marks the commit as a bootstrap rather than a gated merge.
After it, trunk has a CI definition and every later change goes through the
normal gate.

The first config lands with what it needs. `--include <path>`, repeatable,
commits each named file or directory in the same bootstrap commit as
`.forgectl.yaml`, so a command such as `bash scripts/ci-gates.sh ci` never sits
on a trunk that lacks `scripts/ci-gates.sh`. A relative path resolves against
the current directory. A path that does not exist, or that resolves outside the
repository or into `.git`, is refused before anything is written. The included
files are the only changes the clean-checkout check lets through. When the
command names a repository-relative script that is neither on trunk nor
included, `bootstrap-ci` prints a warning naming it and still commits. The file
also records the trunk the bootstrap ran on in its `trunk` key, never `''`.
`bootstrap-ci-lands-script-and-trunk` added both.

The first config also names an image. `run-ci` refuses any feature when neither
`ci.image` nor `sandbox.image` is set, and there is no unconfined fallback. So
`bootstrap-ci` refuses, naming `ci.image`, when no config layer sets either key,
and writes and commits nothing. `--image <name@sha256:digest>` supplies one,
which it writes to `ci.image`. An operator layer that already sets
`sandbox.image` needs no flag. A Melt app copies its tag's image from
`melt/docs/design/consumer-ci.md`. `consumer-melt-ci-image` added this.

### 9.2.1 How a stopped flowd comes back (`flowd-respawn-and-start-budget`)

A host with no unit needs no one to start flowd again. A command that is about
to send flowd a request over the v1 socket, and finds nothing answering, starts
it ([`lazy-spawn.md`](lazy-spawn.md)):

1. The binary is `$FLOWD_BIN`, else `flowd` on `PATH`: the installed release,
   never a cargo build.
2. The config is `$FLOWD_CONFIG`, else the user `config.yaml` (§5.0). flowd is
   started only when that config names the socket the command asked for.
3. The command waits up to 30s for the socket (`$FLOWD_SPAWN_TIMEOUT_SECS`
   changes it), then sends its request. A daemon that exits first is reported at
   once. A refusal names the spawn log, `<socket>.spawn.log`.

These commands start it: the confined CI steps of `run-ci`, `sync-all`,
`ci-exec` (one step or a job workflow) and `ci-worker`; the gate commands (§7),
such as `merge-feature`; `registry sync`; `ci cancel`; the ledger adoption that
`sync-branch`, `check-merge-ready` and `merge-feature` run; `show --full` and
`show-plan` when the project declares a scheduled or tag profile; and `workctl`'s confined steps and
its dry run.

These start nothing, so a stopped flowd stays stopped after them: `peers`,
`next`, and any other command that only reads or edits the plan; the claim
commands, which only ask a running daemon whether it is stale; `workctl status`
and `flowd grants list`, which report on a running daemon. Nothing starts under
an isolated or external profile (`$FLOWD_PROFILE`). On a node that names
`flowd.endpoint`, the gate commands, `registry sync`, `ci cancel` and the ledger
adoption send the v1 socket nothing, so they start nothing.

### 9.3 Trust rotation (`trust-rotation`)

Implemented in `crates/flowd-client/src/trust.rs` (client) and the `trust:` block of `config.yaml` (`crates/flowd/src/config.rs`).

**Planned TLS rotation.** The operator publishes the new anchor and starts a rotation. The client accepts the old and the new anchor for a bounded window (`trust.tls_rotation_window_secs`, default 24h, at most 7 days, never 0). When the window ends the old anchor is retired and only the new one is accepted. A second rotation cannot start inside the window.

**Compromise rotation.** The order must arrive over an administrative channel independent of the TLS anchors (operator config push or out-of-band pinned file). An order that arrives in-band is refused, because the compromised anchor could forge it. A compromise rotation drops every old anchor at once, even mid-window. A client that has not heard from the administrative channel for `trust.max_offline_secs` (default 7 days) fails closed: it accepts no anchor until the channel confirms again.

**Receipt key retirement.** Retired receipt public keys are listed in `trust.retired_receipt_keys` (`key_id`, `retired_at`). They are honoured only when `trust.historical_receipts` names an explicit reason, and only for receipts issued at or before `retired_at`. Listing retired keys without that policy makes the config load fail. With no policy a retired key is never accepted. A key that is compromised belongs in `revoked_keys`, not here.

**Redirects.** A request that carries a credential never follows an HTTP redirect (301, 302, 303, 307, 308). `trust::check_redirect` refuses it and names the target.

### 9.4 Operator bootstrap and lost-credential recovery (`clean-vm-install-test`)

Implemented in `crates/flowd/src/bootstrap.rs` as the `flowd bootstrap
operator` subcommand; `scripts/install-flowd.sh` names it in its next steps.

**Bootstrap.** `flowd bootstrap operator [--config <path>] [--out <file>]`
runs on the installation's own disk, as root or as the `flowd` account, and
refuses every other caller by name. It opens the durable session store at
`durable_root`, mints the operator session (`operator`, depth 0, every
administrative action) with 256 bits from the OS random generator, stores
only the credential id and a SHA-256 verifier, and appends a
`session.bootstrap` line to the store's audit log that names the session and
never the secret. The secret is returned exactly once: on stdout, as the
last line, or into the file `--out` names, which is created `0600` and must
not already exist. It never appears in process arguments, logs, the audit
log or a URL. Run as root, the command hands the store's files to `flowd`
afterwards so the daemon can write them. With `tls_cert:` configured it also
prints `server certificate fingerprint: sha256:<hex>` — the digest of the
certificate's DER bytes, what `openssl x509 -fingerprint -sha256` prints —
so a client can verify the trust anchor out of band instead of trusting the
first process listening. A second run while an operator session is live is
refused, naming that session and the recovery command.

**Recovery from a lost operator credential** is the same command with
`--recover`, root only. This is the smallest mechanism that works: it revokes
the existing operator session and every session descended from it (recorded
as `session.revoke` with outcome `emergency` in the audit log, one line per
session), then mints a new operator exactly as above. Nothing about it is
reachable over the network: there is no reset RPC, no pairing token and no
default credential, and the daemon need not be running. Controllers enrolled
under the old operator are gone with it and are re-enrolled from the new
credential. The choice of mechanism was the implementing agent's, within the
constraint that recovery needs root and revokes the old tree.

### 9.5 The closed-account profile (`flowd-protected-install-on-hosted-platform`)

Implemented in `crates/flowd/src/closed_account.rs`, compile only, untested. It
is off until `config.yaml` holds a `closed_account` block. Every other profile
is unchanged by it, and a host that qualifies as `protected` today still does.

**Why.** The owner decided on 25 November 2026 that no product asks for a
second user id. Platform accepts only a protected receipt (forge plan decision
2). This profile runs flowd as the one account the product already has, and
relies on that account being closed: nobody logs in as it, and only root's
units start processes as it. Whether a closed account meets the owner's rule is
the owner's to say. It has not been asked.

**Its receipts name it.** `install_profile` says `protected-closed-account`
when every check held up to the signature, and `developer` when one did not. It
never says `protected`, because the two promise different things. No verifier
takes it by default:

- Platform takes it from the one key that `PLATFORM_CI_CLOSED_ACCOUNT_KEY`
  names. Without that setting it is `receipt_profile_not_accepted`.
- `forgectl-hosted-plan` takes it from the one key that
  `--landing-closed-account-key` names.
- This flowd's own gate takes a receipt of this profile or a stronger one, and
  no developer receipt.

**A developer receipt, for the forge prototype only.** A `developer` receipt is
advisory, and every verifier refuses it for a landing. The forge prototype has
one exception, off by default, by owner decisions 12 and 14 of
`docs/prototypes/forge-prototype-plan.md` and the owner's answer of
23 December 2026 ("we don't need protected install nor dedicated ci host"):

- `forgectl-hosted-plan --prototype-only-landing-unprotected-key <id>` names
  one of the keys of `--landing-receipt-keys`. An attempt of a `developer`
  install then admits a candidate when that key signed its receipt. Without the
  flag the program refuses it with "is a developer install, not a protected
  one", as before. The program logs at its start that the flag is set.
- Platform has its own setting for the same receipt,
  `prototype_only_accept_unprotected_flowd_receipt`, and a landing needs both.
- Every other check stays in both: the attempt, the commit, the landing
  workflow, the signature, the policy, the trunk and the age.
- This flowd's own gate still takes no developer receipt.

It is no product setting. It compiles and is untested.

flowd also records its verdict as an event of each attempt:
`{"protection": "protected-closed-account", "held": ..., "because": ...}`. It
signs no reuse receipt under this profile.

**The declaration.** `closed_account: {trusted_units: [...]}`. It names each
system unit that may run processes as the account, `flowd.service` among them.
`flowd-git.service` is needed too. A unit name with `@` is refused, so a user
manager is never trusted. A
declaration that the host does not keep is a refusal to start that names every
failed check. It never falls back to another profile.

**The key.** `flowd receipt-key new --out <path>` makes it once, as root. It
lies in `/etc/flowd/keys`, which only root can enter. systemd opens it
(`OpenFile=`, version 253 or newer) and hands flowd the descriptor. flowd takes
it before it does anything else, seals its own memory (`PR_SET_DUMPABLE`), and
never looks for the key by a path.

**Git.** flowd holds the Docker group, and whoever holds it can become root.
flowd's clones belong to the account, and git runs what their `config` and
`hooks/` name. So flowd's unit runs no git (`crates/flowd/src/git_apart.rs`).
Root's folder `/usr/local/libexec/flowd` comes first on the unit's `PATH`, and
its one entry, `git`, is a link to the flowd program. Called by that name, flowd
hands the arguments, the folder, the `GIT_*` variables and the three streams to
`flowd git-helper` in `flowd-git.service`. That unit runs as the same account
with no Docker group, and refuses to start with one. When it does not answer,
the git call fails.

| Check | What must hold | When |
|---|---|---|
| `system_unit` | flowd runs in `/system.slice/flowd.service` as one ordinary uid, with no capability, in the host's own pid and user namespaces | start |
| `account_closed` | one name for the uid, no login shell, no `.ssh`, no user manager, no linger, no subordinate ids | start |
| `runtime_closed` | the Docker socket is `root:docker` and closed to others, the docker group has no member in the group database, the account is in no group that leads to root, `docker_api` is unset | start |
| `key_custody` | the descriptor is root's own file, read-only, and flowd's account cannot open its path | start |
| `process_sealed` | the program was unreadable for the account when it started, no core file, memory sealed | start, then live |
| `ptrace_closed` | `kernel.yama.ptrace_scope` is 1 or more, so no process of the account can enter a running `docker` client, which holds the Docker group | start |
| `git_apart` | `git` is root's link to this program, and `flowd-git.service` answers and holds no Docker group | start |
| `program_custody`, `config_custody`, `policy_custody` | root alone can write each file and every directory above it. The programs of flowd and of the watchdog are unreadable for the account | start |
| `state_custody` | every state root is the account's alone | start |
| `session_callers` | the old socket is off, and TLS is configured | start |
| `no_push_key` | no push key on this host | start |
| `sole_occupant` | every process at this uid is in a trusted unit, or in a container that Docker lists as an attempt of this flowd. No other process holds the docker group | live |
| `job_boundary` | see below | each attempt |

The live checks run every two seconds on a thread of their own, around each
step, and directly before each signature. The first failure is final until a
restart. An attempt that this flowd process did not begin is never protected,
so an attempt that spans a restart is not.

**The job.** A step runs as flowd's own uid, never as the owner of a path, with
no capability and a read-only root. flowd reads the final `docker` arguments
and starts nothing whose host paths are other than the attempt's workspace,
the project's clone (read-only) and the attempt's secrets (read-only). A
project with a `dockerfile:` image, a registered cache or a host network is
refused. An image that is not pinned by digest runs, and is not protected.

**What it protects against.** Code under test cannot read the receipt key,
flowd's memory or flowd's config, and cannot reach Docker. A stray process at
the account's uid ends the protection when it is seen. It has no known way to
Docker, and so none to root, the key or flowd's memory: that rests on the checks
above, and nobody has tried to break it. The Docker group would be the way. Any
process that gets it can read the key, and the guard may not see it.

**After a loss.** When flowd logs that the profile is lost, an operator treats
the key as read. The stolen key would sign green receipts long after the loss,
and a restart does not change that. Before the next start:

1. Take the key's id out of `PLATFORM_CI_CLOSED_ACCOUNT_KEY`,
   `PLATFORM_CI_RECEIPT_KEYS`, `--landing-closed-account-key` and
   `--landing-receipt-keys`.
2. Move the key file away, and make a new one with `flowd receipt-key new`.
3. Empty flowd's `repos` folder. What a stray process planted in a clone would
   run again in `flowd-git.service`, which is a trusted unit.

Nothing enforces these steps. flowd qualifies again after a restart without them.

**What it does not protect against.**

- Root, a kernel fault, or an escape from the container.
- A trusted unit that is taken over. It shares flowd's uid, so it can write
  flowd's state, use the TLS key and fake a result. A clone whose `config` a
  process of the account changed takes over `flowd-git.service` in this way.
- A process that appears and ends between two scans.
- What only the installer checks, and only once: the password lock, `sshd`,
  sudoers, cron and `at`.
- Accounts that `getent` does not list, such as those of a directory service.
- Secrets in files and the TLS key. Every process at the uid can read them.

**Where it is never protected.** An owner's own machine, or any host where an
agent or a person runs at the account's uid. A host where workloads, a deploy
or a forward run at that uid outside the named units. A host that runs
`fastenv serve` as this account, because it needs a user manager. A host with
the account in the docker group database. A host whose context service runs
confined commands (`context-service.md`), because their containers are not attempts. The
profile covers Docker jobs only. FastEnv jobs, where the plan puts CI, have no
such profile: a process of the same uid can join them.

**Installing it.** `sudo scripts/install-flowd.sh --profile closed-account
--account <name> --reason <why>`. It refuses an account that does not exist, is
root, is the one you logged in with, or is open. It names what is open and
changes nothing. `--dry-run` prints the plan. `flowd bootstrap operator
--privileged` works in the session store as the store's owner and not as root,
so a link the account put there leads root nowhere.

## 10. What forgectl and workctl change

`forgectl` (`flowd-switch-run-executor`, `flowd-gate-authority`):

- `crates/core/src/bound.rs` *(new)*: `BoundRequest`, the sealed `Bound`
  (private fields; only obtainable from a successful `run_step`; only usable
  via `into_sandbox_and_mounts(self)`), `resolve_bound` as the socket
  client. `crates/core/src/container_capability.rs` is deleted; its
  resolution logic moves into `crates/flowd` *(new)*; its tests move with
  it and run in-process without a socket.
- `RunExecutor::run_full_env_with_grants` loses its `capability_grants`
  parameter and sends `run_step` instead. `CiExec.capability_grants` goes
  with it. `GlobalConfig.capability_grants` and the `GLOBAL_SECTIONS` entry
  for it are removed — grants live in `~/.config/flowd/config.yaml` only, and
  `~/.config/forgectl/config.yaml` no longer has a place to put one (a
  leftover entry is a load-time error naming the new location).
- The gate family keeps `merge-feature`, `force-close` and `pr merge` (`release-tag` was removed on 15 December 2026, `forgectl-groups-are-not-releases`; `set-ci`, `adopt-merged`, `set-default-branch` and `import` left it on 14 November 2026, because flowd only answered `done`; `adopt-merged` was removed on 12 December 2026's owner decision). It is advisory on a developer host: the caller picks the socket. The check for that family becomes:
  connect, send `gate`, act on the answer. The capability variable stopped
  recognising `gate` as a token (exit 2, naming the change) so that no
  script kept "working" by accident. Since 4 November 2026 nothing parses
  that variable at all, and the classifier is `is_gate_command`.
- `merge-feature` splits: readiness computation and the local bookkeeping
  stay; the merge commit and push become the `gate` request in §7.1.
- Refusal text for the gate family names `~/.config/flowd/policy.yaml`
  instead of a capability-variable value.

`workctl` (`flowd-gate-authority`):

- `workctl/src/governance.rs` `merge_feature`: the line that set the
  capability variable to `gate` and the `granted_gate` parameter are
  deleted. The two-check
  contract (exit status *and* stdout announcement) stays exactly as
  written — it guards against an old `forgectl` on `PATH`, which is a
  different threat.
- `workctl sandbox` (the *agent* sandbox, not a run step) is unchanged by
  this document: it is the operator's own confinement of the agent process,
  configured in `local.json`, and it still spawns docker from the
  operator's uid. Moving it behind flowd is a separate decision, not taken
  here.

## 11. Out of scope

- A status, health, metrics or query endpoint of any kind.
- Any cross-node behaviour: grant registry, remote grant query,
  revoke-everywhere, peer discovery. flowd is node-local.
- Secrets for `prompt` steps, or any path by which an agent vendor's
  credentials pass through flowd.
- Reimplementing TLS or terminating it anywhere in the egress path — the
  self-provisioned proxy (§5.1, `flowd-network-egress-self-provisioned`) is
  SNI-peek only, never a TLS-terminating one, exactly as the
  operator-provisioned design it replaced already specified.
- Moving `workctl sandbox` (the agent sandbox) behind flowd.
- Holding the node's Ed25519 identity key (`forgectl node`) or serving
  `git-serve`. flowd holds the *push* credential only. Whether the node key
  should also move into flowd is a real question for `multimaster-forge.md`,
  not decided here.
- A schema/format-version mechanism for `secrets:` on committed YAML. The
  rollout rule stands: every node upgrades past `flowd-secrets` before any
  project commits `secrets:`.

## 12. Implementation map

| Section | Feature |
|---|---|
| §3 layout, §4 protocol, §5 config parsing, §9 install script, socket skeleton, resolution logic ported, `bound.rs` client | `flowd-bound-scaffold` |
| §6 in full for capabilities (no secrets yet), `RunExecutor` switch, deletion of in-process resolve, docker-group move, §8 crash recovery | `flowd-switch-run-executor` |
| §5.1 `secret_grants`, §6.4, §6.7, `secrets:` on `FlowStep`/`CiStep`, `ci_workflow_hash` folding, `worker.rs` peer-fold resilience | `flowd-secrets` |
| §5.1 `network_grants`/`egress_network`, §6.3 network branch | `flowd-network-egress` |
| §3 self-check provisions (not just checks) `egress_network`; flowd spawns and manages its own default proxy; `network_grants[].proxy` becomes optional | `flowd-network-egress-self-provisioned` |
| `crates/ci/src/workflow.rs` walking `ci.workflow` through the same `run_step` path | `flowd-ci-workflow-executor` |
| §5.2, §7 in full, §10 gate changes in forgectl and workctl, the `gate` capability token retired | `flowd-gate-authority` |
| §4 `dry_run` amendment (the `would_run` response), deletion of the in-process `describe` path | `workctl-flow-show-dry-run` |
| Final doc pass: `flowd.md` status, `architecture.md` §Capabilities and §Sandboxing, README | `flowd-adoption` |
| §7.1 authority-resolved execution and §8.1/§8.2 v2 execution attempts: `flowd-transports.md`'s `BeginExecution`/per-step `SubmitRun`/`GetExecution`/`CancelExecution` surface, authority-owned attempt records (one slot, one isolated shared workspace per complete sequential attempt), daemon-resolved manifests (registered `projects:` in policy.yaml), restricted RFC 8785 JCS intent/manifest digests, confined builders with recorded provenance, exact merge-candidate binding, non-gating developer workspaces, policy adoption that cannot remove required checks | `flowd-v2-execution-attempts-provenance` (see `crates/flowd/src/execution.rs`; cross-node receipts and protected ref pushes are a later feature) |
| §4.1, `flowd-transports.md` §8.3 & §8.4 runtime supervision: external authority-controlled watchdog arming and persistence, crash reconciliation without blind replay, idempotent cancellation with container stop verification, attempt horizons/deadlines, continuous secret-scrubbed output draining across chunk boundaries, `OUTPUT_LIMIT_EXCEEDED` termination and diagnostic capture, degraded executor capacity reservation retention, control/build concurrency partitioning via semaphores, non-blocking network event loop, CPU/memory/disk runtime limit enforcement, and numeric budgets | `flowd-v2-runtime-supervision` |
| §4.2: the independent `flowd-watchdog` process (own socket, token, registry, systemd unit), the arm-before-any-runtime gate in `BeginExecution`, per-step lease renewal, confirmed/unconfirmed disarm, degraded mapping at flowd startup | `execution-watchdog` |
| §7.4, `flowd-transports.md` §7.2, §7.3, §7.4: dedicated Ed25519 receipt key distinct from TLS/SSH/node keys, canonical JCS receipt with NUL domain separator, public manifest attachment without secrets, gate verification allowlist & single-attempt requirement, protected ref CAS push with ancestry rules (`fast_forward_or_merge`, `fast_forward_only`, `exact_parent`), pre-push durable persistence & live policy recheck, lost push reconciliation via `git ls-remote` (conflict on moved trunk, inconclusive unknown without key reuse), credential isolation, and disaster recovery runbook | `flowd-v2-peer-receipts-protected-push` |
| §4, `flowd-transports.md` §6, §10: migrate forge-ci and forgectl to v2 client over gRPC/TLS, gate retry with the same idempotency key on timeout (the server returns the recorded result), sequential attempt slot and step execution, gate exit codes without false "flowd is not running" | `flowd-v2-client-migration` |
| §3.1, §9, `flowd-transports.md` §9: qualify portable v2 client on Linux, macOS and Windows against Linux authority; deliberate IPv4/IPv6 loopback and container bridge provisioning; launcher policy forbidding auto-spawn of external authorities or writable binaries; honest support matrix; macOS Docker Desktop boundary reduction to developer mode; WSL classified as Linux support | `flowd-v2-platform-qualification` |
| §3.3, `flowd-transports.md` §3.3 & §10: retire ambient OS UID authority; enforce opaque session credentials for all v2 operations; legacy listener modes (`disabled`, `session_routed`, `legacy_uid`); downgrade and fallback prohibition across all failure scenarios; isolated credential protection | `flowd-v2-retire-uid-authority` |
| §9.5: the closed-account profile, its key by descriptor, its checks and its guard (compile only, untested) | `flowd-protected-install-on-hosted-platform` |
| §5.2 `check_reuse`: shadow predictions, and enforcement that no record turns on (compile only, untested) | `flowd-reuse-receipt` |
| §7.5, `flowd-transports.md` §11: final v2 production conformance audit; record single carrier, library versions, rationale, maintenance policies, budgets, rotation runbooks, test vectors, platform matrix, and durable store risk analysis amendment | `flowd-v2-decisions-recorded` |

## 13. Open questions

Carried, not closed:

- **Should the node identity key move into flowd?** Today `forgectl node`
  generates and holds the Ed25519 key in the agent's uid. If peers accept
  plan-store state on the strength of that key, an agent can sign as the
  node. Moving the key into flowd and routing `git-serve`'s forced command
  through it would extend the boundary to the fleet edge. Real, not
  decided, belongs to `multimaster-forge.md`.
- **Two different-policy `NetworkGrant`s sharing one `proxy`** get the same
  enforced allowlist; per-container ACLs need identity plumbing not built
  here (`flowd.md` §Open questions). Still true for flowd's own
  self-provisioned proxy (`flowd-network-egress-self-provisioned`): it is
  one proxy per node, not one per step, unless a future revision gives each
  distinct `NetworkGrant` policy its own proxy instance.
- **The proxy's access log** is a sink flowd's scrubbing never reaches — for
  an operator's own bring-your-own proxy (`network_grants[].proxy` set
  explicitly), still fully open. For flowd's own self-provisioned proxy,
  flowd controls the logging configuration it starts that proxy with and
  can disable access logging (or log only the allow/deny decision and
  hostname, never a full URL) by construction — whether it actually does,
  and whether that is enough given the proxy still sees plain-HTTP query
  strings in full, is for `flowd-network-egress-self-provisioned`'s own
  implementation to settle and document, not assumed here.
- **The independent security pass on §6.4** — the bind-mounted secrets
  directory, its ownership dance, and what `docker inspect` (now
  flowd-only) still shows — is required before `flowd-secrets` ships, not
  assumed from this description.
- **`set-ci` through flowd is policy+audit only.** Whether
  they should also require a matching run-ledger line (as `merge-feature`
  does) is a cheap strengthening; left out of `flowd-gate-authority`'s
  first cut so that the ledger's shape settles first.
