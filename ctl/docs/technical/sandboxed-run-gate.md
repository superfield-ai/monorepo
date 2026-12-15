# The sandboxed end-to-end release gate

**Status:** canonical contract for the gate, 22 October 2026
(`ctl-sandboxed-run-e2e-gate`).

What this owns: the one automated test that drives `workctl run` through a
real agent container, and the condition it places on cutting a ctl release
tag. The sandbox mechanism itself is `docs/technical/universal-isolation.md`
and "Sandboxing" in `docs/architecture.md`; the release cycle around the tag
is `AGENTS.md`, "The release cycle".

## Why it exists

Nothing automated ran the production path. `workctl/tests/e2e_loop.rs` drives
the whole select → claim → worktree → agent → sync → merge chain, but with
`--debug-no-sandbox`; `workctl/tests/e2e_opencode.rs` does use a container but is
`#[ignore]`d behind a live model, so `cargo test` never runs it. Three
defects reached a released build through that gap and were found in the live
loop instead:

- **22 October 2026, the nine-hour stall.** The runner on the host was a
  0.9-era binary, deleted from disk and replaced by 0.10.1 the day before,
  still executing from memory. It launched sandboxed agents with no egress
  proxy, so `claude` failed with `duration_api_ms` 0. workctl labelled those
  failures `transport`, then `cost-exhausted` — `402f` inside the session id
  read as an HTTP 402 — opened the claude breaker for an hour and parked
  twelve features. The operator hand-edited the breaker and parking JSON to
  recover, and broke it once doing so.
- **22 October 2026 13:15, the lost build grants.** The plan's stored sandbox
  had lost its egress hosts and its `--cargo-registry`, although canon
  records both. Agents were answered 403 by the proxy for `index.crates.io`
  and cargo sat on a futex for fifteen minutes printing nothing. Re-running
  canon's `sandbox set` fixed the store; the running `workctl run` was
  believed to be stuck with its startup sandbox until restarted.

## What the gate proves

`workctl/tests/e2e_sandbox_run.rs`. Every test drives the real `workctl run`
binary with **no bypass flag**: no `--debug-no-sandbox`, and
`WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX` *removed* from the environment rather
than merely not set, so a host that exports it cannot quietly turn the gate
into `e2e_loop.rs`. The agent is `docker/sandbox-gate-stub.sh`, baked into
`docker/sandbox-gate.Dockerfile`; it answers in claude Code's own
`-p --output-format json` envelope, so the vendor-error classification under
test is the real one. No live model, no API key, no bill.

| Test | What it proves |
|---|---|
| `the_sandboxed_run_merges_one_unit_and_the_proxy_allows_only_the_hosts_the_sandbox_names` | One unit of work goes through a real container on workctl's own egress network and merges. From inside the container: `/.dockerenv`, an `HTTPS_PROXY` (the thing the 0.9-era runner did not give it), `index.crates.io` answering 200, `example.com` refused 403, and `cargo fetch` reaching crates.io through the proxy. The proxy's own log names the refused host. |
| `a_sandbox_that_omits_the_registry_host_makes_cargo_fail_fast_and_by_name` | The 13:15 state. With the crates.io hosts missing from the stored sandbox, cargo comes back with the proxy's 403 named, in under a minute — not the fifteen-minute futex wait the incident showed. A `cargo=timeout` fails this test. |
| `a_claude_reply_with_402_in_its_session_id_opens_the_breaker_as_transport_not_cost` | The incident reply, through the whole chain, is recorded `transport` in `<plan>.vendor-breaker.json`; the run reports claude's own message and not the envelope the session id is in; the feature parks for the vendor, not for itself. |
| `a_fresh_runner_waits_out_an_inherited_open_breaker_and_then_dispatches` | A second, fresh `workctl run` process inherits an open breaker and a parked feature off disk, holds off while the breaker is open, then dispatches and merges once it closes. Nobody has to edit JSON by hand. |
| `a_running_loop_dispatches_with_the_sandbox_stored_now_not_the_one_it_started_with` | The loop is observed idle under a sandbox that denies `static.crates.io`; the sandbox is then replaced and the work added. The dispatch that follows reaches `static.crates.io` from inside the container, so it ran under the sandbox stored *now*. |
| `sandbox_set_that_omits_the_build_grants_says_loudly_that_it_removes_them` | `sandbox set` still replaces the whole sandbox, but a run that drops a stored `--egress-host` or `--cargo-registry` now names each grant it removed, says the agent will get 403, and prints the flags that would have kept it. |

Two details the test takes a deliberate position on:

- The cargo leg uses a scratch `CARGO_HOME` under the container's private
  HOME, not the `/forge-cargo` that `sandbox set --cargo-registry` points at.
  That mount is the host's registry **read-only** by design: it can satisfy a
  build offline but cannot receive a download. What the leg is about is the
  proxy, so it uses a `CARGO_HOME` cargo may write to. The read-only mount
  has its own coverage in `workctl/src/tests/agent_egress.rs`.
- The stand-in flowd is `e2e_loop.rs`'s, copied verbatim. The agent's
  container is what is real here; flowd's gate and CI answers are canned over
  a real socket.

## Where it runs

| Lane | What happens |
|---|---|
| A developer host with docker and egress | All six tests run under `cargo test`. The image is built on demand from `docker/sandbox-gate.Dockerfile`, which is cached after the first run. |
| `scripts/ci-gates.sh full` on such a host | The same: the gate is an ordinary `cargo test --workspace` test, not `#[ignore]`d. That is the whole difference from `e2e_opencode.rs`. |
| A lane without docker | The five container tests **skip**, by name and with a reason, through `forge_test_skip::skipping!`. Each is declared in `ci/skips.tsv`, so `ci/skips.sh` lists them in the CI report and fails the gate if the declaration is ever removed. `sandbox_set_that_omits_the_build_grants_says_loudly_that_it_removes_them` needs no container and runs everywhere. |
| ctl's own `docker_api` CI lane | The container tests skip there too: the lane's docker comes from forgectl's policy-checked API proxy, which serves no `network connect` and refuses `docker build`, so the gate's internal egress network cannot be created. The same open gap `ci/not-run-in-ci.tsv` records for the egress-relay and job-network tests. |

A skip is therefore visible, but it is still a skip — and a skip passes.
That is why a release is gated on a *receipt* rather than on a green test
run; see below.

## How a release is refused

```sh
scripts/sandbox-gate.sh run     # build the image, run the gate, record HEAD
scripts/sandbox-gate.sh check   # did the gate pass on HEAD?
scripts/sandbox-gate.sh show    # every receipt on this host

scripts/release-tag.sh <group>/v2026.10.22 <commit>   # refuses without one
scripts/release-tag.sh --check v0.11.0                # say yes or no, tag nothing
```

`run` records a receipt only when every one of these held: the working tree
was clean and HEAD was the commit being recorded (a dirty build is not that
commit — the same judgement `build.rs` makes with its `-dirty` stamp), docker
was real, no test skipped, no test was ignored, and the suite came back
`test result: ok.`. Receipts live outside the repository, one file per commit
sha, under `$FORGE_SANDBOX_GATE_DIR` (default
`${XDG_STATE_HOME:-$HOME/.local/state}/forge/sandbox-gate`). They are a
property of this host having run the gate, not of the tree, so they are never
committed.

`scripts/release-tag.sh` is step 5 of AGENTS.md's release cycle. It refuses,
by name and with the command that would clear it: a commit with no receipt, a
tag that already exists, and a tag name of neither documented shape
(`<group>/vYYYY.MM.DD[.N]`, `v<version>`). It never pushes — `forgectl backup`
sends trunk and the tags `release_tag_patterns` in `.forgectl.yaml` names, and the script prints that command
rather than running it. `ctl/tests/sandbox_gate_release.rs` is the test of
all of it, and needs no docker: it copies the two scripts into a scratch
repository and drives them there.

A receipt is for **one commit**. A second commit on top of a gated one is
ungated, which is exactly the shape the nine-hour stall came through: the fix
is always one commit away from the build that shipped.

### When the release cycle moves

`ctl-import-release-cycle` makes a ctl release from the monorepo rather than
from the standalone checkout (`docs/engineering-strategy.md`, "The ctl
import"). Whatever cuts the tag then must keep this condition: a ctl tag
names a commit the sandboxed gate passed on, or it is not cut. The receipt
shape above is the seam — `scripts/sandbox-gate.sh check <sha>` is the whole
interface, and it exits non-zero with the reason.

## Defeat runs

`scripts/defeat-sandbox-gate.sh` edits one line of the production path at a
time, runs the gate's container tests, and requires each to FAIL:

1. **The sandbox is started without the egress network** — the incident
   itself. `apply_login_with` takes the no-proxy path, so the container gets
   `--network none`, no proxy and no `HTTPS_PROXY`.
2. **The egress proxy allows every host** — confinement becomes a label. The
   allowed host still answers, so only an assertion about the *denied* one
   catches it.
3. **The stored `--egress-host` grants never reach the proxy** — the 13:15
   shape: canon names `index.crates.io` and the agent is answered 403 for it.

A defeat that reports MISSES is a test that would let the incident through
again. The script needs docker and refuses to run without it, rather than
reporting three misses from three skips.
