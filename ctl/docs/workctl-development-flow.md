# The workctl development flow for this repository

Status: adopted 2026-10-08 (`workctl-project-development-flow`); the flow it
runs was replaced on 2026-10-23 (`ctl-retire-monorepo-development-flow`).

`develop-feature` is the committed flow that turns a forgectl-selected
feature and its acceptance criteria into bounded agent work inside that
feature's worktree. It is defined at the repository root, in
`ci/workctl-flows/develop-feature.yaml`, because it is the monorepo's one
development flow and ctl's work runs through it like every other product's.
This page is the operator's runbook for it. The flow schema it uses is the
one `docs/architecture.md` ("Flow YAML schema") describes; the placeholders
it binds are the `{{feature.*}}` set `workctl work` resolves.

ctl's own pre-import flow, `flows/monorepo-development.yaml`, is deleted. Two
committed flows left a reader unable to tell which one the loop ran. Dated
records further down this page name it, because that is the flow those runs
actually used; nothing on this page asks you to run it. The decision, and
what retiring it cost, are in `docs/engineering-strategy.md` section 3, "One
development flow for the monorepo loop". `flows/meta-improve.yaml` stays: it
is not a development flow.

## What the flow does and does not do

The worker is told to read the acceptance criteria, test plan, handoff and
touchpoints, implement only what the criteria require with the tests the test
plan names, run `scripts/ci-gates.sh fast`, and commit on the feature branch.
It is told not to push, not to touch another feature's files, and to reply
BLOCKED rather than commit when the work needs an owner decision. Selecting,
claiming, syncing, CI and review verdicts and the merge are workctl's and
forgectl's, not the worker's.

## The steps

The flow is routed, so every step names the next with `branches:` or
`default:`. Do not add `needs:` to it. It has six steps:

```text
build -> precheck -> review -> report
             |           |
        fix-checks   fix-review      (each fix returns to precheck)
```

- `build` is the prompt above. It also carries `{{feature.ci_status}}`,
  `{{feature.blockers}}` and `{{feature.ci_output}}`, so a round after a red
  `forgectl` CI run names the failing tests (the digest comes from
  `workctl/src/ci_digest.rs`). A first round reads "CI has not run yet". The
  worker is told to run `bash ci/select-packages.sh` and `cargo test -p` on each
  selected package before `fast`, and to report the ones it could not run. It
  replies JSON, and `status: BLOCKED` goes straight to `report`.
- `precheck` is a `run:` step that runs `bash scripts/ci-gates.sh fast` and
  writes its full output to `.flow-precheck.log`. On failure it prints the last
  80 lines to stdout, which is what `{{steps.precheck.output}}` carries.
  `.success == false` goes to `fix-checks`. A pass goes to `review`. Cheap
  file-gate failures are found here, not in a lane run. A `run:` step with no
  `container:` runs on the host in the worktree, not in the agent sandbox.
  `workctl work` executes it itself (`workctl/src/tool_step.rs`). It carries
  `max_visits: 4`, see below.
- `fix-checks` is a prompt that reads `{{steps.precheck.output}}`. It commits
  the fix and returns to `precheck`.
- The monorepo's own `develop-feature` has no `review`, `fix-review` or
  `inventory` step since 30 October 2026 (`ci.waive_review: true`). The bullets
  for those steps below describe the flow a project gets when it keeps review.
- `fix-review` is a prompt that reads `{{steps.review.output}}`, the reviewer's
  verdict. It commits the fix and returns to `precheck`.
- `review` runs the nested flow `develop-feature-review` with
  `@skill:develop-feature-review`. That flow names its own `vendor:`
  (`claude-sd`), so the author does not review its own work. Register the
  vendor first, as `docs/technical/credential-sources.md` shows. The reviewer
  judges each criterion from `git diff origin/main...HEAD`, cites a criterion or
  rule on every finding, and flags deleted, ignored, skipped, or weakened tests.
  The parent step echoes the reviewer's JSON, and `.pass == false` goes to
  `fix-review`. The echo is only the fix round's input. The verdict the merge
  gate reads is the reviewer's own reply, which workctl keeps (below).
- `report` replies `{"done": true|false, "unmet": [...]}` and declares
  `output: report`, which is the variable the merge hold in
  `workctl/src/merge_gate.rs` reads. Without it the hold never fires.

### The reviewer is read-only, and its verdict is bound to a sha

`develop-feature-review` declares `worktree: read-only`
(`workctl-independent-reviewer-readonly-verdict`). The key is a mount, not a
request. It is read from the flow's registered source, which the agent cannot
reach.

- **The sandbox.** `workctl work` prepares, beside each vendor's ordinary
  wrapper, a second one for every vendor of a read-only flow it nests, with the
  worktree mounted `:ro` and the vendor's own login. The flow engine runs a
  read-only flow only under that wrapper. A vendor without one, a wrapper that
  does not mount the worktree read-only, and a run with no sandbox are each
  refused by name. A review has no unconfined form.
- **The scratch git directory.** Each review run gets its own, rebuilt from the
  current head and removed after. It stays writable, because git needs an index
  and refs there. So `git rm --cached` and a commit can succeed in it. After the
  run, workctl compares it with what it started from. A commit or stray ref is
  recorded as a `write attempt` and dropped. Nothing is fetched into the
  repository, and the author's scratch directory is never touched. If the host
  worktree itself changed, the review is void and the run fails.
- **The record.** The reply is kept in `<store>.independent-reviews/<exec>.json`
  with the head the reviewer was given and its write attempts. After the flow,
  `workctl work` runs
  `forgectl set-review <id> <pass|fail|none> --verdict-file <file> --sha <sha>`.
  The ledger word is derived from the reply, and an unreadable reply is `none`.
  A refusal from the forge is printed, and the record stays.
- **The gate.** With `ci.require_independent_review: true`, `check-merge-ready`
  refuses a missing, malformed, stale, or failing verdict. A fail must have at
  least one finding, and every finding must cite a criterion or a rule. A later
  commit makes the stored sha stale, so the next round reviews again. A failing
  verdict reaches the fix round through `{{steps.review.output}}`.
- **What a refused write leaves.** Nothing, on the host: the kernel refuses
  `rm`, an append and a new file. The proof is the defeat test
  `a_reviewer_told_to_delete_a_test_cannot`, which runs those commands in a real
  container from the sandbox gate image and then asserts the test file and the
  branch are unchanged. It skips, by name, in a lane that cannot build the image
  (`ci/skips.tsv`).

The key is off in this repository. Register the reviewer vendor, run four weeks
of reviews, count the findings CI did not catch, and only then set
`ci.require_independent_review: true`.

### Hand-offs are bindings, and the loop is bounded by the flow

A later prompt reads an earlier step with `{{steps.<id>.output}}`
(`ctl/docs/technical/statemachine-dsl-unification.md`, "Output binding, visit
limits and the CI wait"). The review verdict and the precheck tail therefore
travel in the execution record, and the reviewer writes no findings file. The
only file left is `.flow-precheck.log`, the full gate log, which `precheck` adds
to the repository's `info/exclude` so it stays untracked. Nobody commits it.

`precheck` carries `max_visits: 4` and `max_visits_outcome: fix-loop-exhausted`.
It runs at most four times. The visit after the fourth ends the flow, records
that outcome, and makes `workctl work` report a failed run that is not synced.
Every pass through a fix step still costs a model round, and `--timeout` and
`--max-steps` still apply.

A `wait: ci` step is available to a flow that runs under `workctl work`. It
blocks on the CI verdict for the feature's branch head and routes on `.result`.
This flow does not use one: `workctl work --sync` runs CI after the flow ends,
and nothing inside the flow records a verdict for the wait to observe.

## Register it locally

From the repository root, against the plan store this checkout uses. Every
command here is the installed binary on `PATH`, never a build under
`target/` (`AGENTS.md`, "Which binary drives the work"):

```sh
workctl flow register develop-feature \
  --file ci/workctl-flows/develop-feature.yaml
workctl flow show develop-feature
```

Registration is a plan-store commit like any other mutation. Re-register after
editing the file; `workctl flow versions develop-feature` lists what is
live.

## Dry-run it against a real feature

A dry run resolves the selection and renders the first prompt. It claims
nothing, starts no execution and spawns no agent, so it is safe against the
real plan store:

```sh
workctl work --dry-run --no-worktree \
  --vendor claude --flow develop-feature \
  --feature <feature-id>
```

Read the rendered prompt for the feature identity, branch, problem, criteria,
test plan, touchpoints and handoff. A placeholder the binary does not know
fails the dry run by name instead of rendering as literal braces.

## Choose the vendor and its login per job

`--vendor` picks a registered vendor, and that vendor's harness and `login:`
pick the login the sandboxed CLI runs on (see
`docs/technical/credential-sources.md`, "Login profiles per vendor"). Two
claude vendors on one node run two accounts side by side:

```sh
workctl work --dry-run --vendor claude-sd --flow develop-feature --feature <id>
workctl work --dry-run --vendor claude-lg --flow develop-feature --feature <id>
```

Each dry run prints the host file each vendor of the job would mount. A
missing login is refused before any container exists. A flow whose `vendor:`
field names a policy runs that policy instead of `--vendor`, and every vendor
in it gets its own sandbox, so a failover hop mounts its own login.

## Build the Claude agent image

The claude login runs in `docker/claude-agent.Dockerfile`: Claude Code
pinned to one version, plus the Rust toolchain with clippy and rustfmt for
the host gates' commands. Build it from the repository root, then point the
sandbox at it:

```sh
docker build -f docker/claude-agent.Dockerfile -t forge-agent-claude .
workctl sandbox set --image forge-agent-claude
```

`claude --version` inside the image reads `2.1.237 (Claude Code)`. The
login is mounted at run time from the host profile, never baked in.

### The agent's egress path

Leave `--network` unset. For a vendor whose login profile names egress
hosts, workctl then provisions the agent's only way out itself
(`workctl-agent-egress-proxy`), with no flowd and no root:

- a docker network `forge-egress-<digest>`, created `--internal`, so a
  container on it has no route off it and resolves no outside name;
- a CONNECT proxy in the workctl process, listening on that network's
  gateway, that tunnels to the profile's hosts on port 443 and answers 403
  to anything else (`crates/sandbox/src/egress_proxy.rs`);
- the plan binding the two, applied through
  `apply_login_profile_confined`: `HTTPS_PROXY` points at the proxy and the
  `forge.egress-policy` label names the host set.

`--network none` stays a deliberate no-network choice. `bridge`, `host`, or
a network no proxy is bound to is refused by the login-profile check. The
gateway is the host itself, so a host service listening on every interface
stays reachable from the container: closing that needs a firewall rule,
which needs root.

Evidence on this node, 2026-10-19 (docker 29.1.3, rootful daemon, uid
1003 in the `docker` group):

- `cargo test -p forge-sandbox a_container_on_the_internal_network` runs
  busybox on a fresh internal network: a CONNECT to the allowed name
  answers `200` and reaches the upstream, another name answers `403`, and a
  direct dial to `1.1.1.1:443` has no route.
- `cargo test -p forge-sandbox real_egress -- --ignored` runs
  `forge-agent-claude` through `provision`: `api.anthropic.com` answers
  HTTP 405, `example.com` is refused by the proxy with 403, and
  `https://1.1.1.1` fails to connect.
- The defeat run is
  `workctl ... without_the_proxy_the_login_profile_network_check_refuses`:
  with the proxy unavailable, or a network no proxy is bound to, the
  sandbox is refused.

End to end on this node, 2026-10-19: a scratch repository with its own
plan store and one feature (`greeting-file`: "a file named GREETING at the
repo root contains the word hello"; CI `test -f GREETING && grep -q hello
GREETING` on `alpine:3`). The installed workctl predates this feature, so
the run used this branch's build of workctl against that scratch plan only,
never this repository's plan. It ran `monorepo-development`, the flow of the
day, retired on 2026-10-23; `develop-feature` takes its place in the command
and nothing else about the record changes:

```sh
workctl --db <scratch>.plan sandbox set --image forge-agent-claude
workctl --db <scratch>.plan vendor register claude --binary claude \
  --args=-p,--output-format,json,--dangerously-skip-permissions \
  --prompt-via stdin --output json --json-field result
FORGECTL_AGENT=egress-e2e workctl --db <scratch>.plan work \
  --vendor claude --flow monorepo-development --feature greeting-file \
  --sync --timeout 900 --max-steps 10
```

- `docker ps` during the run listed the agent container
  (`forge-agent-claude`) on `forge-egress-b03fad69230e5016` and nothing else.
- The agent reached `api.anthropic.com` through the proxy. The proxy
  refused `mcp-proxy.anthropic.com` and `http-intake.logs.us5.datadoghq.com`
  by name (`egress-proxy: deny: ... is not an egress host`), and the agent
  ran on regardless.
- The agent wrote `GREETING`, committed it in the container, and workctl
  imported the commit (`sandbox import: feature/greeting-file -> 66937ea`).
- The sync recorded `ci=PASS` and `review=pass` for `66937eae`, and the
  agent's report was `{"done": true, "unmet": []}`.

The vendor needs `--dangerously-skip-permissions` in its args, like the
node's registered `claude` vendor. The bare `workctl vendor preset claude`
lacks it, and a first run with that preset was refused every write by
Claude Code's own permission prompt, not by the sandbox.

Repeated with the installed release (`sandboxed-claude-live-run`),
2026-10-19: workctl and forgectl `0.8.0 (006b134)` from `~/.local/bin`,
flowd restarted onto the same build, the same scratch repository and plan,
and a fresh feature (`farewell-file`: "a file named FAREWELL at the repo
root contains the word goodbye"; CI `test -f FAREWELL && grep -q goodbye
FAREWELL` on `alpine:3`). As above, `monorepo-development` is the retired
flow these runs used:

```sh
FORGECTL_AGENT=live-run-e2e workctl --db <scratch>.plan work \
  --vendor claude --flow monorepo-development --feature farewell-file \
  --sync --timeout 900 --max-steps 10
```

- `docker ps` sampled every 20 seconds during the run showed only
  `forge-agent-claude` on `forge-egress-b03fad69230e5016`.
- The proxy refused `mcp-proxy.anthropic.com` and
  `http-intake.logs.us5.datadoghq.com` by name. The agent reached the model
  through it and finished in 54 seconds.
- `sandbox import: feature/farewell-file -> 46af1e9`, then the sync
  recorded `ci=PASS` and `review=pass` for `46af1e91`, and the agent
  reported `{"done": true, "unmet": []}`.

So a claude agent runs sandboxed end to end on this node with no build
from a checkout. A runner moves off `--debug-no-sandbox` by setting its plan's
sandbox (`workctl sandbox set --image forge-agent-claude`) and dropping the
flag.

### Let the agent build Rust

The claude login profile's own hosts are the vendor's, so a sandboxed agent
cannot fetch a crate. Two `sandbox set` flags give it a build
(`workctl-sandbox-builds-rust`), and the limits give it room:

```sh
workctl sandbox set --image forge-agent-claude \
  --egress-host index.crates.io --egress-host static.crates.io \
  --cargo-registry --cpus 8 --memory 16g
```

- `--egress-host` adds a host to the vendor login's allow list through
  workctl's own egress proxy, never through flowd. The proxy, the
  `forge.egress-allow` label and the network digest all name the widened
  set. A host not named stays refused with 403. The flag takes a bare host
  name and refuses a URL, a port or a wildcard.
- `--cargo-registry` mounts the host's `$CARGO_HOME/registry` (else
  `~/.cargo/registry`) read-only at `/forge-cargo/registry`, under a tmpfs
  `CARGO_HOME=/forge-cargo` that holds cargo's locks. A crate the host has
  is never fetched. A crate it lacks cannot be written there, so a build
  that needs a new one also needs the crates.io hosts.
- The defaults (2 cpus, 4g) are below a workspace build. 8 cpus and 16g
  are what was measured below.

Evidence on this node, 2026-10-20 (docker 29.1.3, 16 cores, 62 GB):

- `cargo test -p workctl real_registry -- --ignored` runs `rust:latest`
  through the real path: `apply_login_with` provisions the proxy, and
  `docker_wrapper` adds the mount. With the crates.io hosts added,
  `https://index.crates.io/config.json` answers 200, `example.com` is
  refused by the proxy with 403, and `cargo fetch` downloads `cfg-if`.
- The defeat run is the same test without the added hosts: the proxy logs
  `deny: index.crates.io is not an egress host` and `cargo fetch` fails
  with `CONNECT tunnel failed, response 403`.
- With only the registry mounted and no registry egress, `cargo
  generate-lockfile --offline`, `cargo build --offline` and then a plain
  `cargo build` of that probe all succeed.
- This workspace, built in `forge-agent-claude` with `--network=none`,
  `--cpus=8 --memory=16g --memory-swap=16g`, `--cap-drop=ALL`, the host
  uid, the read-only registry mount and an empty target directory: `cargo
  build --workspace --locked` took 34 s, and `cargo test -p forge-sandbox
  --lib` took 10 s more (88 passed). Nothing was fetched, since there was
  no network at all.

### A sandboxed round builds and tests this repository

Recorded by that round itself, 2026-10-20 (`sandboxed-runner-builds-ctl`),
with the installed release that carries the two flags above (`0.9.0
(d4130d1)`). The plan's sandbox was set to the shape measured below, and
the round was one supervised `workctl work` with no `--debug-no-sandbox`, started
by the operator session on the host, again on the retired
`monorepo-development` flow:

```sh
workctl sandbox set --image forge-agent-claude \
  --egress-host index.crates.io --egress-host static.crates.io \
  --cargo-registry --cpus 8 --memory 16g
FORGECTL_AGENT=claude-ctl workctl work --vendor claude \
  --flow monorepo-development --feature sandboxed-runner-builds-ctl \
  --timeout 5400 --max-steps 25
```

The unattended `workctl run` uses the same plan sandbox and refuses
`--debug-no-sandbox` by name (`unattended-run-refuses-no-sandbox`,
`workctl/src/unattended.rs`), so the runner restarted on it runs its rounds
in this same container shape. It was restarted that way the same day, as
`workctl run --vendor claude --flow monorepo-development --merge` — the
retired flow — with no `--debug-no-sandbox`. Its first round, `agent-container-reaps-zombies`, ran 978 s
in a `forge-agent-claude` container and was imported as `dfac822`. The run
also logged `skipped ctx-continuation-qualification: its live claim belongs
to operator-hold`, so it left another agent's claimed feature alone
(`workctl-run-adopts-foreign-claims`).

What the agent read from inside its own container — the settings above as
the container actually carried them:

- container `34a0a0d57d0e` from `forge-agent-claude`: `rustc 1.99.1` with
  `clippy 0.1.99` and `rustfmt 1.10.0-stable`, `claude --version` 2.1.237
  (`docker/claude-agent.Dockerfile`'s pins), `/.dockerenv` present,
  `uid=1003 gid=1003` (the host uid, never root) and
  `CapEff: 0000000000000000`.
- `memory.max` 17179869184 (the `--memory 16g`), `memory.swap.max` 0,
  `cpu.max` `800000 100000` (the `--cpus 8`), `pids.max` 512.
- `CARGO_HOME=/forge-cargo` on tmpfs, with the host registry at
  `/forge-cargo/registry` mounted `ro`: a `touch` there fails with
  `Read-only file system`.
- `HTTPS_PROXY=http://172.26.0.1:33489`, the internal network's gateway.
  `https://index.crates.io/config.json` answers 200 and
  `https://static.crates.io/crates/cfg-if/cfg-if-1.0.0.crate` answers 200,
  while `https://example.com` is refused by the proxy itself
  (`> CONNECT example.com:443` then `< HTTP/1.1 403 Forbidden`,
  `CONNECT tunnel failed, response 403`) and a direct dial to
  `https://1.1.1.1` with the proxy bypassed never connects.
- No `docker` on `PATH`, and neither the docker daemon's socket nor flowd's
  is mounted anywhere the round can see: it cannot start a container, or
  reach a daemon that would.
- The worktree is bind-mounted read-write; the trunk checkout's `.git` is
  read-only, with only `refs`, `objects`, `logs` and this worktree's
  `worktrees/` entry writable, which is what lets the round commit.

The commands it then ran in that container, against an empty target
directory, in this order:

| command | wall clock | result |
| --- | --- | --- |
| `cargo fetch --locked --offline` | under 1 s | exit 0 — nothing to fetch |
| `cargo build --workspace --locked` (cold) | 30 s, cargo reported 29.80 s | exit 0 |
| `cargo test -p forge-sandbox --lib` | 10 s | 88 passed, 0 failed, 2 ignored |
| `cargo test -p forgectl --test docs` | 12 s | 69 passed, 0 failed |
| `cargo fmt --all -- --check` | 2 s | exit 0 |
| `cargo build --workspace --locked` (again) | 20 s, cargo reported 19.82 s | exit 0, recompiled only `workctl` |
| `cargo clippy --workspace --all-targets -- -D warnings` | 14 s | exit 0 |

Reading that table:

- `cargo fetch --locked --offline` exiting 0 before anything else is the
  proof that the read-only registry mount already held every dependency
  `Cargo.lock` names. So this build never needed the crates.io hosts — they
  are what a *new* dependency would need, and the two probes above are what
  says they are there when one arrives.
- The two test targets are a subset on purpose: `forge-sandbox --lib` is the
  crate this confinement lives in, and `forgectl --test docs` is the largest
  of the targets the `docs` CI profile selects (`ci.profiles` in
  `.forgectl.yaml`), so a docs-only branch can be checked in the sandbox
  against part of the selection CI will use. This round also ran the
  profile's other two cheap targets, `-p forge-ci --test lazy_spawn`
  (6 passed) and `-p contextctl --test domain_model` (9 passed), in under a
  second each once built.
- The second `--workspace` build is not a no-op because the two `-p` test
  commands in between resolve features differently from `--workspace`, which
  invalidated `workctl`. Budget a rebuild after a narrow `cargo test`.
- `--all-targets` does reach the test targets: touching
  `tests/docs_tests.rs` and `workctl/tests/development_flow.rs` and
  re-running clippy re-checked `forgectl` and `workctl` (17 s).
- `target` was 1.6 GB afterwards. It is on the bind-mounted worktree, so it
  outlives the container; the tmpfs `CARGO_HOME` does not, and nothing was
  written to the host registry.

What the round could not do is `cargo test --workspace --locked --jobs 4
--no-fail-fast`, the test half of the configured CI command. It dies at
`failed to spawn thread: Os { code: 11, kind: WouldBlock, message:
"Resource temporarily unavailable" }`. The container is out of pids, and the
pids are held by zombies:

- `pids.max` is 512, `pids.current` reached 511, and 499 of those were
  processes in state `Z`/`Zs`: 455 `git`, plus leftover `forge-flowd` and
  flowd-fixture test binaries. Nothing in `crates/sandbox/src` or
  `workctl/src` passes `--pids-limit`, so 512 is the docker daemon's
  default on this node and not something `sandbox set` chose.
- Every one had ppid 1, and pid 1 in an agent container is
  `claude -p --output-format json --dangerously-skip-permissions`. Claude
  Code is not an init: it does not reap the orphans the kernel reparents to
  it, so each one holds a pid until the container exits. `kill -9` does
  nothing to a zombie and no other process can reap them, so a round cannot
  win its own pid budget back.
- The leak is per test run rather than per suite. The two subsets in the
  table both passed, and between them left roughly 460 zombie `git`
  processes — four such runs is the whole budget. The build, fmt and clippy
  commands leak nothing.
- So the table's order matters more than it looks. The first `--workspace`
  attempt did not fail its tests: it ran 163 s against an already-spent pid
  budget and reported 56 targets failed, a rustdoc ICE among them, all of it
  pid exhaustion wearing a compiler's error message. Read a mass failure
  across unrelated targets as this until `pids.current` says otherwise.

Two changes would lift it, neither of them this feature's: raise the
container's pid limit, and give the agent an init that reaps — docker's
`--init`, or `tini` as pid 1 with `claude` beneath it.

So the agent sandbox does carry the Rust toolchain, and a sandboxed round
can build this workspace and run test subsets over it, which is what it was
asked to show. It cannot be asked for `cargo test --workspace` yet. Either
way those were never the gates that count: the three below are the
operator's, on the host.

## Run bounded work

One feature, one attempt, then let forgectl observe git and CI:

```sh
FORGECTL_AGENT=<name> workctl work \
  --vendor claude --flow develop-feature \
  --feature <feature-id> --sync --timeout 1800 --max-steps 25
```

Leave `--feature` off to let the forge select the next ready feature. The
continuous form is `workctl run --vendor claude --flow develop-feature`
with `--limit`/`--max-idle` bounds; it merges only with `--merge`, which
needs flowd gate authority (`docs/technical/daemon.md` section 5.2).

Green CI and a passing review do not close a feature by themselves. Before
`--merge` asks forgectl to merge, workctl holds the merge when:

- the feature has an open item in an explicit checklist group. Only an
  operator can close it, or accept the feature by name with
  `--override-checklist <feature-id>`. The override never lifts a report hold.
- the latest agent report is not `{"done": true, "unmet": []}`. A report that
  is prose or lacks `done` holds too, and a held feature gets another agent
  round while its branch still moves.

`develop-feature` declares no step `output:`, so it files no report and only
the first of those two holds can fire for this loop. The report hold stays in
`workctl/src/merge_gate.rs` for a flow that names `report` as a step output;
the retired `monorepo-development` was the one that did. forgectl's CI and
review facts are untouched either way.

The legacy acceptance-criteria group is not a checklist hold, because the
agent report judges those criteria when there is one. Each hold prints its
reason on the loop log, and `workctl/src/merge_gate.rs` holds the rule.

`forge-agent-claude` carries the Rust toolchain, so a worker in it can run
cargo itself — the record above is one doing so. Its checks are still best
effort and it is told to say which ones it could not run: a worker chooses
its own subset, another image may carry no toolchain at all, and nothing
makes a round run the whole suite. The gates that count are the host's.

## Host gates and release

After a worker commits, the operator runs the three gates from `AGENTS.md`
directly on the host, in the feature worktree:

```sh
env -u FORGECTL_AGENT cargo test --workspace
env -u FORGECTL_AGENT cargo clippy --workspace --all-targets -- -D warnings
env -u FORGECTL_AGENT cargo fmt --all -- --check
```

Then record what git and CI say, check readiness and merge:

```sh
FORGECTL_AGENT=<name> forgectl sync-all <feature-id>
forgectl check-merge-ready <feature-id>
FORGECTL_AGENT=<name> forgectl merge-feature <feature-id>
```

A merge does not change the installed binaries. They move only with a
release. If that merge completed a plan group, `merge-feature` prints a `release:`
line naming the group and the tag command; `show-plan` counts it in its
one `RELEASE DUE` line until the tag exists on trunk, and
`show-plan --json` lists each due group with its command. That merge is a release,
and a release is six steps in this order (`AGENTS.md`, "The release
cycle"): bump every crate manifest's `version` and commit it on trunk,
build, install, restart flowd, tag, push.

```sh
# 1. bump: edit every `version = "..."` under crates/, workctl/ and the root
#    Cargo.toml together, then refresh the lockfile and commit
cargo metadata --format-version 1 --offline >/dev/null
git commit -am "Bump every workspace crate to <version>"
# 2. build, 3. install, 4. restart the executor
cargo release-all && cargo release-rustc-cache && scripts/check-release.sh
scripts/install-release.sh
systemctl --user restart flowd
# 5. tag: the group on its last branch head, trunk on the bump commit
forgectl release-tag <group> <YYYY.MM.DD> --sha <commit>
# or, on a node whose flowd withholds the push credential:
git tag -a <group>/v<YYYY.MM.DD> <commit> -m "<group>: <YYYY.MM.DD>"
git tag -a v<version> -m "forgectl, workctl, flowd <version>"
# 6. push
forgectl backup
git push origin v<version>
```

The next claim refuses while the running flowd is older than the client
(`release-hygiene-gate`): `claim`, `select-next --claim` and
`select-batch --claim` name the stale daemon and the command that fixes
it; `--allow-stale-release` claims anyway and is recorded on the claim. A
due release tag does not refuse a claim (`ctl-release-due-not-a-claim-gate`,
owner decision 23 October 2026).

## How the file is kept honest

- `workctl/tests/development_flow.rs` registers
  `ci/workctl-flows/develop-feature.yaml` into a scratch plan store through
  the real `workctl` binary and dry-runs it against a forgectl-added feature,
  asserting `flow show` names the step, that every section renders and no
  `{{` survives, that an unknown placeholder fails the dry run by name, and
  that a recorded CI failure changes nothing in the prompt. It also fails if
  `flows/` grows a development flow back beside `meta-improve.yaml`.
- `tests/workflow_convert_command.rs` converts `flows/meta-improve.yaml`
  through the binary, so a schema the flow parser rejects fails the suite.
- `tests/sandboxed_round_record_doc.rs` holds "A sandboxed round builds and
  tests this repository" to the three things it is for: the `sandbox set`
  command, the limits the container carried as cgroup and mount facts rather
  than as the flags asked for, and a wall clock and a result for every
  command timed — including at least one workspace build and one `cargo
  test` subset. It also refuses the `Still to record` placeholder the record
  replaced, so that line cannot come back beside it. It is a module of the
  `docs` test executable, which is what the `docs` CI profile runs, so a
  later docs-only edit to this page is checked by the same selection CI
  uses.
