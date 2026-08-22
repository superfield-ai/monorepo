---
description: Use forgectl/fctl as the source of truth for planning and status in a repo that has adopted it instead of GitHub Issues/Projects for task tracking. Covers picking what to work on, recording progress, and merging finished work.
when_to_use: the user asks what to work on next, wants a status/progress summary, wants to plan/add a feature or group, wants to write or update a feature's spec, wants to reprioritize or reorganize the feature DAG, or wants to finish/merge a feature, in a repo that uses forgectl
---

# Working with forgectl

This repo plans and tracks work with `forgectl` (or its short alias `fctl`) instead of GitHub Issues, Projects, or PRs. GitHub is only used as a **backup mirror of the trunk branch** (`fctl show-default-branch` — `main` unless configured otherwise) — there is no PR review step, and features are merged locally.

## Before doing anything else: confirm forgectl is actually in use

The plan is not a file inside the repo — it's a sibling git repository. For a checkout at `<root>`, the plan store is `<root>.plan` (a working checkout of branch `plan`, whose bare repo is `<root>.plan.git`), and the file that proves it is `<root>.plan/plan.yaml`:

```bash
ROOT=$(git rev-parse --show-toplevel 2>/dev/null)
[ -f "$ROOT.plan/plan.yaml" ] && echo forge-managed || echo "not forge-managed"
```

Check for the *file*, not the directory — an empty or half-built `<root>.plan` is not a plan. A project may point `--db` somewhere else, in which case ask the user or check `git log`/`README` for the actual path; once you have the binary resolved (next section), `<bin> tree-status --porcelain` answers for whatever path that invocation resolves, printing `reason no-database` when there is none. **If there's no plan store, this workflow doesn't apply** — don't assume the repo uses forgectl just because this skill loaded, and don't create a plan unprompted; the first mutating command creates one, so running `add-feature` "just to see" adopts the repo.

## Binary resolution

Resolve the binary **once** at the start of the session and reuse that path — don't re-derive it per command. Take the first of these that exists and is executable:

1. `$FORGECTL_BIN` — explicit override, always wins.
2. `<repo-root>/target/release/fctl` — where `<repo-root>` is `git rev-parse --show-toplevel`.
3. `fctl` on `PATH`.
4. `forgectl` on `PATH`.

Never `<repo-root>/target/debug/fctl`, at any position.

```bash
ROOT=$(git rev-parse --show-toplevel 2>/dev/null)
FCTL="${FORGECTL_BIN:-}"
[ -x "$FCTL" ] || FCTL="$ROOT/target/release/fctl"
[ -x "$FCTL" ] || FCTL=$(command -v fctl || command -v forgectl)
echo "$FCTL"
```

**This plugin builds nothing.** Producing a binary is the operator's job; the plugin only finds one that already exists.

The `target/release` entry matters most in the one repo that *is* forgectl, where it means dogfooding works with no setup at all. `target/debug` is excluded deliberately, and that exclusion is the whole point: this plugin used to prefer it so dogfooding would pick up local changes automatically, and the effect was that the tool driving the workflow was the tool being edited — a half-built binary took `next` and `done` down with it and left no way to recover. A release build is one you had to decide was good enough, which is the same convenience without that failure.

If nothing resolves, say so and name the four as the fix (`cargo build --release`, or `cargo install --path .` to get it onto `PATH`) — don't guess at a path or skip the command. `fctl` and `forgectl` are the same binary; commands below are written as `fctl <command>` for brevity.

## The loop

0. **Check the tree is clean**: `fctl check-clean`. If trunk is dirty, `fctl capture <id>` it first — the selection commands refuse on a dirty trunk anyway, and starting new work on top of stray edits strands them.
1. **Pick work**: `fctl show-plan` prints the whole picture in one shot — the next feature, everything ready now, the full group tree, and this loop — and is the best first command in an unfamiliar repo. Then `fctl show-ready` to see what's unblocked, or `fctl select-next --claim` to have forgectl pick the single best next feature (plan order + risk) *and* take it — this stamps you as `claimed_by` and advances the feature to `in-progress`, so a second concurrent session (another agent, or a human) asking `select-next` doesn't get handed the same feature while your lease is active (`CLAIM_LEASE_SECS`, 4 hours). Drop `--claim` for a look-but-don't-take query. `fctl show-group <id>` and `fctl plan-position <id>` give context on where a feature sits.
2. **Do the work** on the feature's branch (`fctl show-feature <id>` has the branch name, acceptance criteria, and test plan).
3. **Record git/CI reality as it changes** — `fctl set-branch <id> --sha <sha>`, `fctl sync-all <id>` (re-derives status from git + CI). **You cannot hand-set a feature's status** — `set-status` now only accepts `wontfix`; every other status (`specced`, `in-progress`, `coded`, `qa`) is derived automatically from git/CI/review reality by `sync-branch`/`sync-all`, and `merged` is only ever set by `merge-feature`. forgectl derives readiness from git and CI, not from a model's claim — that's the whole point of using it instead of freeform tracking. The only status nudge left to you is `fctl set-status <id> wontfix`, for marking something out of scope.
4. **Check before merging**: `fctl check-merge-ready <id>` lists every blocking reason (draft branch, missing criteria, CI not green or stale, stale/failing review, not mergeable, …). Don't merge past a reason you haven't actually resolved.
5. **Merge**: `fctl merge-feature <id>`. This does a local `git merge --no-ff` into the configured trunk branch (`fctl show-default-branch`), deletes the feature branch, and — when an `origin` remote exists — pushes trunk to `origin` itself. Pass `--no-push` to keep a merge fully local.

## Work that isn't a feature yet

Sometimes work happens in the trunk working tree before any feature tracks it — a quick fix, an exploration that grew, edits made before anyone thought to plan them. forgectl has no route for that on its own: `merge-feature` merges a *branch*, and never commits a working tree. Left alone those edits are tracked by nothing, merged by nothing, and pushed by nothing.

`fctl capture <id>` is the on-ramp. It commits trunk's working tree onto a new branch, registers it as an adhoc feature with its branch SHA recorded, and leaves trunk clean. `fctl capture <id> -- <paths>` captures only some paths, so a tree holding two unrelated concerns becomes two features rather than one blob commit. `/forgectl:capture` walks the whole shape.

`fctl check-clean` reports what is currently stranded, attributed to the features whose touchpoints cover each path. `select-next`, `select-batch`, `ensure-worktree` and `tick` refuse to hand out new work while trunk is dirty — starting on a dirty base strands those edits where no branch will carry them. `--allow-dirty` overrides when the dirt is genuinely unrelated.

## Pushing: automatic after a merge, yours the rest of the time

`fctl merge-feature <id>` pushes the trunk branch to `origin` itself, right after the local merge, whenever an `origin` remote is configured. This lives in `merge-feature` rather than a plugin hook, so it happens the same way whether the caller is Claude Code, a `workctl`-supervised loop, or anything else that shells out to it — not just Bash commands run directly in this session. **After a merge, don't push yourself** — it's redundant and produces a confusing double-push message. Pass `--no-push` to keep a merge fully local.

At any other time pushing is yours to do — `merge-feature` only pushes as a side effect of an actual merge. Nothing pushes a feature branch that hasn't been merged yet, and nothing pushes trunk if no merge ran. Use `/forgectl:backup` for the trunk (also the right tool after a `--no-push` merge, or when the automatic push failed), `fctl capture <id> --push` when capturing, or push the specific branch explicitly — don't assume the trunk is called `main`, ask `fctl show-default-branch`.

## Before a change to the plan's file format: read the history, don't export

A format change no longer risks the plan, and there is no export-before-rebuild dance to remember. Each file in the plan store carries a `format_version`. A file written at an *older* version is upgraded forward when it loads; a file written at a *newer* version still loads, with the keys this build doesn't know about ignored — it just refuses to be rewritten until you're on a build that understands it. Nothing refuses to load because a version number moved, which is exactly what the old single-file store did, three times, each time losing detail.

So if you're implementing a feature whose acceptance criteria change the plan's on-disk shape: change it, rebuild, and load. If something does go wrong, the plan's own git history is the recovery path, because every mutating command commits to it:

```bash
git -C "$ROOT.plan" log --oneline
git -C "$ROOT.plan" show <commit>:features/<id>.yaml
git -C "$ROOT.plan" checkout <commit> -- .      # then re-run the fctl command
```

`fctl export > backup.json` and `fctl import backup.json` still exist and are still the right tool for moving a plan to another machine or rebuilding one from a JSON dump; the import stays tolerant of additive or removal-only changes (unknown JSON keys ignored, missing keys defaulted). `SCHEMA_VERSION` versions that JSON envelope and nothing else now — bumping it does not make anything on disk unreadable.

## No PRs, no GitHub-side review

Don't propose opening a pull request, requesting a GitHub review, or waiting on GitHub status checks as a gate — none of that is part of this workflow. CI and review gates are whatever `fctl check-merge-ready` reports, evaluated locally.

## Explicit commands

For direct control instead of conversational flow, this plugin provides:

| Command | Does |
| --- | --- |
| `/forgectl:status` | Dashboard: counts, group completion, what's ready |
| `/forgectl:next [feature-id]` | Pick the next feature, or show a specific one |
| `/forgectl:add <id> [problem]` | Create a feature with a full spec |
| `/forgectl:spec <id>` | Add or update a feature's spec fields |
| `/forgectl:replan [change]` | Inspect or reorganize the DAG (needs `replan`) |
| `/forgectl:capture <id>` | Commit stray trunk work onto a branch and into the ledger |
| `/forgectl:done <feature-id>` | Sync, check merge-readiness, merge |
| `/forgectl:backup` | Manual trunk push (the normal path is automatic) |

## Planning new work

To add work rather than pick it up: `fctl add-feature <id> <problem> <branch>`, `fctl add-group <id> --name <name> --goal <goal>` (a group's children can be features or other groups — see `fctl show-group`/`fctl list-groups` for the current tree), `fctl group-add-feature <group> <feature>`, `fctl group-add-child <parent> <child>` to nest groups. `fctl validate-feature <id>` and `fctl audit-groups` catch missing metadata before it becomes a problem later.

Give a new feature a real spec at creation time — `--acceptance-criteria`, `--test-plan`, `--agent-handoff`, `--risk`, `--kind`, `--touchpoints`, `--test-surfaces`. A stub added now is a stub `audit-features` complains about later, and an agent that picks it up cold has nothing to work from. `/forgectl:add` walks the whole shape; `/forgectl:spec` updates it afterwards.

**Every spec setter replaces the entire field.** `set-criteria` with one `--criterion` drops the other three. Always `fctl show-feature <id>` first and re-supply what you're keeping.

## Capabilities: who may reshape the plan

Commands that **re-wire the DAG** are gated behind a `replan` capability that is *not* granted by default. The reason is structural: an agent handed a single feature to implement should not be able to reorder the plan it was handed a slice of, and "the agent decided to reprioritize the project" is a failure mode that's very hard to notice after the fact.

Capabilities come from `$FORGECTL_CAPS` (comma- or space-separated; `all` grants everything):

| Capability | Gates | Default |
| --- | --- | --- |
| `spec` | `set-criteria`, `set-test-plan`, `set-handoff`, `set-risk`, `set-kind`, `set-touchpoints`, `set-test-surfaces`, `set-spec-quality` | granted |
| `plan` | `add-feature`, `add-group`, `group-add-feature`, `group-add-child`, `adhoc-start` | granted |
| `replan` | `add-dependency`/`remove-dependency`, `group-remove-feature`/`group-remove-child`, `set-group-depends`/`remove-group-depends`, `set-parallel-safe`, `set-parallel-group`, `set-group-parallel`, `add-parallel-group`/`remove-parallel-group`, `set-group-scout-feature`, `bump`, `bump-now`, `clear-bump-now`, `adhoc-integrate` | **denied** |

Unset `$FORGECTL_CAPS` means the default grant (`spec` + `plan`). Set-but-empty (`FORGECTL_CAPS=`) grants nothing — the read-only posture. Queries and everything that records git/CI/review reality (`sync-*`, `set-branch`, `set-ci`, `merge-feature`, …) are never gated: they describe reality rather than reshaping the plan.

Run `fctl show-capabilities` to see what the current caller holds. A refusal exits 3 and names the command, the capability, and what to grant.

### Exit codes

`fctl` and `workctl` mean the same thing by these, and a mutating command's status is the only place a *lost* mutation shows up — the change reported on stdout lives in the process's memory until the save lands.

| code | meaning |
| --- | --- |
| 0 | it worked |
| 1 | `tree-status`: the trunk working tree is dirty. Elsewhere: an import or a load failed |
| 2 | `FORGECTL_CAPS` could not be parsed |
| 3 | the command needs a capability this caller does not hold |
| 4 | **the mutation was refused**: another forgectl/workctl process reached those entities first, or the plan checkout had to be restored. Nothing was written over — run the same command again |
| 5 | **the mutation failed**: the store is at a plan format this build must not write, its path is occupied, `local.json` will not parse, or git/the disk said no. Re-running will not help until a human deals with what the message names |
| 128 | `tree-status`: the question does not apply here (not a repo, not forge-managed, a linked worktree, or HEAD off trunk) |

A 4 is the one worth retrying automatically, and the only one. Retrying a 5 loops.

**Do not set `$FORGECTL_CAPS` to get past a refusal.** It's trivially self-granted — that's exactly why granting it must be the user's deliberate act, not an agent's convenience. When you hit the gate, write up the exact commands you would run and hand them to the user. `$FORGECTL_AGENT`, if set, only labels the caller in refusal messages; it grants nothing.
