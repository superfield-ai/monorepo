# The workctl development flow for this repository

Status: adopted 2026-10-08 (`workctl-project-development-flow`).

`flows/monorepo-development.yaml` is the committed flow that turns a
forgectl-selected feature, its acceptance criteria and the last CI verdict
into bounded agent work inside that feature's worktree. This page is the
operator's runbook for it. The flow schema it uses is the one
`docs/architecture.md` ("Flow YAML schema") describes; the placeholders it
binds are the `{{feature.*}}` set `workctl work` resolves.

## What the flow does and does not do

The worker is told to inspect the assigned worktree, implement every
acceptance criterion with tests, commit explicit paths, and report evidence
and remaining work. It is told not to select or claim features, run forgectl
sync or merge, set CI or review verdicts, edit the plan store, or introduce
GitHub issues or pull requests. Those are workctl's and forgectl's.

It is one step. forgectl's sync, confined CI run and verdicts happen after
the flow returns, so a retry is not a second step: the next attempt renders
the same prompt with `{{feature.blockers}}`, `{{feature.ci_status}}` and
`{{feature.ci_output}}` filled from the recorded result, and the prompt tells
the worker to treat a present CI output as a retry.

## Register it locally

From the repository root, against the plan store this checkout uses. Every
command here is the installed binary on `PATH`, never a build under
`target/` (`AGENTS.md`, "Which binary drives the work"):

```sh
workctl flow register monorepo-development \
  --file flows/monorepo-development.yaml
workctl flow show monorepo-development
```

Registration is a plan-store commit like any other mutation. Re-register after
editing the file; `workctl flow versions monorepo-development` lists what is
live.

## Dry-run it against a real feature

A dry run resolves the selection and renders the first prompt. It claims
nothing, starts no execution and spawns no agent, so it is safe against the
real plan store:

```sh
workctl work --dry-run --no-worktree \
  --vendor claude --flow monorepo-development \
  --feature <feature-id>
```

Read the rendered prompt for the feature identity, criteria, test plan,
touchpoints, handoff, blockers, CI status and CI output. A placeholder the
binary does not know fails the dry run by name instead of rendering as
literal braces.

## Choose the vendor and its login per job

`--vendor` picks a registered vendor, and that vendor's harness and `login:`
pick the login the sandboxed CLI runs on (see
`docs/technical/credential-sources.md`, "Login profiles per vendor"). Two
claude vendors on one node run two accounts side by side:

```sh
workctl work --dry-run --vendor claude-sd --flow monorepo-development --feature <id>
workctl work --dry-run --vendor claude-lg --flow monorepo-development --feature <id>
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
never this repository's plan:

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
FAREWELL` on `alpine:3`):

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
from a checkout. A runner moves off `--no-sandbox` by setting its plan's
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

Still to record: a claude round on this repository with the installed
release that carries these flags. It runs `cargo build` and a `cargo test`
subset inside its container. Its command, limits and timings go here once
that release is installed.

## Run bounded work

One feature, one attempt, then let forgectl observe git and CI:

```sh
FORGECTL_AGENT=<name> workctl work \
  --vendor claude --flow monorepo-development \
  --feature <feature-id> --sync --timeout 1800 --max-steps 25
```

Leave `--feature` off to let the forge select the next ready feature. The
continuous form is `workctl run --vendor claude --flow monorepo-development`
with `--limit`/`--max-idle` bounds; it merges only with `--merge`, which
needs flowd gate authority (`docs/technical/daemon.md` section 5.2).

Green CI and a passing review do not close a feature by themselves. Before
`--merge` asks forgectl to merge, workctl holds the merge when:

- the latest agent report is not `{"done": true, "unmet": []}`. The step
  returns that JSON object, and a report that is prose or lacks `done` holds
  too. A held feature gets another agent round while its branch still moves.
- the feature has an open item in an explicit checklist group. Only an
  operator can close it, or accept the feature by name with
  `--override-checklist <feature-id>`. The override never lifts a report hold.

The legacy acceptance-criteria group is not a checklist hold, because the
agent report judges those criteria. Each hold prints its reason on the loop
log, and `workctl/src/merge_gate.rs` holds the rule.

The agent sandbox does not carry the host Rust toolchain, so the worker's
own checks are best effort and it is told to say which ones it could not
run. The gates that count are the host's.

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
line naming the group and the tag command; `show-plan` keeps listing it
under `RELEASE DUE` until the tag exists on trunk. That merge is a release,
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

The next claim refuses while a step is missing (`release-hygiene-gate`):
`claim`, `select-next --claim` and `select-batch --claim` name the due tag,
the stale binary or the stale daemon and the command that fixes it;
`--allow-stale-release` claims anyway and is recorded on the claim.

## How the file is kept honest

- `tests/workflow_convert_command.rs` converts `flows/monorepo-development.yaml`
  through the binary alongside `flows/meta-improve.yaml`, so a schema the flow
  parser rejects fails the suite.
- `workctl/tests/development_flow.rs` registers the committed file into a
  scratch plan store through the real `workctl` binary and dry-runs it
  against a feature with a recorded CI output, asserting every section
  renders and no `{{` survives.
