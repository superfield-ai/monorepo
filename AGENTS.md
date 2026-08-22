# Working in this repo

Short, and deliberately so. Anything forgectl already tells you at the moment
it matters — why a command refused, which capability it needed, what to run
instead — is not repeated here. This file is only the things the tools cannot
tell you themselves.

## We dogfood this repo with its own binary

forgectl manages its own plan. That means **the tool driving your workflow is
the tool you are modifying**, which is a bootstrapping hazard: a broken or
half-built `target/debug/fctl` takes the workflow down with it, and you cannot
run `/forgectl:next` or `/forgectl:done` to recover.

So keep two binaries with two jobs:

| Binary | Job | When it changes |
|---|---|---|
| `target/debug/fctl` | the build **under test** — what your changes go into | every `cargo build` |
| `target/release/fctl` | the build **you dogfood with** — drives the plan | only when you decide it is good enough |

**Rebuild the release binary when the tree is worth trusting** — after merging
a feature, with `cargo test --workspace`, `cargo clippy --workspace
--all-targets -- -D warnings`, and `cargo fmt --all -- --check` all clean:

```sh
cargo build --release
```

This is a judgement call, not a ritual. Too rare and the plugin misses commands
you have already merged (this repo added `capture`, `check-clean` and `import`
in one session — a stale release binary fails outright on the command files
that use them). Too eager and you promote a binary you have not actually
exercised.

The plugin resolves `$FORGECTL_BIN`, then `<repo-root>/target/release/fctl`,
then `fctl` on `PATH`, then `forgectl` on `PATH` — and never `target/debug`.
So in this repo a release build is picked up with nothing exported and nothing
installed: **keeping `target/release/fctl` current is the whole setup.**

Override only to point at something else deliberately:

```sh
export FORGECTL_BIN=/some/other/fctl
```

Never point `FORGECTL_BIN` at a debug binary you are mid-way through changing —
that reintroduces exactly the failure the `target/debug` exclusion exists to
prevent.

Every command prints its version and the commit it was built from, so if the
plugin is behaving oddly, the banner tells you which build you are actually
talking to.

## The plan lives in forgectl, not in issues

There are no GitHub Issues, no pull requests, and no code-review gate. `fctl`
is the source of truth for what to work on and what is done — do not propose a
PR-based workflow, and do not decide priority from the git log or from what
looks urgent.

Run `fctl show-plan` first. It prints the whole DAG, the next feature, what is
ready now, and the command loop — enough to work correctly with nothing else
installed.

## Two hazards that have actually bitten

**The plan lives in a sibling git repository, not in this one.** `--db` names
a plan store: `../ctl.plan`, a working checkout of branch `plan` whose bare
repo is `../ctl.plan.git`, holding one readable YAML file per feature and
group. Every mutating `fctl` command writes those files and commits exactly
one commit; syncs and agent loops touch only node-local caches in
`../ctl.plan.git/forgectl/` and commit nothing. Two consequences. Cloning this
repo does not bring the plan with it — `fctl export > backup.json` and `fctl
import` are how it moves between machines. And the plan's own history is now
the backup: a bad edit is a `git -C ../ctl.plan show` away rather than gone,
and a plan file written by a newer binary than yours loads and upgrades
forward instead of refusing. That is what retired the old hazard here — the
single-file store became unreadable on any `SCHEMA_VERSION` bump, which
destroyed the plan three times, each recovery losing detail. `SCHEMA_VERSION`
now versions only the export envelope.

**The Claude Code plugin is served from a version-keyed cache.** Editing
anything under `claude-plugin/` without bumping `version` in
`.claude-plugin/plugin.json` means your edits are invisible — the cache never
turns over. This produced two separate bugs before it was diagnosed: a hook
firing for a script deleted hours earlier, and a command file serving
pre-edit content.

## Gates

A change is done when its acceptance criteria are actually met, real tests
cover the behaviour, and all three of these are clean:

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

`cargo test --workspace` is also the configured CI command, so a red suite
blocks the merge gate rather than merely being untidy.
