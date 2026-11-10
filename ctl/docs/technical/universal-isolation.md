# Universal isolation: one confinement policy for agents and CI

See the [Astra implementation status](../architecture-status.md) for the
remaining runtime and cancellation gaps. Isolation claims apply only after
the authority-selected image, mounts, uid, environment, network policy and
runtime identity are enforced by the installed flowd service.

**Status: adopted 2026-08-24, implemented by `ci-runs-unconfined`.** Decided
by the operator after a review found that the sandbox confines the agent that
writes code and nothing confines the command that judges it.
[`architecture.md`](../architecture.md) continues to describe what ships;
where the two differ, that document is the true one and this is the plan it
followed. One thing this document decided but does not itself make true on
any given repository: a project still has to *name an image*
(`sandbox.image`/`ci.image`) before `run-ci`/`ci-exec` will run at all — with
none configured they refuse by name rather than falling back to the host, so
adopting this document is necessary but not sufficient for a project's own
gate to run; see AGENTS.md's gate section for what that looks like on this
repository specifically.

## The decision

**A CI job runs in a container, the same way a GitHub Actions job does.** Not
"may", not "the operator may write `docker run` into their command string" —
which is what happens today and is the reason this document exists. Isolation
is the harness's job, because the harness is the thing that knows the job is
untrusted.

Concretely, and every clause here is load-bearing:

- **The image is the operator's choice**, named as a local image, a remote
  reference, or a `Dockerfile` the harness builds.
- **It defaults to the agent sandbox image**, because the overwhelmingly common
  case is a repository whose tests and whose agent need the same toolchain, and
  making the convenient path the confined one is how a policy survives contact
  with people in a hurry.
- **No ambient environment reaches it.** Not `PATH` inherited from the caller,
  not the operator's shell, not `FORGECTL_AGENT`. A variable the job needs is
  named explicitly, the way `workctl sandbox set --env` already names one.
- **No access to other binaries and no access to other files.** The container
  gets the source at the branch under evaluation and nothing else — not the
  plan store, not the host's `~/.local/state`, not a sibling worktree, not the
  code repo's other branches.
- **One policy, one implementation.** The confinement an agent gets and the
  confinement a CI job gets are the same mechanism with the same defaults and
  the same escape hatches. Two isolation systems means the weaker one is the
  real one.

## Where the requirement already exists

Containerised CI is load-bearing in an adopted design one layer out.
[`multimaster-forge.md`](multimaster-forge.md) § Execution, adopted 2026-08-22,
specifies `forgectl ci-exec` as "makes a worktree at the SHA, **runs the step in the
sandbox container**, writes JSONL, cleans up", keyed on `(sha, step, image)` —
with the image in the key because a CI result is only comparable across nodes
if the thing that produced it is named. A distributed plan that merges CI
records from several machines needs every one of them produced under stated,
identical conditions; a host run satisfies neither.

So this document does not introduce the requirement so much as make it uniform,
and give it one implementation instead of two.

## Why the gap was invisible

It was not a disagreement about what ought to happen. It was a component-shaped
blind spot: sandboxing is filed under workctl, CI under forgectl, and no page
asked the question that spans them — for each thing the system executes, what
confines it? That question now has a table in
[`architecture.md`](../architecture.md), and it is meant to be read as an
inventory rather than as prose. A new kind of spawned process is expected to add
a row; a row reading "not confined, and here is why that is acceptable" is a
good row, and a missing row is the failure this is guarding against.

## What it costs, stated up front

An honest adoption says what gets worse, because these are the reasons a
policy like this quietly stops being followed.

- **Cold builds.** A containerised `cargo test --workspace` with no cache is
  minutes where the host run is seconds. A cache mount is not optional
  ergonomics; it is what keeps the confined path the one people actually use.
- **Docker must be present.** A host without it cannot run a gate at all. The
  refusal has to name that plainly rather than falling back to the host, since
  a fallback that silently unconfines is worse than no policy: it makes the
  gate's meaning depend on the machine that ran it.
- **Nested containers are an explicit, narrow opt-in, not a default.**
  Mounting the host's `/var/run/docker.sock` into a confined container hands
  back everything the container took away, so nothing ever does that, opted
  in or not (see "Nested containers" below). A step or an agent sandbox that
  genuinely needs to run containers of its own asks for the underlying
  privilege instead, and that privilege necessarily relaxes some of this
  document's own hardening (`--cap-drop=ALL`, `no-new-privileges`, the
  non-root `--user` default) for that one container — the cost is real, and
  it is confined to whichever container asked for it.
- **`ci_command` stays opaque.** Confining the command does not mean parsing
  it. forgectl deliberately does not read the command's output for structure
  (`crates/ci/src/lib.rs`), and that stays true; this decision is about what
  the command can touch, not about what it says.

## What it buys, beyond the obvious

The security framing is the least interesting half. Three things follow that
matter to the loop working at all:

- **A gate verdict stops depending on the shell that ran it.** Today it does:
  a `sync-all` carrying `FORGECTL_AGENT` returns `ci=FAIL` on two workctl
  tests, and the identical command under `env -u` returns `ci=PASS` on the same
  commit. A gate whose answer depends on the caller's environment is not a
  gate. `tests-read-ambient-environment` fixes those two tests; this fixes the
  category.
- **A CI run stops being able to damage the host it reports on.** Observed, not
  hypothetical: a test sweep reached the developer's real
  `~/.local/state/forgectl/` and ran a non-dry-run `ci prune` against it, using
  a throwaway plan as the deletion ledger. It destroyed nothing only because
  the default retention window happened to be zero.
- **A green gate becomes portable evidence.** "It passed on my machine" and "it
  passed" converge, which is the property that makes a distributed plan's CI
  records worth merging across nodes at all.

Backend alternatives to docker (fastenv) are surveyed in `docs/technical/ci-isolation-backends.md`. The recommendation there is to hold.

## Boundaries this does not cross

- It does not confine the **plan store's own git plumbing**. Those are
  forgectl's own calls with arguments forgectl chose, run against a store the
  operator owns; they are not untrusted input. `crates/core/src/plan/git.rs`
  already clears the six inherited repository variables for a different and
  narrower reason, and that stays as it is.
- It does not make forgectl aware of an LLM. The isolation layer is shared, but
  shared *downward*: the mechanism lives where both callers can reach it rather
  than in workctl, which is above forgectl.
- It does not decide where test-execution evidence comes from. That is
  `ci-zero-tests-blocks-merge`, adopted separately. The two together decide what
  a green gate asserts: this one what the command may touch, that one what its
  output has to prove.

## Per-step capability grants

**Status: adopted 2026-09, implemented by `flow-ci-container-capabilities`.**
"One policy" does not mean "one policy for every step forever." A step that
genuinely needs more than the default confined sandbox — a package-fetch step
needing network, most concretely — used to force a choice between weakening
confinement for the whole run and hand-editing `docker_args` around it. This
section is the third option, and it is deliberately narrow: it changes *what
one step's container is confined by*, never the deny-by-default policy
itself.

**The trust boundary, stated once.** A `FlowStep` (`workctl`) or a `CiStep`
(`ci.workflow`) may carry `capabilities: [network]` — but both are committed,
untrusted-author content in a shared repository, the same class of input this
whole document exists to confine. So a declaration is only ever a *request*.
It changes what a container actually gets only when this node's own operator
has separately allow-listed it, in `capability_grants:` under
`~/.config/forgectl/config.yaml` — a file this node's own operator controls,
never a project's `.forgectl.yaml` and never an environment variable. Both of
those alternatives were considered and rejected on purpose:

- **Not `.forgectl.yaml`.** That file is exactly the untrusted input a
  capability request comes from; letting it also grant itself the request
  would defeat the boundary in one step. `crate::config`'s two-layer split —
  `PROJECT_SECTIONS` vs. `GLOBAL_SECTIONS`, the same split that already keeps
  `SandboxConfig`'s docker arguments out of committed config — is what
  refuses a project file that tries to set `capability_grants:`, by name, at
  parse time.
- **Not an environment variable.** forgectl once gated its *own*
  subcommands with one, and it was a known weak spot precisely because it
  was read from the calling process's own environment — trivially
  self-settable by whatever was doing the calling. It was removed on
  4 November 2026 for exactly that reason.
  A grant that decides what a *confined, untrusted* step's container gets
  must not be reachable the same way; a config key an operator writes to a
  file on disk is.

A request with no matching grant fails the step with a clear, actionable
reason — naming the capability, the step, and the exact `capability_grants:`
stanza that would grant it — before anything is spawned. There is no silent
fallback to confined-as-usual (a `run:` step's declared-but-ungranted request
is a fatal, spelled-out refusal, not a container that quietly keeps running
without it) and no silent escalation (an unrecognized capability name is
refused at config-parse time, for the same reason an unrecognized top-level
key is: a name nobody reads is a setting that silently does nothing).

**One implementation, both callers.** `forge_core::container_capability::resolve`
is the only function that turns a request plus a grant list into a decision,
and `forge_ci::exec::RunExecutor::run_full_env_with_grants` is the only place
that decision is applied to a step's `SandboxConfig` — the same shared
executor `forgectl ci-exec` and `workctl`'s flow engine already both funnel
every `run:` step through (see that module's own doc comment, "one place a
run step is executed"). `network`, granted, moves the container from
`--network=none` to `--network=bridge` — the same vocabulary
`workctl sandbox set --network bridge` already uses for the agent sandbox.

**Only `network` is wired up today.** The mechanism — a closed, named
vocabulary of capabilities, a request on the step, a node-local grant, one
resolver — is built to extend to a docker-args, image-override, or
resource-limit capability later without redesign, but this feature lands
exactly one, fully wired: declaration, grant, enforcement, and a real
confined-vs-granted proof (`crates/ci/src/exec.rs`'s
`a_declared_capability_with_no_grant_is_refused_and_the_network_stays_confined`
and `a_declared_capability_with_a_matching_grant_reaches_the_network` — both
run against real Docker, against the actual host `index.crates.io`, the
same one `cargo fetch --locked` needs to resolve). Both tests build their
`FlowStep` by hand, though — a step *declaring* `capabilities:`, the shape
`ci.workflow` and `workctl` flows use. Neither test, nor anything else in
`flow-ci-container-capabilities`, ever ran this repository's own
`.forgectl.yaml` `ci.command` string through this machinery: `ci.command`
desugars to a step with `capabilities: Vec::new()` hardcoded
(`forge_ci::exec::ci_command_step`, before `ci-command-network-grant`), so a
grant configured for it had nothing to attach to. See "`ci.command` capability
grants" below for the feature that actually closed that gap.

**Introspection.** `workctl flow show <id>` lists, per step, every declared
capability and whether this node's `capability_grants:` cover it —
`forge_core::container_capability::describe`/`describe_lines` is what
computes that, so an operator can audit a flow's capability requests without
reading its YAML or writing the request out by hand. `ci.workflow` has no
introspection surface yet — it has no execution surface at all yet, either
(`CiSection::workflow`'s own doc comment); this feature declares the field
and enforces it the moment something runs a `CiStep`-derived step (which
`forgectl ci-exec` already does, converting a parsed step definition into
exactly the shared `FlowStep`/`RunExecutor` path above), but a `ci.workflow`
describe command is left to whichever feature adds `ci.workflow` execution
itself.

## `ci.command` capability grants

**Status: adopted 2026-09, implemented by `ci-command-network-grant`.**
Almost every real project — including this one — configures CI as the plain
`ci.command` string, not `ci.workflow`'s named steps: `.forgectl.yaml` here
sets `ci.command: 'cargo fetch --locked && cargo test --workspace && \
ci/write-test-report.sh'` and nothing under `ci.workflow` at all. The section
above's capability grants had no way to reach that step: `ci.command`
desugars into one synthetic `FlowStep` (`forge_ci::exec::ci_command_step`),
and that step's `capabilities` was hardcoded to an empty list, so no
`capability_grants:` entry — however configured — could ever grant it
anything. `run-ci`/`sync-all`, this repository's own merge gate, kept failing
to resolve `index.crates.io` inside the confined container even after an
operator granted `network`, because the grant simply never reached the step
that needed it.

**The fix is one more field on the same request/grant shape.**
`ci.capabilities` (`CiSection::capabilities`, alongside `ci.command` in
`.forgectl.yaml`) is the `ci.command` step's own `capabilities:` — read by
`ci_command_step`/`ci_command_flow` and threaded into the desugared
`FlowStep` instead of the old hardcoded empty list. From there it is exactly
the request the section above already describes: still only ever a request,
still checked against the same node-local `capability_grants:` in
`~/.config/forgectl/config.yaml`, still resolved by the same
`forge_core::container_capability::resolve`, and still enforced by the same
`forge_ci::exec::RunExecutor::run_full_env_with_grants` — reached this time
through `forge_ci::run_ci_script_in_with_grants`, the `ci.command` counterpart
`crates/workflow::run_ci` (`run-ci`/`sync-all`) calls instead of the
grant-blind `run_ci_script_in`/`run_ci_script` every other caller (mostly
tests) still uses unchanged. No new refusal shape, no new grant syntax — an
operator writes exactly the `capability_grants:` stanza the mechanism already
documents, and it now reaches a plain `ci.command` the same way it already
reached a `ci.workflow` step.

```yaml
# .forgectl.yaml (committed, project layer)
ci:
  command: 'cargo fetch --locked && cargo test --workspace && ci/write-test-report.sh'
  capabilities: ['network']
```

```yaml
# ~/.config/forgectl/config.yaml (node-local, operator layer — every node
# that runs this project's CI gate needs this)
capability_grants:
  - capability: network
    step: ci
```

`step: ci` scopes the grant to the desugared `ci.command` step specifically
(`forge_ci::exec::CI_COMMAND_STEP_ID`); dropping the `step:` line, or leaving
it empty, grants `network` to every step on this node instead, `ci.command`
included. Without `ci.capabilities: [network]` set at all, or without a
matching grant, `ci.command` runs exactly as confined as it always has — no
silent behaviour change for a project or an operator that has not opted in;
declaring the capability with no matching grant refuses the run outright,
naming the fix, the same all-or-nothing rule the section above already
describes.

**Proof.** `crates/workflow/src/tests/sync.rs`'s
`a_network_grant_reaches_the_desugared_ci_command_and_ungranted_still_fails_confined`
is real Docker, real network, and — unlike the tests named above — the actual
`forge_workflow::run_ci` function `run-ci`/`sync-all` call, not a hand-built
`FlowStep`: a probe command against `index.crates.io` refuses when declared
but ungranted, fails on DNS exactly as before when not declared at all, and
succeeds once a matching `network` grant is configured. This feature's own
verification additionally ran the literal `cargo fetch --locked` prefix of
this repository's own `ci.command` against a real clone of this repository's
own `Cargo.lock`, through this same `run_ci` path: ungranted, it failed with
`Could not resolve host: index.crates.io` — the exact error this repository's
gate has been hitting; granted, `cargo` updated the crates.io index and
downloaded the workspace's dependencies.

## Network egress scoping

**Status: adopted 2026-09, implemented by `flowd-network-egress`.** The two
sections above close the *reachability* gap: a step's `capabilities:
[network]` (or a desugared `ci.command`'s `ci.capabilities: [network]`) now
reaches a resolver no matter which of the two request shapes it started
from. Left unfixed by either one: what the grant on the other end of that
request actually means. `capability_grants: [{capability: network}]`,
granted, used to flip the container straight onto docker's own `bridge` —
full outbound NAT to the open internet, not "the one host `cargo fetch`
needed." That is the same all-or-nothing shape this document's own
[Per-step capability grants](#per-step-capability-grants) section already
calls out as a request/grant boundary worth having, just not yet applied to
*what* the network grant reaches.

`flowd-network-egress` is not a third way to request the capability — a
step's `capabilities: [network]` request is unchanged by it, and so is
`ci.capabilities: [network]`. What changes is enforcement: a `network`
grant now additionally requires an operator-configured `NetworkGrant`
(step, proxy, and a documentary destination allowlist), and once both
match, the container is placed on an operator-provisioned egress-only
docker network reaching a forward proxy, not `bridge`. This enforcement
mechanism also moved, in the same window, from this crate's own
`forge_core::container_capability::resolve` (what the sections above
describe and what `flowd-switch-run-executor` superseded) into `flowd`
itself (`crates/flowd/src/capability.rs`, `crates/flowd/src/network.rs`) —
see [`daemon.md`](daemon.md) §5.1/§6.3 for the current, canonical
mechanism and config shape; this document's own text above describes the
design generation that has since been ported there, not a second live
implementation.

**Relationship to `ci-command-network-grant`, restated for this document's
own status-tracking convention:** that feature (this document's own
"`ci.command` capability grants" section above) is what lets a desugared
`ci.command` step carry a `network` request at all. `flowd-network-egress`
does not revisit that — it changes what granting `network` *means* once any
step, `ci.command`-desugared or not, reaches a resolver that grants it.
This repository's own `.forgectl.yaml` `ci.capabilities: [network]` grant
(the one `ci-command-network-grant`'s own proof exercised against a real
`index.crates.io` fetch) needs a matching `network_grants` entry — naming a
real, operator-provisioned egress network and proxy — once this repository
upgrades past `flowd-network-egress`, or its own CI gate starts refusing on
the next run; provisioning that real infrastructure is a deliberate,
separate operator action, not something either feature does on its own
(see `daemon.md`'s own upgrade note beside `network_grants`).

## Nested containers

> **Since 22 October 2026** ctl's `ci/Dockerfile`, `ci/docker-entrypoint.sh`,
> `ci/restore-ownership.sh` and `ci/images.tsv` are gone: ctl's CI folded into the
> monorepo's (`ctl-import-ci-lane`). The monorepo's root `ci/` holds its own image
> and entrypoint, its jobs run unprivileged through the docker_api proxy, and the
> nested-container lane below is retired. The paths in this section name ctl's former
> files, kept as the design record.

**Status: adopted 2026-09, implemented by `sandbox-docker-in-docker`.**
`crates/sandbox/src/lib.rs` used to record "Docker-in-Docker is not
supported" as a deliberate non-goal: a `ci_command` that itself started
containers had no supported path, because the only mechanism anyone reached
for was mounting `/var/run/docker.sock` — which hands back everything
confinement took away. That blocked a real, recurring need: a step or an
agent that has to prove something about a container it spawns (a platform's
own "run a build, then run and query a service container" flow — the same
shape GitHub Actions' own docker-in-docker/services model covers) had nothing
to opt into.

**The guarantee never moved; a new opt-in sits beside it.**
`forge_core::SandboxConfig::nested_containers` (serde default `false`) grants
a confined container the underlying kernel privilege a nested container
engine needs to run containers of its own — its own isolated, ephemeral
namespace/cgroup capability. It never grants, mounts, or proxies the host's
`/var/run/docker.sock`, and never makes the host daemon reachable from inside
the container: that is unconditional, identical whether the field is `false`
or `true`, because it comes entirely from what `forge_sandbox` never wires
up. Setting it relaxes exactly three of this document's own hardening
defaults, and only for the one container that opted in:
`--cap-drop=ALL` becomes `--privileged`, `--security-opt=no-new-privileges`
is not applied, and the container is not forced onto the mounted directory's
owning `--user`. `docker_argv_with_lifecycle` also forwards
`FORGE_NESTED_CONTAINERS=1` — a literal value, not a forwarded name — so an
image can tell it has the grant; `sandbox_summary` (`workctl sandbox show`,
`run-ci`'s own banner) always names the grant when present, so it is never
silently different from what an operator reads.

**The split, by caller — this is the one thing to get right.** The same
field serves three callers, but only one of them gets Docker-specific help:

- **`forge_workflow::run_ci`'s own trusted test-suite container**
  (`ci/Dockerfile`, `ci/docker-entrypoint.sh`) is this project's own CI, and
  the operator has chosen Docker as this project's own process-isolation
  tool. For this caller alone, `ci/docker-entrypoint.sh` concretely
  bootstraps and manages a real inner `dockerd` on top of the grant: its own
  storage under `/var/lib/forge-dind`, a readiness wait, `DOCKER_HOST`
  pointed at it before the CI command runs. This is committed image content,
  not `forge_sandbox` code — `forge_sandbox` itself never starts anything.
  That image declares `VOLUME /var/lib/forge-dind`, and docker's answer to a
  declared volume nobody mounts over is a fresh anonymous volume per
  container. Two rules hold that in check
  (`ci-volumes-disposed-and-deduped`, `forge_sandbox::volumes`): every
  `VOLUME` an image declares that no `cache:` entry or operator flag covers
  gets an ephemeral per-run mount under the state root, so no anonymous
  volume is created — a step's own `cache:` entry at the path wins, which is
  how a project keeps inner images across runs — and every container removal
  is `docker rm -f -v`, so a volume created anyway goes with its container.
  Reconcile also sweeps volumes that are dangling *and* labeled
  `com.docker.volume.anonymous` by docker; a named volume is never a
  candidate. Measured on 2026-10-12: `rm -f` alone leaves the volume behind,
  and 12,800 of them had accumulated on one node.
  It is reached the same way "`ci.command` capability grants" above already
  describes: `.forgectl.yaml`'s `ci.capabilities` would request
  `nested_containers` alongside `network`, a node-local
  `capability_grants:` entry would grant it, and
  `crates/ci/src/exec.rs::apply_granted_capabilities` sets the field on the
  same `SandboxConfig` `ci/Dockerfile` runs in — **this project's own
  `.forgectl.yaml` requests it**, for the same reason: see "Resolved
  limitation" below for the doubly-nested resource-limit failure this used
  to hit, and its fix.
- **`forge_ci`'s per-repo `ci-exec`/`ci-worker` steps, and workctl's agent
  execution sandbox** both run arbitrary, user-supplied images. For these,
  `nested_containers` is a generic capability grant only — `forge_sandbox`
  never assumes Docker specifically and never manages an inner daemon's
  lifecycle on the caller's behalf. The image is entirely responsible for
  including or self-bootstrapping whichever container tool it wants (Docker,
  Podman, or anything else) and for running/managing that tool's own daemon
  or engine itself, inside its own entrypoint. A `ci.workflow`/`FlowStep`
  step requests it the same way it requests `network` (`capabilities:
  [nested_containers]`, resolved against the same node-local
  `capability_grants:`); the agent sandbox has no untrusted-author step to
  distrust, so `workctl sandbox set --nested-containers` sets the field
  directly, the operator's own local choice, the same way
  `workctl sandbox set --network bridge` already works.

**Proof.** `crates/sandbox/src/lib.rs`'s
`nested_containers_defaults_to_false_and_changes_nothing` and
`nested_containers_grants_privilege_and_relaxes_only_those_three_defaults`
are the argv-level defeat/opt-in pair. `crates/ci/src/exec_tests.rs`'s
`nested_containers_grant_lets_an_arbitrary_step_image_self_bootstrap_its_own_engine`
is the real-Docker, end-to-end proof for the generic-grant callers: a scratch
Alpine image that installs Docker and starts its own inner `dockerd`
unconditionally, in its own entrypoint, without reading anything
forgectl-specific — proving the grant alone is sufficient — actually runs
`docker run hello-world` against its own nested daemon when granted, and is
refused before anything spawns when it is not. Manual verification against
`ci/Dockerfile`+`ci/docker-entrypoint.sh` (the `run_ci`-specific path) ran a
real `docker run --rm --privileged -e FORGE_NESTED_CONTAINERS=1` container
built from that Dockerfile and confirmed, against real Docker: a nested
`hello-world` run succeeds; the host's `/var/run/docker.sock` is absent
inside the container and a container started on the actual host is invisible
to the inner daemon's own `docker ps`; two such confined containers started
concurrently each spawn a container with the same name and port with no
conflict (separate inner daemons, not a shared one); a marker written into a
nested container's storage does not survive the outer `--rm` container being
replaced by a fresh one (ephemeral, not persisted); a nested service
container is reachable from the confined step's own primary process over the
inner network and is gone once the step tears it down (the GitHub-Actions
`services:` shape); and, without the grant (the default), `docker` refuses
inside the container exactly as it always has. All of the above was run as a
single, unlimited (no `--cpus`/`--memory`) nested spawn — see "Resolved
limitation" below for what a resource-limited *second* level of nesting
needed, and needs no longer.

**Resolved limitation (`sandbox-nested-cgroup-limitation`): a
resource-limited container spawned from inside an already-nested container
used to fail on this host's kernel/cgroup setup.** `docker_argv` applies
`--cpus`/`--memory` (cgroup v2's "domain" controllers) to every confined
spawn by default. Nesting a *third* level — a `nested_containers`-granted
container whose own inner daemon spawns a resource-limited container, which
is exactly what this repo's own `ci-exec`/agent-sandbox confinement tests do
when run through `run-ci`'s own `nested_containers`-granted image — used to
hit `cannot enter cgroupv2 "/sys/fs/cgroup/docker" with domain controllers --
it is in an invalid state`/`in threaded mode` from `runc`, reproducibly, on
this host. Isolated to exactly two flags: adding `--cpus` or `--memory` to a
doubly-nested spawn reproduced it; `--pids-limit` and `--cap-drop=ALL` did
not.

**Root cause.** A `nested_containers`-granted container's own root cgroup
(`/sys/fs/cgroup` as seen from inside it, the delegation boundary the host's
dockerd hands it) arrives with an *empty* `cgroup.subtree_control` — no
controller pushed down to children — while every process the outer `docker
run --privileged` starts (this entrypoint, and everything it forks,
including the inner `dockerd` itself) sits directly in that root cgroup as a
member process. Cgroup v2's "no internal process constraint" then blocks the
inner `dockerd` from enabling a *domain* controller (`cpu`, `memory`) for its
own children: the leaf cgroup it creates for a doubly-nested `--cpus`/
`--memory` container lands in an invalid domain/threaded state. `pids` and
the capability drop never touched a domain controller, so they were
unaffected — consistent with what was already isolated. A single level of
nesting never hit this because the *outer* container's own `--cpus`/
`--memory` ceiling is applied by the *host's* dockerd, which delegates
cleanly; it is only the container's own internal root, as seen by anything
running inside it, that starts undelegated. `--exec-opt
native.cgroupdriver=cgroupfs` on the inner `dockerd` made no difference
because cgroupfs was already dockerd's default in this image (no systemd
inside the container to detect) — the missing piece was never the cgroup
driver, it was delegation into the container's own root.

**Fix.** `ci/docker-entrypoint.sh` now runs the identical delegation step
upstream `docker:*-dind` images ship in their own entrypoint, before
starting the inner `dockerd`, and only when `nested_containers` was granted:
move every process already in the root cgroup into a child `init` cgroup
(clearing the "member processes" blocker), then write every controller
listed in `cgroup.controllers` into `cgroup.subtree_control` (delegating
`cpu`/`memory`/`pids`/etc. down to whatever the inner `dockerd` creates
under root, e.g. its own `/docker` parent). Verified directly on this host:
a doubly-nested `docker run --cpus=2 --memory=4g --memory-swap=4g
--pids-limit=512 --cap-drop=ALL` — the exact flag shape `docker_argv`
produces — now succeeds as the very first spawn inside a freshly started
`nested_containers` container, repeatably. This project's own
`.forgectl.yaml` requests `nested_containers` again as of this fix.
Single-level nesting (a confined container spawning containers of its own,
resource-limited or not) is unaffected — only a *third* level with resource
limits on the innermost spawn is.

## Per-step build caches

### Disposable storage ownership and reclamation

Disposable volume covers and ephemeral cache mounts use the managed CI
storage root (`FORGE_CI_STORAGE_ROOT`, then `$XDG_STATE_HOME/forgectl/ci-storage`)
and carry a `.forge-storage-record.json` ownership record. Persistent mounts
remain content keyed and partitioned by checkout, project, and trust profile;
their writable state is never shared between concurrent runs. The record is
kept when deletion fails, including the path and retry count, so flowd startup
reconciliation can retry it and inventory can report the bytes. Reclamation
only considers records whose owner token is no longer live and never follows
symlinks or removes unmarked legacy data. Operators can inspect records with
`forge_core::cache::storage_inventory` and retry recognized stale trees with
`reclaim_storage`; unknown `$TMPDIR/forge-ci-volumes` contents are reported
and preserved.

**Status: adopted 2026-09, implemented by `ci-build-cache-capability`.** The
network capability above answers "how does a step reach the network at all,"
but the actual gate this repository has been failing on —
`cargo fetch --locked` inside a `--network=none` container — has a cheaper
answer than granting network to every run: don't fetch every run. Baking the
fetch into the CI image was tried first (`ci-image-primes-cargo-cache`,
wontfix'd) and failed for a structural reason, not an incidental one: a
`docker build` step run after `COPY . .` is invalidated by that same `COPY`
on every commit, so a `RUN cargo fetch --locked` placed after it re-fetches,
over the network, on every single build — which is either not cached at all,
or (the state the wontfix left `ci/Dockerfile` in) quietly never actually
runs. Nothing about confinement was wrong; the cache just lived in the wrong
place; a container's own filesystem is exactly as ephemeral as the container.

### Research: three prior-art models, and which one fits

- **GitHub Actions' `actions/cache`.** A key, one or more paths, and an
  explicit restore-then-run-then-upload lifecycle against a remote blob
  store — necessary on Actions because a hosted runner is a fresh VM with no
  disk continuity between runs, so "persist across runs" can only mean
  "persist somewhere off the runner." That precondition does not hold here:
  `forgectl`'s CI containers are ephemeral, but the *node* that starts them
  is not — the same host disk is there on the next run. A remote store would
  be solving a problem this architecture does not have, at the cost of the
  one thing every other mechanism in `docs/architecture.md`'s confinement
  table protects: a network egress path out of a container that is supposed
  to have none.
- **sccache.** A compiler-wrapper that intercepts individual compilation
  units and caches their objects, locally or against a remote store of its
  own. It solves a real problem (finer-grained reuse than a whole-directory
  cache), but it is a second cache mechanism with its own protocol, and nothing
  about the confined-container problem needs that granularity: what is
  missing is any persistence at all, not the sub-command-level reuse sccache
  adds on top of persistence that already exists. Out of scope for the same
  reason a docker-args escape hatch was already the documented answer for an
  operator who wants exactly this (`CiSection::docker_args`'s own doc
  comment, predating this feature: "this is the escape hatch a cache mount
  needs").
- **BuildKit's `--mount=type=cache`.** A named, host-persisted directory
  bind-mounted into a build step for its duration and left exactly as the
  step's own writes leave it — no restore/upload round trip, because the
  "store" is already local disk BuildKit's daemon has full-time access to.
  This is the shape that actually matches `forge-sandbox`: `docker_argv`
  already bind-mounts the one thing a confined container needs (the
  worktree) straight off host disk, at a path the harness computes; a cache
  mount is the same mechanism, one more bind mount, computed the same way.

**Decision: BuildKit's model, implemented as more of what `forge-sandbox`
already does.** A cache is a host directory this node's own `ci-exec`/
`ci-worker`/`run-ci` maintains under its own state dir (`<node_root>/cache`,
alongside the `logs`/`slots` directories `forge_ci::log::node_root` already
names), bind-mounted read-write into the step's container at a path the step
declares. Nothing fetches or pushes anything: the mount *is* the persistence,
so "restored before the step runs" and "saved after it runs" are the same
fact — the container's own writes — rather than two operations that could
disagree. No new network path exists anywhere in this design; the phrase
"populate the cache" always means "an earlier confined container's bind
mount had this directory, and wrote to it," never a fetch this mechanism
performs on the step's behalf.

### The mechanism

`crate::cache::CacheMount` (`crates/core/src/cache.rs`) is the declaration:
a `name` (disambiguates two caches on one step), an optional `key` template,
and the container-side `paths` to persist. It is a field on `FlowStep`
(`crates/core/src/types.rs`, `../crates/flow/src/types.rs`) and on `CiStep`/
`CiSection` (`crates/core/src/config.rs`, as `cache:`/`ci.cache`) — the same
two surfaces `capabilities:`/`ci.capabilities` already reach, following
`ci-command-network-grant`'s own lesson that a mechanism which only reaches
`ci.workflow` and not the plain `ci.command` almost every real project
(including this one) actually configures has not really reached CI at all.

`key` resolution (`cache::resolve_key`) recognises exactly two expressions,
deliberately — a narrow scope cut in the same spirit as
`flow-ci-container-capabilities` landing one fully wired capability rather
than three half-wired ones, not a general expression evaluator or a glob
engine. `${{ hashFiles('path', …) }}` keys a cache on `Cargo.lock`'s content.
`${{ checkout }}` (`ci-stable-workspace-path`) keys it on the checkout's own
canonical host path: since every confined working directory is mounted at
the same container path (`forge_sandbox::STABLE_WORKDIR`), a build cache
shared between two checkouts lets cargo's mtime-based freshness take an
artifact one checkout built for a source file another checkout has not
changed — which is how a CI run once compiled a new test against a library
built from the other checkout. This repository's `target` cache carries that
token, so two simultaneously live checkouts never share a build directory;
the first run of a new worktree pays a cold build for it, and a throwaway
worktree (`ci-exec`'s) pays one every run.
A `key` with no `hashFiles()` token at all is not an error; leaving `key`
unset entirely gives a mount BuildKit's own unconditional "one persistent
directory, no invalidation" behaviour, so both prior-art shapes — an
`actions/cache`-style keyed cache and a `--mount=type=cache`-style bare one —
are the same field with or without one optional token.

`cache::prepare_mounts`, called from the one place `flow-ci-container-capabilities`
already established as "where a step's declared request becomes something
its container gets" (`forge_ci::exec::RunExecutor::run_full_env_with_grants`),
turns a step's `cache:` into `-v <host-dir>:<container-path>` entries appended
to that step's own `SandboxConfig.docker_args` — the same escape hatch that
doc comment already named, now populated by the harness instead of by hand.
The host-side directory is entirely computed by `cache::host_dir` from the
node's cache root, the step id, the mount's `name`, and the *resolved* key —
never from anything else the step declares. That is criterion 3's mechanism,
stated precisely: a step can choose where in its own container the data
lands, and it can influence which host directory that is (by changing its
`key`), but it can never choose the host path itself, so a cache declaration
grants nothing beyond what a bind mount of a harness-owned, empty-by-default
directory always grants — no more reach into the host than the worktree bind
mount every confined step already gets.

### One path for every checkout

Added 2026-10-09 (`ci-target-cache-path-dependent-binaries`). A shared target
cache is only valid when every run that fills it compiled against the same
paths: cargo does not rebuild a test binary when only the workspace path
changed, and a binary that baked `env!("CARGO_MANIFEST_DIR")` into its code
then fails inside another checkout's container with "No such file or
directory" for a path that exists only on the host. So the confined working
directory is always mounted at `/workspace` (`forge_sandbox::STABLE_WORKDIR`),
for a feature worktree and for the trunk checkout alike, and host-path values
the caller hands the container through `env` are translated to that view
(`forge_sandbox::translate_env`). Nothing is mounted at its host path, so no
run can share the cache under a different path — with one read-only
exception: a linked worktree's repository common git directory is mounted
read-only at the host path its gitfile names, so git works inside the step
(`ci-worktree-git-unusable-in-container`, `forge_sandbox::git_common_dir_mounts`).

### A key miss is cold, not a refusal

`prepare_mounts` never returns an `Err`. A resolved key that has never been
seen names a host directory that does not exist yet; `std::fs::create_dir_all`
makes it, empty, and the step's container mounts an empty directory — cold,
exactly as a first run would be, never a stale one, because a *different*
key is structurally a *different* directory rather than an overwrite of the
old one. A host directory that cannot be created at all (a read-only cache
root, a full disk) is not fatal either: that one mount is skipped and a
warning is appended to the step's own stderr, the same non-fatal pattern
`run_confined`'s retained-container cleanup failure already uses — the step
still runs, exactly as though its cache were cold, because nothing about a
caching problem is allowed to be the reason a CI step fails. Proven at both
the unit level (`crates/core/src/cache.rs`'s own tests) and end to end,
through real Docker, in `crates/ci/src/exec_tests.rs`'s
`changing_the_cache_key_is_a_cold_miss_not_stale_reuse_and_the_old_key_survives`.

### Relationship to `flow-ci-container-capabilities`: a separate mechanism, not one more capability

**Decided: cache access is not a `ContainerCapability`, and does not go
through `container_capability::resolve` or an operator's `capability_grants`
at all.** Two reasons, one architectural and one that turned out to be load-
bearing for criterion 5 specifically:

- **The capability model exists for a different kind of crossing.** Every
  member of `ContainerCapability` (today, just `network`) is something that
  hands a step reach *outside* what the harness would otherwise confine it
  to — the network, and (per that module's own doc comment) a future
  `docker_args`/image/resource-limit escalation. A cache mount crosses
  nothing: the host directory it bind-mounts is one this node's own harness
  created, is scoped to be unreachable by any other step/name/key
  combination, and starts empty. It is the same *kind* of grant the worktree
  bind mount already is — the harness handing a confined container a
  resource it manages — not a widening of the container's reach into
  anything the operator would need to separately authorize the way network
  egress or an image override needs authorizing.
- **The two models' failure semantics are actually incompatible, not just
  differently flavoured.** `container_capability::resolve` is deliberately
  all-or-nothing-and-loud: an ungranted request refuses the step outright,
  named, before anything spawns — because a silent fallback to
  confined-as-usual is exactly the failure mode that model exists to rule
  out (see "Per-step capability grants" above). Criterion 5 asks for the
  opposite of that for a cache: a miss must degrade to a clean cold run, not
  fail the step. Bolting cache onto the capability model would force a
  choice between the two mechanisms actively contradicting themselves,
  either by giving cache a refusal a whole different acceptance criterion
  forbids, or by giving a capability request a silent no-op the *other*
  criterion (`flow-ci-container-capabilities`'s own "no silent fallback")
  forbids. Keeping them separate is what lets each mechanism keep its own,
  correct failure rule.

One consequence of this is worth stating rather than discovering later:
because a cache mount needs no operator grant, `cache:` is available to any
project the moment it upgrades — there is no `capability_grants:`-shaped
opt-in gate on it the way `network` has one. That is a deliberate reading of
the trust boundary above, not an oversight: nothing a cache declaration can
do reaches further than the harness-owned, per-step-scoped directory it was
always going to bind-mount, so there is nothing here for a node operator to
withhold. What *is* worth an operator's attention, and is recorded here
rather than left implicit, is the property this design does not claim: a
cache directory is not thrown away between runs the way a worktree is, so
(unlike the network capability's already-solved cross-run persistence
problem) a compromised dependency could in principle plant something in a
cache directory for a later run of the same step to pick up. Nothing in this
feature defends against that specifically — it is the same "not a security
boundary against a determined co-resident agent" caveat
`capability-grant-redesign`'s own handoff already states for a different
mechanism, restated here because it applies for the same underlying reason:
this system's confinement is about what a step can reach outward, not about
treating one run's own untrusted output as trusted input to the next.

### Proof

`crates/ci/src/exec_tests.rs`'s
`a_confined_step_reads_what_an_earlier_networked_run_of_it_cached` is the
literal acceptance-criterion-1 scenario, against real Docker: a step granted
`network` fetches a real file from `index.crates.io` into a declared cache
path, and a *second*, fully confined run of the same step id — no
capabilities declared, `--network=none` — reads that file back and succeeds.
Delete the mount logic and this fails exactly the way this repository's own
`cargo fetch --locked` gate has been failing: an empty, freshly-mounted
`/cache` inside a container with no route to repopulate it. The same file's
`changing_the_cache_key_is_a_cold_miss_not_stale_reuse_and_the_old_key_survives`
covers test-plan item 2, and `a_declared_cache_with_no_container_at_all_still_runs_the_step`
is the negative proof for the "separate mechanism" decision above — the one
case that refuses under `capabilities:` (`a_declared_capability_with_no_container_at_all_is_refused`)
does not refuse under `cache:`. `crates/workflow/src/tests/sync.rs`'s
`ci_cache_reaches_the_desugared_ci_command_and_survives_a_confined_run` is
the same populate/read-back proof again, but through `forge_workflow::run_ci`
itself — the actual function `forgectl run-ci`/`sync-all` call — rather than
the lower-level `ci_exec`, closing the same `ci.command`-vs-`ci.workflow` gap
`ci-command-network-grant` closed for the network capability.

`ci/Dockerfile`'s `COPY . .`/cache-buster block — the code this whole
feature exists instead of relying on — is removed as part of this feature:
it never actually primed a cargo cache (no `cargo fetch` has run there since
`3c4ba44`), and keeping it around read as a second, competing answer to the
same question this document now answers once.

## Never root

Nothing in this workspace assumes root. An operation binds to the uid of
the caller, and a step that truly needs a privilege says so by name and
refuses without it. A non-root operator with docker-group membership and a
user-owned state directory runs every binary, and runs the full test suite
with no `sudo` involved.

**Private HOME.** Every confined container gets a private HOME: a tmpfs
mounted at `/home/forge-login`, with `mode=0700` and owned by the uid the
process runs as (`forge_sandbox::docker_argv`, through `private_home::private_home_args`).
The tmpfs carries `exec`: Docker mounts a tmpfs with explicit options as
`noexec` otherwise, and a program the job runs from HOME then fails at execve
with `Permission denied`. `nosuid` and `nodev` still apply. A login
profile sets `HOME` to that same path and mounts its credential files under
it. The sandbox never sets `HOME=/tmp`, which is shared with every other
process in the container. An operator who names `HOME` keeps that choice.
`tests/docs_tests.rs` checks this section names the rule, and the sandbox
unit tests check no argv it builds carries `HOME=/tmp`.

**Privileged steps.** `flowd bootstrap operator --recover` and handing the
store to the `flowd` account run only with `--privileged`. The command
refuses `--privileged` by name when the euid is not 0, and refuses
`--recover` by name without it. `flowd grants list` admits only the
daemon's own uid. Root is not special in either check.

**The allowlist.** `tests/no_root.rs` walks the production sources and the
CI shell scripts. It refuses a literal uid 0 check, a `root:root` ownership
expectation, a `/usr/local/bin` path or a `chown` to root, unless
`tests/no_root_allowlist.tsv` names that site with its reason. A row that
matches no site fails the same test, so the list cannot go stale. The
remaining sites are:

- `ci/docker-entrypoint.sh`: the nested dockerd starts as root, under the
  `nested_containers` grant only, and the command drops to `FORGE_CI_UID`.
- `ci/restore-ownership.sh`: reclaims files a root run left in a
  nested-container job, chowning them to the caller.
- `crates/flowd/src/bootstrap.rs`: flowd's optional privileged bootstrap,
  behind `--privileged`.
- `crates/flowd/src/selfcheck.rs`: the flowd binary may be `root:root`, as
  `scripts/install-flowd.sh` lays it down. The check never requires it.
- `crates/sandbox/src/backend.rs`: a refusal to run a job whose workspace
  is root-owned, because that job would run as root.
- `crates/sandbox/src/native_ci.rs`: a refusal by name of a native CI
  request that maps the job to uid 0 or gid 0, before anything starts.
- `crates/core/src/cache.rs`: hands a root-owned cache directory left by a
  nested run to the workspace owner.
- `crates/flowd/src/docker_api/binds.rs`: accepts a root-owned ancestor of a
  bind source, such as `/home`, and refuses every other foreign owner.

A new root assumption is a failing test until it is either removed or
named here with a reason.

## Root inside a CI container

Root inside a CI container is for the nested container engine only, never
for the user's command (`ci-container-drops-root`). A `nested_containers`
run cannot take `--user`, because the inner daemon needs root to start, so
`forge_sandbox` passes the caller's identity in as `FORGE_CI_UID` and
`FORGE_CI_GID`, and flowd names the cache mount paths as
`FORGE_CI_CACHE_PATHS`. The image's entrypoint then either drops to that
identity before the command starts (`setpriv`, the default in
`ci/docker-entrypoint.sh`) or, when the image declares that its own suite
needs root (`FORGE_CI_KEEP_ROOT=1` — this repository does, for the
protected-install tests that create system users), gives every root-owned
file under `/workspace` and the cache mounts back to the caller on exit
(`ci/restore-ownership.sh`). Either way nothing a confined run writes into a
bind mount comes back to the host owned by root, which is what let 39 GB of
stale target partitions sit beyond `forgectl ci prune`'s reach on
2026-10-10.

## Reclaiming per-checkout cache partitions (`ci-cache-partitions-reclaimed`)

A per-checkout partition (an in-workdir mount, or a key carrying
`${{ checkout }}`) writes `.forge-checkout` naming the host checkout it
serves, rewritten on every use. `forgectl ci capacity` lists these partitions
with their size, checkout and whether the checkout still exists;
`forgectl ci prune` removes every partition whose checkout is gone, and with
`--idle-secs N` any not used for that long, reporting bytes per partition.
A directory without the marker (a shared registry cache, a partition from
before the marker existed) is never listed and never removed.

## Superseded sandbox images (`ctl-docker-image-retention`)

`resolve_image` tags each build `forge-sandbox/<hash of the Dockerfile>`, so a
Dockerfile edit leaves the old tag behind. After a build, and under
`forgectl ci prune` (dry run reports it), every `forge-sandbox/*` tag except
the ones the current sandbox and CI Dockerfiles resolve to, and the ones a live
run holds, is removed. Removal never forces: a tag a container still uses is
refused by `docker rmi`, and the refusal means keep (the prune prints it).

### Holds on a live run's tag (`ctl-sandbox-build-prunes-live-run-tags`)

Docker's refusal protects a tag only once a container uses it. A run that has
resolved its tag and has no container yet held nothing. On 27 October 2026 a
build for one branch pruned the tag another run had just resolved, and that
run failed with `No such image: forge-sandbox/bf66aca867ef997a:latest`.

- **The hold.** A run holds its tag from before the build until the run ends.
  A hold is a file in `$XDG_STATE_HOME/forge-sandbox/image-holds/` (default
  `~/.local/state/forge-sandbox/image-holds/`) that names the tag and is
  `flock`ed by the holding process. Any process that resolves or prunes under
  the same state home shares the directory, so forgectl, workctl, and flowd see
  each other's holds. A process under another account or another state home
  does not see them. There, docker's refusal still protects a tag a container
  uses.
- **Release.** The run's code drops the hold when the run returns. A crashed
  or killed holder releases it too, because the kernel drops a `flock` when
  its process exits. The next prune removes the dead hold's file.
- **Who holds.** `forgectl run-ci` (`forge_workflow`, for the whole run), a
  confined step forgectl runs itself (`forge_ci::exec`), a flowd `run_step`
  and a flowd scheduled job each hold until their run returns. They use
  `forge_sandbox::resolve_image_held`. flowd holds a tag it was handed already
  resolved, too. Every other caller of `resolve_image` that builds a
  `dockerfile:` spec, such as workctl's agent sandbox, holds the tag until its
  process exits, since it never says when its run ends.
- **No race with the prune.** A prune locks the directory's gate file
  exclusively while it reads the holds and removes tags. Taking a hold locks
  the same gate shared. A hold is therefore either seen by the prune or taken
  after it, and the build that follows the hold remakes a tag the prune
  removed.
- **Fail closed.** A prune that cannot read the holds removes nothing and
  names each tag it kept. A resolve that cannot write its hold fails.
- **Disk.** Once no run holds a superseded tag, the next build or
  `forgectl ci prune` removes it, so the disk bound above still applies.
- **A missing image is not a red run.** If a run's `forge-sandbox/*` tag is
  missing when its container or egress relay is created, forgectl records an
  infrastructure failure, never a test failure. The step result says
  `interrupted`, and the run's stderr gets a cause line naming the tag
  (`forge_ci::missing_sandbox_image`).
- **Tests.** `images_tests` in `crates/sandbox` covers two holders and a third
  build, a released hold, a holder in a second process killed with SIGKILL,
  a hold asked for during a prune, and the fail-closed prune. Two tests use the
  real docker under a repository prefix unique to the test, never
  `forge-sandbox/`. One shows a held tag surviving another build. The other
  shows a tag the prune cannot see as held being removed, with `No such image`
  at container create. The CI lane cannot build images, so it does not run
  those two (`ci/not-run-in-ci.tsv`).

## The content-addressed compile cache (`ci-rustc-content-cache`)

`forge-rustc-cache` (`crates/rustc-cache`) is a `RUSTC_WRAPPER`. For a library
compile it asks rustc itself for the input files and environment variables
the compilation reads (`--emit=dep-info`), then keys the output by: the
compiler version, the working directory, the arguments (with the output
directory dropped and every `--extern` replaced by that artifact's content
hash, so a change anywhere upstream changes the key), the content hash of
every listed input file, native library search directories by content, and
the `env-dep` variables. No key contains a modification time. A hit restores
the rlib, rmeta and dep-info (and a proc-macro's shared object) and replays
the stored diagnostics; a miss runs rustc and stores the result by renaming
a fully written directory into place, read-only. Executables, test harnesses,
build scripts, incremental builds and anything it cannot enumerate the
inputs of pass straight through, with the reason counted. Any internal
failure is a passthrough, never a wrong answer.

The store is a CI cache mount (`rustc-store`, `/var/cache/forge-rustc`) shared
across checkouts and runs. The user's host store
(`$XDG_CACHE_HOME/forge-rustc-cache`) is mounted beside it read-only at
`/var/cache/forge-rustc-host` for unprivileged containers, so CI restores what
host builds compiled and writes nothing they read
(`ci-uses-host-compile-store`, see `rustc-cache.md`). It is
the only compile output worth keeping, since
the rest of a target directory (incremental state, test executables) is
cheaper to regenerate than to store. `forge-rustc-cache stats` prints entries,
bytes, hits, misses and passthrough reasons for a run (`FORGE_RUSTC_CACHE_EVENTS`
names a per-run event file); `ci capacity` lists the store beside the other
caches. Restoring across the two bind mounts inside a CI container copies
(hardlinks cannot cross mounts); on one mount it hardlinks and the wrapper
unlinks before any recompile so rustc never writes through into the store.
Keys hold where the working directory and the input paths sit relative to
CARGO_HOME, the build directory and the checkout, not their absolute paths
(`ci-host-store-keys-match-paths`), so a host build and the CI run of the
same content share entries even though the checkout is a worktree on one
side and `/workspace` on the other. The wrapper passes rustc the matching
`--remap-path-prefix`, so what it stores embeds those roots rather than
either machine's paths; see `rustc-cache.md`.

A project gets the wrapper from forgectl rather than building it
(`rustc-cache-provided-by-forgectl`): `ci.rustc_cache: true` in
`.forgectl.yaml` makes `run-ci`/`sync-all` resolve `forge-rustc-cache` next
to the forgectl executable (or, for a forgectl in `target/release`, in
`target/x86_64-unknown-linux-gnu/release`), check it has no ELF interpreter,
bind mount it read-only at `/opt/forge-rustc-cache/bin/forge-rustc-cache`, set
`RUSTC_WRAPPER`, `FORGE_RUSTC_CACHE_DIR` and `FORGE_RUSTC_CACHE_EVENTS` (a
per-run events directory mounted at `/opt/forge-rustc-cache/run`), add the
`rustc-store` cache mount unless the project declares one, and mount the host
store read-only when allowed (a project cache declared at
`/var/cache/forge-rustc-host` is refused by name). A missing or
dynamically linked wrapper refuses the run by name before a slot, a log or a
container exists. After the run the `rustc_cache` record in the run log names
the wrapper's version and build sha and the run's hits and misses. The wrapper
is static glibc (`-C target-feature=+crt-static`, `cargo release-rustc-cache`),
so one host build runs in a Debian image and in a musl one alike;
`scripts/install-release.sh` installs it beside forgectl and refuses one that
`ldd` does not report as statically linked.

Measured on this repository (2026-10-11, host, 16 cores, `cargo test
--workspace --no-run`, incremental off): without the wrapper a cold build
takes 56.6 s. With it and an empty store the same build takes 33 s and stores
804 MB (203 libraries; 33 executables, 81 test harnesses and 8 queries pass
through). Deleting the target directory and rebuilding into the same path
restores all 204 libraries, 0 misses, in 26.8 s, a 2.1x speed-up on the first
build of a "new" checkout. Rebuilding into a *different* target path misses
the crates whose build scripts export their output directory (28 of 204: the
serde family, axum, tonic and the workspace crates), because that path is an
environment dependency of the compile — the one kind of path
`ci-host-store-keys-match-paths` deliberately leaves raw in the key, since
`env!` puts it in the output verbatim; every confined CI run uses
`/workspace/target`, so there it hits. The persistent footprint is the store
(about 0.8 GB for this repository) however many worktrees exist; the target
directory, 3.0 to 3.4 GB here, is not worth keeping (`ci-ephemeral-target-partitions`).

## Ephemeral build directories (`ci-ephemeral-target-partitions`)

A cache mount may be `ephemeral: true`. Its host directory is created for one
run (`<cache>/<project>/<trust>/<step>/<mount>/run/run-<pid>-<n>-<time>`),
marked with `.forge-run` naming the owning process and its start time, and
removed when the run ends by any path (a drop guard in the daemon's run
function, so early refusals and errors clean up too). A run that dies first
leaves its directory for `forgectl ci prune`, which removes every run
directory whose owner pid is gone or has been reused by another process;
`ci capacity` lists live and orphaned ones with their bytes; and flowd's own
startup sweeps its configured cache root. Without a container the flag is
ignored.

ctl's `target` mount is ephemeral and CI runs with `CARGO_INCREMENTAL=0`: the
compile output worth keeping lives in the content store, and the rest of a
target directory (test executables, build-script output, 3 to 4 GB here) is
cheaper to regenerate than to keep per checkout. Persistent footprint is now
the store, the registry and git caches, however many worktrees exist.
Per-checkout partitions written by earlier versions stay reclaimable by
`ci prune`.

## Keeping the library caches small (`ci-library-cache-size`)

Measured on this repository, 2026-10-11 (`cargo test --workspace --no-run`,
incremental off). What the compile store held after a cold build, by kind:
rlib 431 MB, rmeta 293 MB, proc-macro shared objects 128 MB, dep-info 2 MB
(855 MB, 392 entries). Each decision below is a measured row:

| change | measured | decision |
|---|---|---|
| dependencies built without debug info (`[profile.dev.package."*"] debug = false`) | store 811 MB -> 703 MB (-13%); cold build 44.3 s -> 39.6 s | kept; the `debug_info_budget` test now allows 6 MB and fails if dependencies get line tables back |
| zstd level 3 on stored files of 16 KiB or more | rlib 248 MB -> 56 MB (22%), rmeta 92 MB -> 31 MB (33%); restoring the largest rlib (21 MB) costs 22 ms | kept; entries are `<name>.zst`, raw entries from earlier versions still read, `FORGE_RUSTC_CACHE_COMPRESS=0` stores raw |
| store the rlib only and rebuild the rmeta from its metadata member | the rlib's `lib.rmeta` member is an ELF object wrapping the metadata (2141096 vs 2140536 bytes for clap_builder, different leading bytes), so it is not the same file | rejected: compression already takes the rmeta to 33% without parsing ELF |
| delete the extracted `registry/src` after each run | warm rebuild 41.7 s with it, 42.3 s without (+1.4%); 944 MB of extracted sources on the host, 208 MB re-extracted for this workspace | kept (CI removes it as its last step); cargo re-extracts from the downloaded crate files |
| cargo's own cache clean-up (`CARGO_CACHE_AUTO_CLEAN_FREQUENCY=1 day`) | registry cache otherwise grows with every dependency ever used | kept in CI's environment and in the candidate defaults file |

The same store at the same point, compressed: about 0.2 GB instead of 0.85 GB
for this repository, however many worktrees build against it.

## A bound on what CI keeps (`ci-build-footprint-budget`)

Two keys in `.forgectl.yaml` under `ci:` set it, and both default to 20 GiB:
`cache_budget_bytes` (everything persistent under the project's cache root:
the compile store, per-checkout partitions from earlier versions, the registry
and git caches) and `min_free_disk_bytes` (the free space CI will not dip
below on the state directory's disk). Before a run takes its mounts,
`forge_core::cache_budget::enforce` evicts until the total fits and the disk
has its floor, or refuses the run with the numbers. Order: orphaned run
directories, then per-checkout partitions, then compile-store entries, each
least recently used first. A compile-store entry's last use is its
`meta.json` mtime, which the wrapper refreshes on every hit. The registry and
git caches are counted but not evicted (cargo ages them out). Nothing used
within 15 minutes is evicted and a live run's build directory is neither
counted nor touched; if what remains is all in use, the run is refused
("cache budget exceeded ... raise ci.cache_budget_bytes or wait") rather than
overshooting. Evictions go to the terminal and into the run's log as a
`cache_budget` event. `forgectl ci capacity` prints the budget, the bytes by
category and the next five evictions in order.

What it is measured against (this repository):

| point | persistent bytes | note |
|---|---|---|
| 2026-10-10, before: 11 per-checkout target partitions | 132 GB (8.5-30 GB each) | filled a shared 1.8 TB disk; host target a further 104 GB |
| first CI run with the compile store, per-checkout target | 285 MB store + 8.5 GB partition | |
| after `ci-ephemeral-target-partitions` and `ci-library-cache-size` | 1.1 GB store (792 entries, including every superseded configuration's) + 0.3 GB registry | the target directory is per-run and gone; 248 MB of the store was added by a run that changed the profile and so missed everything |
| growth per run | about 0 for unchanged content; 248 MB (compressed) for a full miss of the dependency graph | measured |

The bound is tested by arithmetic, not by waiting: ten consecutive simulated
runs that each add fresh entries stay under a small budget after every run,
the first run's entries are the ones evicted and the last run's remain
(`ten_consecutive_runs_that_each_add_entries_never_leave_the_cache_over_budget`),
and identical checkouts add nothing to the store while a CI-profile build
writes no incremental state (`identical_checkouts_share_one_store_...`,
`tests/ci_footprint_config.rs`). The real ten-run figure is read from
`forgectl ci capacity` after ten consecutive feature runs; the loop's log of
merges is where to take it.

### Sweeping inside a cargo target (`ci-cache-target-sweep`)

Whole-entry eviction cannot help when one persistent cargo target is most of
the cache: the monorepo's `unprofiled-nosecrets/ci/target` reached 126 GB as
a single entry, `run-ci` refused with "evicting 0 entries", and the only
choices were a cold 30-minute build or a larger budget. So `make_room`, when
the cache is still over `cache_budget_bytes` (or the disk under its floor)
after reclaiming dead checkouts, first sweeps inside every cargo profile
directory (one holding `.fingerprint/` and `deps/`) under the cache root,
cargo-sweep style (`forge_core::target_sweep`). A build unit, the
`<name>-<hash>` stem cargo files under `deps/`, `.fingerprint/`, `build/` and
`incremental/`, is removed whole when it is both unused for
`ci.cache_sweep_idle_days` days (default 7) and used by none of the last
`ci.cache_sweep_keep_runs` runs (default 3). Only then is the budget enforced.

How "used by a run" is recorded: by file times plus a run stamp, not a
per-run artifact list. A unit's last use is the newest atime or mtime of any
of its files: cargo reads the fingerprint and rlib of every fresh unit it
links, which moves atime under `relatime` at least daily, and rebuilt units
move mtime. Every run that takes a persistent mount writes
`.forge-runs/<unix secs>-<pid>-<n>` into the mount directory (32 kept). A
unit last used at or after the start of the K-th newest stamp was used by
one of the last K runs. With fewer stamps, every recorded run counts; with
none, the idle rule decides alone. A `noatime` filesystem leaves only mtime,
so there keep both knobs generous.

Custody: the same run writes a holder file `.forge-hold-<pid>-<n>` with its
owner token into the mount directory, removed when the run ends (it rides in
`EphemeralDirs`). A target under a live holder younger than 24 hours, or
under a live per-run directory (`.forge-run`), is never swept. A holder whose
owner is gone does not count. The registered-mount path in
`secret_delivery` returns its holders in the same guard, which `submit_step`
holds for the whole step, so they go at step end on every exit path.

The run record's `cache_budget` event carries `swept` (each unit, its
target, bytes and idle time) and `swept_bytes`; the terminal prints one
"swept N stale build units" line, and a refusal says what the sweep freed.
Proof: `crates/core/src/target_sweep_tests.rs` builds small fake target
trees and shows the units the current lockfile needs survive (one read an
hour ago, one idle ten days but read by a recent run) while a dropped crate
goes, a held target is untouched, and `make_room` fits the budget by sweeping
alone. Defeat runs: dropping the last-K rule, or the custody filter, fails
those tests.

## Compiling C through the `cc` crate (`ci-cc-content-cache`)

Build scripts of `ring`, `aws-lc-sys` and `zstd-sys` compile C through the `cc`
crate, which the rustc content cache never sees. The question was whether a
content cache for the C compiler earns its place. It does not, at this size.

Measured 2026-10-11 on rustc 1.98.1, gcc, 16 cores, `cargo build --workspace
--all-targets --timings`, `CARGO_INCREMENTAL=0`, each row in its own empty
target directory:

| scenario | wall s | what runs cold |
|---|---|---|
| plain cold build (two runs) | 37.2, 38.0 | everything |
| rustc cache cold, C cold | 40.2 | everything, plus the wrapper's cost |
| rustc cache warm, C cold | 30.7 | the C build scripts and the test executables |
| rustc cache cold, C warm | 35.4, 36.3 | rustc |
| rustc cache warm, C warm | 29.0 | the test executables |

Build-script time in a cold build (sum of run durations, overlapping other work):
`aws-lc-sys` 15 s, `zstd-sys` 6 to 10 s, `ring` 3 to 4 s, 27 s in all. Their
output is 70 MB of a 1 GB target. Because the scripts run beside rustc, the
saving on the clock is far smaller than their sum:

- A cold target with a warm C cache is 3.5 s faster than a plain cold build
  (9 percent).
- A build whose rustc units are all cache hits gains 1.7 s from also caching C
  (5.5 percent). What remains is linking and the test executables.

Both are under the 10 percent the ticket set, so nothing was built into the
wrapper. A working prototype existed for the measurement: a `cc` mode keyed by
compiler version, arguments and the preprocessed source, with 442 of 446
translation units hitting on the warm run. Two things it taught that matter if
the question returns:

- `CC="forge-rustc-cache cc gcc"` does not work. The `cc` crate probes its
  compiler with the program name alone, the probe reaches the wrapper as a
  rustc invocation, and compiler-family detection fails. The compiler must be
  an executable of its own, such as a symlink named `forge-cc`.
- A hit is not free. The `aws-lc-sys` script still took 9 s on the warm run
  against 12 s with no C cache: each unit costs three compiler spawns (version,
  target, preprocess) and the archive step (`ar`, 21 calls) is untouched.

Revisit when a customer project vendors a large C library (OpenSSL, SQLite,
a game engine) so that C compilation passes a quarter of its cold wall time.
The measurement command is the one in the table's header.

## Dead checkouts are reclaimed without being asked (`ci-cache-auto-reclaim`)

`forgectl ci prune` reclaimed the cache partitions of removed checkouts only
when an operator ran it, and nothing did, so every merged feature left its
partition behind until a disk filled. Two moments now do it:

- **`merge-feature`** removes the feature's worktree and then reclaims the
  partition that worktree served, at once, plus any other partition whose
  checkout is gone. It prints one line with the count and bytes.
- **Every CI run** (`run-ci`, `sync-all`) reclaims the same partitions before
  it enforces the budget and the free-disk floor, so a run that is then
  refused for a full disk says, in the outcome it prints and logs, what had
  already been freed. The refusal names `ci.min_free_disk_bytes` (default 20 GiB).

The rules that keep this safe:

- A partition is a candidate only when its marker names a checkout that no
  longer exists. A partition whose checkout exists is never touched.
- A partition used within the last 15 minutes is left, because a run for a
  checkout deleted underneath it may still be live. The one exception is the
  checkout `merge-feature` has just removed itself.
- A partition written before the checkout marker existed has no known
  checkout. It is never removed automatically. `forgectl ci capacity` lists it
  under "unknown cache partitions" with its size, so an operator can delete it.

