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
