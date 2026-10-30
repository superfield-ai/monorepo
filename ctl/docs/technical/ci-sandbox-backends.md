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

### Protected runner path and operator setup

State, 30 October 2026. On the development host `bash scripts/verify-runner-grant-profile.sh` reports user-level
prerequisites met (grant host probe passes with the root-installed `fastenv-ns`, cgroup v2 delegation, `$HOME/tmp`
scratch, 492 GB free, `forgectl`/`workctl`/`flowd` 0.16.0 on `PATH`). The protected flowd install, the
`flowd-clients` membership and the removal from `docker` are missing, so the runner is BLOCKED and the protected
receipt canary is rejected with `InstallProfileNotProtected`. The host `fastenv-ns` was built before the launcher
mount and relay merges, so it also needs a rebuild and reinstall before a grant-host run counts for those features.

The evidence path, once the runner is admitted:

1. The release profile runs through `workctl` and `flowd` on the protected install and writes a receipt that binds
   the candidate head, the trunk base, the policy version and the install profile.
2. The Native foundation run is recorded as a `ReleaseRecord` and checked with `RELEASE_GATE.refusals`
   (`crates/fastenv/src/conformance/release.rs`, "Release-profile evidence gate" in
   `crates/fastenv/docs/service-seam.md`) against the exact head and base of the consumer cutover.
3. Merge readiness reads the receipt, not the record: a record the gate does not refuse is still only a candidate.

Not done: step 1. The loop is planner-only (`docs/engineering-strategy.md` section 4), so `workctl` and `flowd`
are not run here, and no Native provider serves the version 1 foundation contract yet. No protected release run
exists and none is claimed.

The operator runs, as root, from a checkout of the exact promoted release (the script never runs sudo itself):

```sh
sudo scripts/install-flowd.sh --profile protected --reason "native release evidence protected runner"
sudo flowd bootstrap operator --config /etc/flowd/config.yaml --out /etc/flowd/bootstrap.token
sudo systemctl enable --now flowd
sudo usermod -aG flowd-clients <ci-user>
sudo gpasswd -d <ci-user> docker
```

Then the CI user (never root) verifies with `bash scripts/verify-runner-grant-profile.sh --strict`, which must
exit 0. Files the operator owns: `/etc/flowd/config.yaml`, `/etc/flowd/bootstrap.token`, the `/run/flowd` socket
directory and `/usr/local/libexec/fastenv/fastenv-ns` (root:root, 0755, no setuid). A rebuilt `fastenv-ns` is a
separate operator step under the existing grant, with no new host privilege. No host privilege is widened here.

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

## Prefetch, then a network-less job

A declared project may add `ci.prefetch`: a networked, verified fetch into
its caches before the job, which then runs with `--network=none` and those
caches read-only. See `docs/technical/ci-prefetch.md`
(`flowd-ci-prefetch-step`).
