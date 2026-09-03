# Universal isolation: one confinement policy for agents and CI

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
- **Docker-in-Docker gets harder**, and the current examples show exactly that
  — a CI script mounting `/var/run/docker.sock`. Mounting the host's docker
  socket into a confined container hands back everything the container took
  away. That case needs an answer, and "not supported" is an acceptable one as
  long as it is written down here rather than discovered.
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
- **Not an environment variable.** `FORGECTL_CAPS` (`src/fragments/capabilities.rs`)
  already gates forgectl's *own* subcommands this way, and it is a known
  weak spot precisely because it is read from the calling process's own
  environment — trivially self-settable by whatever is doing the calling.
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
