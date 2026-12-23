# CI sandbox backends: docker first, fastenv later, never root

Status: design (`flowd-ci-sandbox-without-docker`, phase 1). Line references
are to this tree at `2f9efed` unless another repository is named. Blueprint
references are to Blueprint's commit `9caccad`, now under `blueprint/` in the monorepo. fastenv
references are to `~/superfield/monorepo` at `646b56b`.

## The rule

Decided by the user on 2026-10-14:

- CI jobs and superfield tooling never run as root.
- CI isolation comes from exactly one declared backend: `docker` or
  `fastenv`. The two are mutually exclusive per run.
- Inside the backend the job runs as an unprivileged uid, with every
  capability dropped and `no-new-privileges` set. There is no `--privileged`
  and no nested container, ever.
- The host-side privilege of the backend (the docker daemon, or a fastenv
  service) is set up once by an admin. It is the isolation provider, not the
  job.
- Landlock, seccomp, `no_new_privs` and a delegated cgroup may be applied
  inside a job for hygiene. They are never an isolation tier, and no config
  value can select them as one.
- Postgres for DB tests runs as a plain process inside the job (monorepo
  `melt-testpg-unprivileged`, rev `6645a1d`). Postgres refuses uid 0, so it
  needs the opposite of root. No test has a remaining reason to start a
  nested container.

## What is true today

- Every CI step is a `docker run` built in one place,
  `docker_argv_with_lifecycle_in` (`crates/sandbox/src/lib.rs:497-703`).
- The default run is already least-privilege: `--cap-drop=ALL`
  (`lib.rs:586`), `--security-opt=no-new-privileges` (`lib.rs:595-602`),
  `--user <owner uid>:<gid>` (`lib.rs:629-632`), `--network=none` unless
  granted (`lib.rs:531-533`), and no `docker.sock` mount (`lib.rs:40-47`).
- The `nested_containers` capability undoes all three hardening defaults:
  `--privileged` instead of `--cap-drop=ALL` (`lib.rs:583-584`), no
  `no-new-privileges` (`lib.rs:595`), and no `--user`, so the container
  starts as root (`lib.rs:616-628`). It also forwards
  `FORGE_NESTED_CONTAINERS=1` (`lib.rs:669-672`).
- An operator can reach the same place by hand: a `--privileged` in
  `docker_args` already suppresses `--cap-drop=ALL` (`lib.rs:582`, test at
  `lib.rs:1413`).
- Availability is one probe, `docker_available` (`lib.rs:308-310`), used by
  flowd (`crates/flowd/src/execution.rs:248`, refusal at `:1072-1078`).
- The run record, `StepResultFile` (`crates/core/src/plan/results.rs:123-160`),
  names the image and the profile. It names neither the backend nor the uid.

## Config schema

Two new keys in the `ci:` section of `.forgectl.yaml`
(`crates/core/src/config.rs:366`, key inventory
`crates/core/src/config_keys.rs:66-90`):

```yaml
ci:
  sandbox: [docker]      # ordered; names from {docker, fastenv}
  require: docker        # optional; must be listed in `sandbox`
```

- `sandbox` is an ordered list of backend names. Unknown names, an empty
  list and a duplicate are refused at config load, like a capability typo is
  (`crates/core/src/capability_names.rs:52-70`).
- `require` pins the backend. When it is absent the first entry is
  required. So every run has exactly one backend, chosen from the committed
  file, never from what the host happens to have.
- Later entries record that the project's gate is known to pass there too.
  They are never probed as a fallback. A node uses one of them only when
  `require` names it. (See "Decisions" for the alternative.)
- A project that writes neither key keeps the pre-backend path unchanged,
  `nested_containers` included. Its runs still record `docker` and the uid
  they start as (0 for a `nested_containers` run). This keeps ctl's own CI
  passing until `ci-docker-test-lane` moves it over.
- A project that writes either key is refused at config load
  (`ProjectConfig::validate`, `crates/core/src/ci_backend.rs`) for
  `nested_containers` in `ci.capabilities` or any `ci.workflow` step, and
  for `--privileged`, any `--cap-add`, a `--user` of `0` or `root`, an
  `unconfined` or `no-new-privileges:false` security option, a
  `docker.sock` mount, or host pid/ipc/uts/userns in `ci.docker_args`. The
  same check runs again on the final argv
  (`forge_sandbox::backend::check_unprivileged_argv`).

## Selection and probe order

1. Read `require`, else `sandbox[0]`. That is the backend.
2. Probe that backend only. `docker` is `docker_available()`
   (`lib.rs:308`). `fastenv` is a probe of the fastenv service socket (below).
3. Probe fails: refuse the run before a slot, worktree or log exists. Do not
   probe the next entry. Do not run on the host.
4. Probe succeeds: build the backend's argv, check it against the
   unprivileged invariants (below), then run.
5. Record the backend and the job uid in the run record.

## Refusal messages

Each refusal names the backend, what was missing, and the one-time admin
setup. Exact text:

- docker missing:
  `CI sandbox 'docker' is required by ci.sandbox in .forgectl.yaml, and 'docker version' did not answer on this host. An admin sets this up once: install Docker Engine, start the daemon, and add the flowd user to the 'docker' group. There is no fallback to another backend or to the host.`
- fastenv missing:
  `CI sandbox 'fastenv' is required by ci.sandbox in .forgectl.yaml, and no fastenv service answered. fastenv forks need CAP_SYS_ADMIN for the overlay mount (monorepo crates/fastenv/src/fork.rs:69), so an admin must install the fastenv host service once. That service does not exist yet. There is no fallback to another backend or to the host.`
- privilege requested:
  `CI sandbox refuses '<flag>': a CI job runs as an unprivileged uid with --cap-drop=ALL and no-new-privileges. Privileged and nested containers are not allowed (docs/technical/ci-sandbox-backends.md).`
- root job:
  `CI sandbox refuses to run the job as uid 0: the mounted workspace <path> is owned by root. Run CI from a checkout owned by an ordinary user.`
- unknown backend:
  `ci.sandbox names '<name>', which is not a CI backend. Known: docker, fastenv.`
- require not listed:
  `ci.require is '<name>', which ci.sandbox does not list.`

## Run-record field

`StepResultFile` gains one optional field, left out when absent so every
existing result reads and writes byte-identically (the pattern of `profile`,
`results.rs:146-150`):

```yaml
sandbox:
  backend: docker
  uid: 1003
  gid: 1003
```

One function decides the argv and the tier for both executors:
`forge_sandbox::backend::confine_ci`. forgectl's own executor
(`run_confined`, `crates/ci/src/exec.rs`) and flowd's spawn
(`crates/flowd/src/spawn.rs`) both call it. flowd returns the tier in its
`ran` response (`RunStepResponse::Ran::sandbox`, `crates/core/src/bound.rs`),
so a run flowd executes records the same fact as one forgectl executes. The
value travels as `RunCost::sandbox` into the record written by `run_ci`
(`crates/workflow/src/lib.rs`) and the CI worker (`crates/ci/src/worker.rs`).
For `ci-exec`, the declaration is read from `.forgectl.yaml` at the run's
commit (`committed_ci_sandbox`), before any worktree exists.

`show-feature` prints it on the CI line after `profile=`:
`sandbox=docker uid=1003 gid=1003`, or `sandbox=unrecorded`
(`forge_workflow::recorded_ci_sandbox_label`). An older flowd sends no tier,
which reads as unrecorded. A result
with no `sandbox` field predates this feature. It is not evidence of an
unprivileged run.

## The docker backend's exact argv

For a CI step, with workspace `<ws>` owned by `<uid>:<gid>`:

```
docker run --rm -i
  -v <ws>:/workspace [-v <cache host>:<cache path> ...]
  -w /workspace
  --network=none                       # or the granted egress network
  --cpus=<n> --memory=<m> --memory-swap=<m> --pids-limit=<p>
  --cap-drop=ALL
  --security-opt=no-new-privileges
  --user <uid>:<gid>
  --read-only
  --tmpfs /tmp:rw,exec,size=2g
  -e HOME=/tmp [-e NAME ...] [operator docker_args]
  <image> <cmd>
```

- Everything up to `--user` is today's default path (`lib.rs:511-638`), with
  the `nested_containers` branches gone.
- `--read-only` and the `/tmp` tmpfs are new. They match the demo's proven
  shape: `melt-demo-ops-dash` `docs/ci-container.md` at `1b0d24f` ran the
  full demo gate as uid 1003, `--cap-drop=ALL`, `no-new-privileges`,
  read-only root, and `--network none` for DB tests (315 passed, exit 0).
  Writable paths are the bind mounts and `/tmp`. A project needing more
  writable space declares a `ci.cache` mount, which is already a bind mount.
- The builder checks its own output before returning: it refuses if the
  argv holds `--privileged`, a `--cap-add`, a root `--user`, a `docker.sock`
  mount, or lacks `--cap-drop=ALL` or `no-new-privileges`. That check runs
  after operator `docker_args` are merged, so an operator flag cannot undo it.
- The docker daemon holds root on the host. That is the one allowed admin
  dependency. The job's own processes never hold it.

## The fastenv tier

fastenv cannot be a backend yet. Its fork mounts overlayfs in the host
namespace and documents `Requires CAP_SYS_ADMIN (overlayfs mount)`
(monorepo `crates/fastenv/src/fork.rs:69`, `fork_base` at `:70-75`). Its exec
spawns `crun` with no user namespace. An unprivileged flowd measured here
got `overlayfs mount failed ... Operation not permitted`
(`docs/technical/ci-isolation-backends.md:108-110`).

What a fastenv tier needs, none of which exists:

- A fastenv host service, installed once by an admin, holding
  `CAP_SYS_ADMIN`, reached over a socket by the unprivileged flowd. This is
  the fastenv analogue of the docker daemon.
- Host bind mounts for the workspace and caches
  (`ci-isolation-backends.md:126`, `exec.rs:42-49` in fastenv).
- A non-root uid for the job inside the fork, with all capabilities dropped.
- A run id on each fork so flowd reconcile can reap it
  (`ci-isolation-backends.md:127`).

Until then `fastenv` is a valid config name whose probe always fails, with
the refusal above. The schema is stable for when the service lands (the
monorepo `fastenv-design` group).

## The native fastenv backend

Feature `ctl-ci-fastenv-backend`, `crates/sandbox/src/native_ci.rs`. Evidence is advisory: a stateful provider
double, no real fastenv, container or toolchain image (owner decision, 31 October 2026: protected proof is not
required, honesty rules stay).

`run_native_ci_job` is the native `confine_ci`. A docker job is an argv. A native job is a request to a provider,
so it submits one job and observes the exact incarnation it was given. The provider interface is ctl's own trait,
`NativeCiHost` (capabilities, start, observe, receipt, stop). ctl links neither fastenv nor melt-runtime, because
`scripts/product-deps.toml` allows neither link. The adapter from that trait to fastenv's wire protocol is
`native_wire.rs` (`ctl-native-ci-wire-adapter`, next section).

- **Admission, before any side effect.** The request must carry an authenticated principal and domain, a mapped
  non-root uid and gid, an image pinned by digest, bounds for memory, hard storage and wall clock, and a profile the
  provider serves. Every mount must be on the operator's approved list, at no wider access than approved (a
  read-only approval never allows read-write), at a clean absolute path. Every egress endpoint must be approved and
  offered by the provider. `nested_containers` is admitted only on proven recursive nested scopes ("The nested wire
  adapter" below) and otherwise refused, naming the missing piece. A sibling launch is never offered. A provider that does not prove user mapping, storage limits or mounts
  refuses the request. A refusal names the field, is unsupported and never green, and nothing falls back to docker or
  the host.
- **Green needs three facts.** The provider observed the exact incarnation exited with code 0, and a
  `NativeReceipt` binds that exit to the request's SHA, incarnation, profile, image digest and controller epoch
  (a SHA-256 over those fields and the exit code). A missing or unobserved exit, a missing, unparsable or tampered
  receipt, a receipt for another candidate, incarnation, profile or epoch, a stale incarnation and an uncertain
  provider are all `Unknown`. A non-zero exit is `Failed` only with a binding receipt.
- **Outcomes.** `Passed`, `Failed`, `Killed` (signal), `Interrupted` (the provider ended or lost the job before an
  exit), `Refused`, `Unknown`, `DeadlineExceeded { stopped }` and `Cancelled { started, stopped }`. Only `Passed`
  maps to a success conclusion. `Cancelled` maps to the cancelled conclusion and everything else to failure.
- **Deadline and cancel** stop the exact incarnation and then check the provider shows it ended. `stopped` is true
  only on that observation. An exit observed before or while stopping is reported as it happened. Cancel before the
  start sends nothing. A provider that dies mid-run ends at the deadline as `DeadlineExceeded { stopped: false }`.
- **Restart.** The job id derives from the SHA, image digest, command and controller epoch, so a restarted
  controller resends the same request and the provider starts nothing twice. A new epoch is a new job.
- **Run record.** `NativeCiOutcome::tier` names backend `fastenv` and the mapped uid and gid. A refusal records no
  tier.

`backend_available(CiBackend::Fastenv)` is no longer a constant. See "The wire adapter" below.

Defeat runs (`native_ci_tests.rs`): `defeat_run_inferring_green_from_a_missing_exit_is_caught` makes a missing exit
green and shows the false green. `defeat_run_relaxing_the_mount_and_endpoint_scope_lets_the_access_canaries_through`
relaxes the scope and shows the unapproved mount and endpoint reach the provider.

Not observed, so unsupported until a follow-on supplies it:

- a real toolchain job on the native server (see "The wire adapter" for what ran instead)
- the installed ctl promotion
- authenticated grants against a real socket grant authority, real mounts of the approved cache, a real mapped user,
  real network and storage enforcement
- the installed `fastenv-ns` lacks pinned-root, relay and nest-narrow, so those grant cases report "not run:
  reinstall"

## The wire adapter

Feature `ctl-native-ci-wire-adapter`, `crates/sandbox/src/native_wire.rs`. Evidence is advisory (owner decision, 31
October 2026: protected proof is not required, honesty rules stay). The tier is a fixture server on a real unix
socket that speaks the documented frames and runs the job's command as a real child process on the host.

- **Frames, not a link.** `WireHost` implements `NativeCiHost` by speaking `crates/fastenv/docs/service-seam.md`
  version 1 itself: a `capabilities` line with `hello.versions` and the job token, then envelopes
  (`protocol`, `session`, `request`, `scope`, `incarnation`, `body`) for `create`, `prepare`, `activate` and `stop`,
  and the `snapshot` query. ctl links neither fastenv nor melt-runtime. `ctl_manifests_do_not_link_fastenv_or_melt`
  reads every manifest under `ctl/`, and its defeat run shows the checker flags a manifest that does. No library was
  added (`decisions.md`).
- **Restart safe.** Every request id and the session id derive from the job id, so a restarted controller sends the
  same ids and the server answers from its record. A reply that does not carry the request id and the body digest
  that were sent is `Unknown`. The digest is the server's canonical form, checked against a hand-computed vector.
- **Receipts are authenticated.** A `NativeReceipt` carries `key_id` and an ES256 signature over a context string and
  the binding. The verifier key is `NativeApproval::provider_key`, enrolled by the operator, never taken from the
  provider's reply. No enrolled key, another key id, an unsigned receipt and a forged signature are `Unknown`. Defeat
  run: `defeat_run_accepting_a_forged_provider_signature_is_caught` (and the same over the wire) turns the forged
  receipt green when the check is removed.
- **The attest frame is ctl's proposal.** fastenv serves no `attest` and has no receipt wire message (seam document,
  "Owner decision state": open). The adapter asks `{"query":"attest","incarnation":...}` only when the server lists
  `attest` among its operations. A server without it makes every run `Unknown` when a provider key is enrolled.
  With no key enrolled the observed exit of the exact incarnation is accepted and the evidence is
  `EvidenceTier::Advisory`, never protected (owner decision, 31 October 2026; feature
  `ctl-native-wire-limits-and-unattested-runner`). A receipt that is served is checked in full, so a forged or
  partial receipt stays `Unknown` by name. The frame is exercised only against the fixture.
- **Every limit is bounded.** `native_wire::limits_of` sends `cpus` (`JOB_CPUS`), `pids` (`DEFAULT_PIDS` when the
  request names none), memory and disk above zero. The real server refuses `limits.cpus: null` at `prepare` as
  `unbounded-limit`. `tests/fixtures/native_ci_job_spec.json` pins the spec, and fastenv's `wire_agent_job.rs`
  drives that file through create and prepare on the real in-process server (advisory evidence).
- **When `backend_available(Fastenv)` is true.** `native_wire::readiness` is the only authority. It returns true only
  when the adapter is compiled in, the installed launcher at `/usr/local/libexec/fastenv/fastenv-ns` lists `barrier`
  and `map-user`, a grant token is provided (`FASTENV_GRANT_TOKEN_FILE`), and a server on `FASTENV_SOCKET` (default
  `/var/lib/fastenv/service/fastenv.sock`) negotiates version 1 and lists `create`, `prepare`, `activate`, `stop`,
  `remove`, the profile `native-worker`, the tier `grant`, a hard disk bound and volume mounts. `attest` is not required: without it `Ready::attested` is false and every
  run is advisory. Otherwise
  the refusal text of `missing_message` names the first missing piece. On the development host the answer is false:
  the installed server serves version 0 only and no operator command issues a token.
- **A ready backend is still not an argv.** `confine_ci` answers a selected `fastenv` with
  `native_is_not_an_argv_message`: a native job runs through `run_native_ci_job`, and the `ci-exec` call sites have no
  native path yet. Nothing falls back to docker or the host.
- **Process inventories.** `process_inventory(marker)` reads `/proc`. `cancel_stops_the_real_process_and_the_inventory_shows_it_gone`
  and `the_deadline_stops_a_real_process` show the job's process absent before, present while the job lives and
  absent after the wire `stop`. A cancel whose stop ends the job by signal stays `Cancelled`. A deadline stop whose
  signal exit the server records is reported as `Killed`, never green. `a_service_killed_from_outside_is_killed_never_green` kills a real service with
  SIGKILL and gets `Killed`, never green.

Grant host: `grant_host_the_installed_launcher_lists_what_the_adapter_needs` runs the installed `fastenv-ns` as the
invoking user under `FASTENV_HOST_GRANT=1`. It asserts `barrier` and `map-user`. The installed launcher lists
`barrier map-user nest-scope`, so the `pinned-root`, `relay` and `nest-narrow` cases print
`not run: grant_host_launcher_<feature>: ...: reinstall`. Without the variable the test records a skip by name.

Not observed, so unsupported until a follow-on supplies it:

- a real toolchain job (cargo, a pinned image) on the native fastenv server: no version 1 server is installed or
  serving, no token issuer exists, and the server's capabilities report neither volumes nor `attest`
- a real kill of the controller process: the restart case drops the connection and reconnects, and the controller is
  not a separate process
- the child processes of the fixture run without a namespace, cgroup, mapped user, mount or network limit, so no
  containment is claimed
- the frame of `attest` against the real server, and any result from `ci-exec` using the native path

## Native nested service fixtures

Feature `ctl-nested-containers-via-fastenv`, `crates/sandbox/src/native_nested.rs`. Evidence is advisory: a stateful
provider double, no real fastenv spawner, namespace, cgroup, Postgres or mail process (owner decision, 31 October
2026: protected proof is not required, honesty rules stay). ctl links neither fastenv nor melt-runtime, so the types
mirror the wire shapes of `crates/fastenv/src/ns/nest/{authority,wire}.rs` (`Approval::to_wire`) and the provider is
the `NestHost` trait.

- **Translation.** `translate` turns a `ServiceDecl` (Postgres or mail kind) into a child request for a private
  loopback scope with empty capabilities and credentials. `nest_depth` defaults to 0, so a fixture has no further
  delegation unless its declaration asks and the parent policy allows. A Docker socket, `privileged`, host network,
  egress, capabilities, devices and sibling (parent-label) placement are refused by field as unsupported.
- **Two independent checks.** `admit` is the controller's check against the parent's committed policy. `confine` is
  the provider spawner's check against the policy it pinned. They share no code. A wider approval, a stale version and
  a wrong parent are refused at the second even when the first approved.
- **Every ancestor pays.** `Ledger::charge` reserves the child against its parent and every ancestor in one step or not
  at all, so a descendant that fits its parent but not the job is refused. The charge is conservative: a descendant is
  charged in addition to its ancestors' own limits. It is returned only after cleanup is observed.
- **Fences.** `fence` (a policy transaction) and `cancel` cover a scope and its descendants. A prepared child is
  re-checked at `activate` against its whole lineage and is cancelled, never released. `tighten` narrows descendants in
  place deepest first or ends them, narrows the scope's own pin, and commits the next version only when all of that is
  observed. A provider that cannot narrow leaves the fence up at the old version.
- **Cleanup is observed.** `close` completes a scope only when the provider's recursive inventory of that scope and all
  its descendants is empty. An empty immediate cgroup is not enough. `run_with_services` is green only when the job
  exits 0 and every fixture's teardown is observed complete.
- **Restart.** The scope table is journaled. `Controller::recover` stops every journaled scope deepest first and adopts
  none.

Defeat runs (`native_nested_tests.rs`):
`defeat_run_a_wider_child_approval_is_rejected_by_independent_confinement` (the controller approves anything, the
spawner check refuses), `defeat_run_acknowledging_cleanup_on_an_empty_immediate_cgroup_is_rejected_by_the_subtree_inventory`
and `defeat_run_charging_only_the_immediate_parent_admits_the_over_budget_descendant`.

Superseded in part by "The nested wire adapter" below: the adapter, the `ci-exec` decision, real stand-in
children, the supervisor SIGKILL and the narrowing refusal now exist at fixture tier. What stays unobserved is
listed there.

## The nested wire adapter

Feature `ctl-native-nested-real-run`, `crates/sandbox/src/native_nest_wire.rs` and `native_nest_wire_tests.rs`.
Evidence is advisory (owner decision, 31 October 2026: protected proof is not required, honesty rules stay). The
tier is a fixture server on a real unix socket that speaks ctl's proposed nested frames and starts real child
processes on the host as the invoking user. The children are `sh` and `sleep` stand-ins named for the Postgres and
mail fixtures. They run without a namespace, cgroup, mapped user, mount or network limit, so no containment is
claimed. Nothing here is protected.

- **Frames, not a link.** `impl NestHost for WireHost` speaks the version 1 envelope of the job adapter. The mutations
  are `nest_prepare` (parent, scope, `Approval::to_wire`, command), `nest_activate`, `nest_cancel`, `nest_stop` and
  `nest_narrow`. The queries are `nest_inventory` and `nest_ready`. Feature `fastenv-wire-nesting-frames` made
  fastenv's version 1 server serve them (`crates/fastenv/docs/service-seam.md`, "The nesting frames of the version 1
  wire, as implemented"). The adapter is unchanged: fastenv's own tests send the same literal frames to the real
  in-process server. `attest` stays explicitly open. A server that does not list the frames makes the nested path
  unsupported and names the first missing one. ctl links neither fastenv nor melt-runtime, so the adapter itself has
  not been run against the real server in one process.
- **Restart safe.** Request ids derive from the scope id and the purpose, so a restarted supervisor sends the same
  ids and the server answers from its record. `nest_stop` carries a nonce, because a stop retry must reach the
  server. The journal is written before the provider is asked (state `Preparing`), through a temp file, an fsync and a
  rename, so a SIGKILL mid-spawn leaves a scope the restart can end and never a half-written table.
- **Independent confinement over the wire.** The fixture parses the approval off the frame and runs `confine` on the
  policy it pinned. It does not call `admit`. A refusal comes back with the stable refusal code and the adapter maps
  it to the typed `NestRefusal`.
- **Subtree inventory.** `nest_inventory` returns `immediate` and `descendants`. The adapter accepts it only when it
  names the scope that was asked about. The fixture finds a scope's processes by the scope lineage in each process's
  environment, so a descendant that left the process group is still listed. The tests check the same facts with
  `/proc` command lines, which the server does not use.
- **`native_ci::admit` and `ci-exec`.** `HostCapabilities.nested` is `Supported` only when the adapter is compiled
  in, the launcher lists `nest-scope` and the server lists every nested operation. A request with
  `nested_containers` is otherwise refused by field with the first missing piece. A job without it is unaffected.
  `backend::native_refusal_message` is what `confine_ci` answers a selected `fastenv` with: for `nested_containers` it
  runs `nested_decision` and names the missing piece (or says nested scopes are proven and the fixtures start through
  `run_with_services`). A native job is still not an argv, and nothing falls back to docker or the host.
- **Monorepo CI profile.** `monorepo_ci_profile` declares `testpg` (`postgres:16`) and `testmail`
  (`greenmail/standalone:2.1.3`) as loopback child scopes with no further delegation, under `monorepo_job_policy`.
  The test runs both through `run_with_services` over the wire. Green needs the job exit and an observed-empty
  teardown. A failing body and a fixture that is never ready are never green and leave no process.
- **Three-level hostile launch.** Three nested levels start real processes, each leaving a detached child outside its
  process group. The inventories nest (a level lists every descendant's process), the controller refuses a wider
  request, a fourth level, a deeper `nest_depth` and a root outside the grants before the provider is asked, and
  closing the first level ends the whole subtree with `/proc` agreeing.
- **Real SIGKILL of the supervisor.** The test re-runs its own binary as the supervisor, waits until the third level's
  held process exists on the server while its prepare is unanswered, and sends SIGKILL to the supervisor. The children
  are still alive afterwards. A fresh supervisor restarts from the journal, adopts nothing and ends every scope
  deepest first, and `/proc` shows no process left.
- **In-place narrowing.** `narrow` is refused by name with "not run: reinstall" when the launcher does not list
  `nest-narrow`, and a tightening then ends what it cannot narrow and keeps the old version. With `nest-narrow` listed
  and a server that serves `nest_narrow`, the fixture narrows in place and nothing is ended. A real spawner is not
  reached: ctl links no fastenv.

Defeat runs (`native_nest_wire_tests.rs`):
`defeat_run_a_wider_child_approved_by_the_controller_is_refused_by_the_server_spawner` (the controller approves
anything, the server's own check refuses by the same code and nothing runs) and
`defeat_run_acknowledging_an_empty_immediate_scope_is_rejected_by_the_subtree_inventory` (a hostile stop leaves a
descendant, the honest controller reports it, the broken one acknowledges an empty immediate scope and `/proc` shows
live processes). The earlier in-memory defeat runs stay.

Grant host: `grant_host_the_installed_launcher_lists_what_the_nested_adapter_needs` runs the installed `fastenv-ns` as
the invoking user under `FASTENV_HOST_GRANT=1` and asserts `nest-scope`. The installed launcher lists
`barrier map-user nest-scope`, so `pinned-root`, `relay` and `nest-narrow` print
`not run: grant_host_...: reinstall`. Without the variable the test records a skip by name.

Run record, 31 October 2026: kernel `6.8.0-146-generic`, installed launcher `/usr/local/libexec/fastenv/fastenv-ns`
listing `barrier map-user nest-scope`, ctl 0.18.0, head recorded in the feature's merge commit.

Not observed, so unsupported until a follow-on supplies it:

- real Postgres and mail (greenmail) child processes on a native server: this host has no Postgres server binary (the
  client tools only), no greenmail, and no version 1 server that serves the nested frames or issues a token. The
  stand-ins prove the lifecycle, not the services.
- the full monorepo CI profile through installed ctl on the native backend: a native job is still not an argv, and no
  version 1 server is installed
- the nested frames against a real fastenv server, and a three-level launch through real `fastenv-ns` spawners,
  namespaces and cgroups (the fastenv crate's own grant-host tests cover that side)
- in-place narrowing by a real spawner (the installed launcher lacks `nest-narrow`; the fixture narrows, no real
  spawner does)
- pinned-root, relay and nest-narrow grant cases: not run, reinstall

## System install: protected grant runner configuration and evidence qualification

Native release evidence requires a verified protected grant-capable runner configuration (`runtime-grant-runner-provisioning`). Discovering runner unreadiness late at default cutover would block the entire migration.

Evidence qualification uses `scripts/verify-runner-grant-profile.sh` to inventory:
1. **Approved protected flowd install:** Verifies the eight qualification checks (`separate_uid`, `service_groups`, `socket_dir_custody`, `socket_custody`, `config_custody`, `policy_custody`, `push_key_custody`, `worker_isolation`) under `/etc/flowd/config.yaml` and `/run/flowd`.
2. **Separate execution identity:** Verifies the invoking user uid is distinct from the `flowd` service uid, belongs to `flowd-clients`, and is removed from the `docker` group.
3. **FastEnv host grant:** Verifies `/usr/local/libexec/fastenv/fastenv-ns` (root:root, mode 0755, no suid/sgid), AppArmor userns restriction and profile, and executes the probe (`probe_ok`).
4. **Cgroup delegation:** Verifies cgroup v2 hierarchy and required controller delegation (`cpu`, `memory`, `io`, `pids`) to the user slice.
5. **Storage prerequisites:** Verifies authorized scratch storage (`$HOME/tmp` with mode 0700, never root-disk scratch) and at least 40 GB free disk headroom.
6. **Installed ctl build:** Verifies `forgectl`, `workctl`, and `flowd` exist on PATH under `~/.local/bin` from an approved promoted release.

**Canary and defeat runs:**
- Positive control: The host grant probe verifies launcher execution and kernel AppArmor profile status; receipt canary validates candidate OID, trunk OID, policy version, and install profile bindings.
- Defeat run: Presenting same-uid/developer receipt evidence to the protected canary produces rejection (`InstallProfileNotProtected`); candidate head mismatch produces `SourceMismatch`; wrong trunk produces `TrunkMismatch`; user-owned launcher produces `fastenv-ns ownership: EPERM`.
- Privilege boundary: The verification utility configures authorized user-level settings only. Absent privileged prerequisites return `BLOCKED` with exact operator setup instructions rather than attempting self-grant or running sudo.

### Protected runner path (optional)

Owner decision, 31 October 2026: protected proof is not required. Advisory evidence is enough to accept native
runtime features and the cutovers that wait on them. Nothing here blocks a merge, and no `workctl` or `flowd` run is
required. A record never calls advisory evidence protected, and a capability that was not observed stays
unsupported.

Without this path, release evidence is advisory: developer uid, fixture, local launcher, Docker or host tier. The
release gate (`conformance::release`, "Release-profile evidence gate, as implemented" in
`crates/fastenv/docs/service-seam.md`) accepts it at its true tier.

State, 31 October 2026. On the development host `bash scripts/verify-runner-grant-profile.sh` reports the user-level
prerequisites met (grant host probe passes with the root-installed `fastenv-ns`, cgroup v2 delegation, `$HOME/tmp`
scratch, more than 40 GB free, `forgectl`, `workctl` and `flowd` 0.16.0 on `PATH`). The protected flowd install, the
`flowd-clients` membership and the removal from `docker` are absent, so the receipt canary is rejected with
`InstallProfileNotProtected` and records from this host are advisory. The installed `fastenv-ns` predates the
launcher mount and relay merges.

To make records protected, an operator may add the following. It is optional and widens nothing beyond the existing
grant. As root, from a checkout of the exact promoted release (the script never runs sudo itself):

```sh
sudo scripts/install-flowd.sh --profile protected --reason "native release evidence protected runner"
sudo flowd bootstrap operator --config /etc/flowd/config.yaml --out /etc/flowd/bootstrap.token
sudo systemctl enable --now flowd
sudo usermod -aG flowd-clients <ci-user>
sudo gpasswd -d <ci-user> docker
```

The CI user, never root, then runs `bash scripts/verify-runner-grant-profile.sh --strict`, which must exit 0.
Operator-owned files: `/etc/flowd/config.yaml`, `/etc/flowd/bootstrap.token`, the `/run/flowd` socket directory and
`/usr/local/libexec/fastenv/fastenv-ns` (root:root, 0755, no setuid). Rebuilding `fastenv-ns` is a separate operator
step. A protected record also needs a Native provider that serves the foundation contract, which
`fastenv-seam-services` owns. Until both exist, no record is protected.

## What removing `nested_containers` costs ctl's own CI

`.forgectl.yaml` declares `capabilities: ['network', 'nested_containers']`.
The CI image runs an inner `dockerd` as root when granted
(`ci/docker-entrypoint.sh:68`), and keeps the command at root
(`ci/Dockerfile:32`, `FORGE_CI_KEEP_ROOT=1`). Removing it costs:

- 65 call sites gate a test on `docker_available()`, across 16 files
  (largest: `crates/ci/src/exec_tests.rs` 12, `crates/flowd/src/spawn.rs`
  11, `crates/flowd/src/server/tests.rs` 11,
  `crates/flowd/tests/network_egress_self_provisioning.rs` 5,
  `crates/ci/src/workflow_tests.rs` 5, `tests/ci_restore_ownership.rs` 4,
  `crates/flowd/src/reconcile.rs` 4). Without an inner daemon each one
  prints why and returns. They still pass, but they stop testing anything in
  CI. They run only on a host where the developer has docker.
- The 5 protected-install tests (`crates/flowd/tests/protected_install_container.rs`)
  need root to create system users and skip outside a root container
  (`:1-10`). They stop running in CI entirely.
- `nested_containers_grant_lets_an_arbitrary_step_image_self_bootstrap_its_own_engine`
  (`crates/ci/src/exec_tests.rs:1179`) tests a feature that is removed. It
  becomes a refusal test.
- `ci/docker-entrypoint.sh` and `ci/restore-ownership.sh` lose their reason to
  exist. `ci/Dockerfile` drops `dockerd`, `iptables` and
  `FORGE_CI_KEEP_ROOT`.

So ctl's CI verdict will cover less than it does today. Those tests need a
host-side lane, run by a developer who has docker, or a docker-backend
"service container" design. That is a separate feature, not this one.

## Migration of existing projects

- No `ci.sandbox` or `ci.require` key: the old path, unchanged. A project
  migrates by adding `sandbox: [docker]`.
- Adding the key with `nested_containers` still declared: refused at config
  load with the privilege message. Known users: this repo (`.forgectl.yaml`,
  moved by `ci-docker-test-lane`) and monorepo
  (`monorepo/.forgectl.yaml:34`). Both move DB tests to the plain Postgres
  path and drop the inner dockerd.
- `--privileged` in `ci.docker_args`: refused the same way.
- A declared CI image whose entrypoint expects root: it now starts as the workspace
  owner. An image that must write outside the bind mounts and `/tmp` fails
  on the read-only root. Fix by a `ci.cache` mount or a `--tmpfs` in
  `docker_args`.
- The node-side `capability_grants` entry for `nested_containers` in
  `~/.config/flowd/config.yaml` becomes dead. flowd warns once and ignores it.
- Old run records have no `sandbox` field and say nothing about the tier.

## Blueprint conflict, and the carve-out

Before blueprint `ffee0fc` (2026-10-13, "Clarify unprivileged tooling:
zero-admin dev, CI only in a declared backend"), the rules forbade this
design. `ffee0fc~1:rules/blueprints/arch.yaml:216` required "no membership
in the docker group", and `ffee0fc~1:rules/implementations/rs/env-rs.yaml:180`
said tooling never needs "docker group membership".

Proposed carve-out wording: "Tooling runs unprivileged. CI isolation is
provided by a declared backend, docker or fastenv, whose host-side privilege
an admin sets up once. That is the one allowed admin dependency, and it is
for CI only. Jobs run as an unprivileged uid inside the backend. Privileged
and nested containers are forbidden."

That wording has already landed. Blueprint main now says it in ARCH-P-006
(`rules/blueprints/arch.yaml:207-232`, the lines from "CI jobs never run as
root either" through "nested containers are forbidden") and in
IMPL-ENV-RS-015 (`rules/implementations/rs/env-rs.yaml:166-185`, "A CI job
declares its backend, docker or fastenv ... never requests a privileged or
nested container"). This design follows it. The remaining conflicts are in
this repo: `docs/technical/universal-isolation.md` "Nested containers"
(`:343`) and "Root inside a CI container" (`:730-746`) describe the opt-in
this feature removes. They are rewritten when the code lands.

## The CI image is pinned by digest

A declared project's CI image is refused unless pinned. It is not resolved
and recorded. The criterion says the image "is pinned", which is a property
of what the project commits. Resolving a tag at run time would let the
committed file keep naming an image that can move.
(`forge_core::ci_backend::refuse_unpinned_image`.)

- A registry image (`ci.image`, else `sandbox.image`) must be
  `name@sha256:<64 hex>`. A tag is refused at config load.
- A `dockerfile:<path>[:ctx]` spec is committed source, so the commit pins
  its bytes. Every `FROM` base it pulls must be pinned by digest. `scratch`
  and earlier build stages are exempt. `run_ci` checks this against the
  worktree. `ci-exec` checks it against the file at the run's commit. Both
  check before the image is built.

## While the refusal is opt-in

A project that declares neither key and still asks for privilege
(`nested_containers` in any capability list, or a privileged
`ci.docker_args` value) gets a warning on stderr at every config load. The
warning names ARCH-P-006 and states the rule as it stands: the refusal
applies only to a project that declares `ci.sandbox` or `ci.require`. It
names no feature or date as a future trigger, because such a name goes
stale the day that feature merges (`ci-sandbox-warning-trigger-current`).
ctl's own `.forgectl.yaml` warns until it declares `ci.sandbox` and drops
`nested_containers`.

## Decisions

Decided on 2026-10-14:

1. List semantics are strict. Later entries are never used unless
   `require` names them.
2. ctl's lost coverage is accepted. `ci-docker-test-lane` moves ctl's own
   CI and handles the docker-gated tests.
3. A read-only root plus a writable scratch tmpfs is the default.
4. "Pinned toolchain per run" became "CI image pinned by digest", built as
   a refusal (above).
5. The refusal is opt-in, and loud meanwhile. `ci-docker-test-lane` merged
   without making it unconditional, so it stays opt-in until a feature
   declares ctl's own CI.

Recorded on 2026-12-23, deduced for the forge prototype and not decided by the owner:

6. flowd has a prototype step runtime over the `fastenv` program, off by default
   (`daemon.md`, "The prototype step runtime over FastEnv"). It does not change this
   document's rule. `ci.sandbox` still selects `docker` or `fastenv`, and the native
   backend is still unselectable. The native backend's readiness needs a hard disk
   bound, which the development host cannot prove without an operator's mount option.

## Prefetch, then a network-less job

A declared project may add `ci.prefetch`: a networked, verified fetch into
its caches before the job, which then runs with `--network=none` and those
caches read-only. See `docs/technical/ci-prefetch.md`
(`flowd-ci-prefetch-step`).
