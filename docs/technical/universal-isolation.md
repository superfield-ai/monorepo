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
