---
name: demo-loop
description: Demo forgectl primitives end to end in one bounded turn — pick, claim, worktree, sync, merge. Not a loop; the continuous loop is `workctl run`.
---

Worktrees created by `ensure-worktree` live under `~/tmp/superfield-worktrees/<repo>/wt-<id>` by default.

# The forgectl demo

**This is a demo, not a loop.** It exists so a user can see forgectl's primitives work end to end against a `forgectl`-managed repo without also standing up `workctl`. Every command below is a bare `forgectl` primitive. It runs one bounded turn and stops. Unattended work on this repo runs through `workctl run` alone; see "The continuous loop is `workctl run`" below.

This skill is one bounded turn, not a coordinator. It does not claim a pool of features, spawn workers, or refill slots.

This repo plans and tracks work with `forgectl` instead of GitHub Issues, Projects, or PRs. GitHub is only used as a **backup mirror of the trunk branch** (`forgectl show-default-branch` — `main` unless configured otherwise) — there is no PR review step, and features are merged locally.

## Before doing anything else: confirm forgectl is actually in use

The plan is not a file inside the repo — it's a sibling git repository. For a checkout at `<root>`, the plan store is `<root>.plan` (a working checkout of branch `plan`, whose bare repo is `<root>.plan.git`), and the file that proves it is `<root>.plan/plan.yaml`:

```bash
ROOT=$(git rev-parse --show-toplevel 2>/dev/null)
[ -f "$ROOT.plan/plan.yaml" ] && echo forge-managed || echo "not forge-managed"
```

Check for the *file*, not the directory — an empty or half-built `<root>.plan` is not a plan. A project may point `--db` somewhere else, in which case ask the user or check `git log`/`README` for the actual path; once you have the binary resolved (next section), `<bin> tree-status --porcelain` answers for whatever path that invocation resolves, printing `reason no-database` when there is none. **If there's no plan store, this command's workflow doesn't apply** — don't assume the repo uses forgectl just because this command ran, and don't create a plan unprompted; the first mutating command creates one, so running `add-feature` "just to see" adopts the repo.

## Binary resolution

Resolve the binary **once** at the start of the session and reuse that path — don't re-derive it per command. Take the first of these that exists and is executable:

1. `$FORGECTL_BIN` — explicit override, always wins.
2. `forgectl` on `PATH`.

Never a build under `<repo-root>/target/`, at any position.

```bash
FORGECTL="${FORGECTL_BIN:-}"
[ -x "$FORGECTL" ] || FORGECTL=$(command -v forgectl)
echo "$FORGECTL"
```

**This plugin builds nothing.** Producing a binary is the operator's job; the plugin only finds one that already exists.

A repo that builds forgectl from source still runs the installed one. `target/release` and `target/debug` are both excluded: a build sitting in a tree someone is editing is not a release anyone installed, and nothing here can tell the difference from outside. A newer build reaches `PATH` only by a release install.

If nothing resolves, say so, name the two positions that were tried, and stop. Don't guess at a path, don't skip the command, and don't build one: obtaining a `forgectl` binary — and deciding which build a repo should be running — is the operator's job, and a repo that builds the tool from source has its own rules about that which this plugin cannot know. The binary used to also answer to a short name, `fctl`; that name is retired; an operator with an old `fctl` still on `PATH`, or `$FORGECTL_BIN` pointing at one, needs to reinstall so a binary named `forgectl` exists at one of the two positions above — resolution no longer looks for the old name at any of them. Commands below are written as `forgectl <command>`.

## One bounded turn, by hand

Run these steps once, straight through, to see forgectl's primitives work end to end:

1. **Check the tree is clean**: `forgectl check-clean`. If trunk is dirty, `forgectl capture <id>` it first.
2. **Pick work**: `forgectl show-plan` prints the next feature and everything ready now. Then `forgectl show-ready` to see what is unblocked.
3. **Claim it and work a worktree**: `FORGECTL_AGENT=<your-name> forgectl claim <id>` records the claim, and `forgectl ensure-worktree <id>` creates the worktree on the feature's branch. Do the work there. To hand a claim back without finishing, run `forgectl release-claim <id>`. The lease runs 4 hours from `claimed_at`, but it is not the only way out. `merge-feature` releases the claim on the way through. Hand a claim back rather than leaving a feature locked to a session that has stopped working on it.
4. **Record checkpoints**: after committing, run `forgectl sync-branch <id>`. Once the work is done, run `forgectl sync-all <id>` from the main checkout, then `forgectl check-merge-ready <id>`.
5. **Merge**: `forgectl merge-feature <id>` from the main checkout. A gate refusal names the flowd policy stanza. Hand that stanza to the operator.

## The continuous loop is `workctl run`

This skill runs one bounded turn. It does not drive a loop. The continuous, unattended loop for this repo is `workctl run`: claim, implement, CI, and merge through flowd, one feature at a time, until work runs out or a bound stops it. Start it with `workctl run --vendor claude --flow monorepo-development --merge` and read `docs/architecture.md`'s "The continuous loop: `workctl run`" section for its bounds and merge gating.


### Work that isn't a feature yet

Sometimes work happens in the trunk working tree before any feature tracks it — a quick fix, an exploration that grew, edits made before anyone thought to plan them. forgectl has no route for that on its own: `merge-feature` merges a *branch*, and never commits a working tree. Left alone those edits are tracked by nothing, merged by nothing, and pushed by nothing.

`forgectl capture <id>` is the on-ramp. It commits trunk's working tree onto a new branch, registers it as an adhoc feature with its branch SHA recorded, and leaves trunk clean. `forgectl capture <id> -- <paths>` captures only some paths, so a tree holding two unrelated concerns becomes two features rather than one blob commit. The `capture` skill walks the whole shape.

`forgectl check-clean` reports what is currently stranded, attributed to the features whose touchpoints cover each path. `select-next`, `select-batch` and `ensure-worktree` refuse to hand out new work while trunk is dirty — starting on a dirty base strands those edits where no branch will carry them. `--allow-dirty` overrides when the dirt is genuinely unrelated.

### Pushing: automatic after a merge, yours the rest of the time

`forgectl merge-feature <id>` pushes the trunk branch to `origin` itself, right after the local merge, whenever an `origin` remote is configured. This lives in `merge-feature` rather than a plugin hook, so it happens the same way whether the caller is Claude Code, a `workctl`-supervised loop, or anything else that shells out to it — not just Bash commands run directly in this session. **After a merge, don't push yourself** — it's redundant and produces a confusing double-push message. Pass `--no-push` to keep a merge fully local.

At any other time pushing is yours to do — `merge-feature` only pushes as a side effect of an actual merge. Nothing pushes a feature branch that hasn't been merged yet, and nothing pushes trunk if no merge ran. Use `forgectl backup` (or the `backup` skill) for the trunk — also the right tool after a `--no-push` merge, or when the automatic push failed. It resolves the configured trunk itself and runs the same push `merge-feature` does, so nothing outside the binary has to know what the trunk is called; `forgectl backup <branch>` pushes a named branch instead, which is how a long-running feature branch gets backed up before it is merge-ready. `forgectl capture <id> --push` pushes as part of capturing. Don't compose `git push` yourself, and don't assume the trunk is called `main`.

### Before a change to the plan's file format: read the history, don't export

A format change no longer risks the plan, and there is no export-before-rebuild dance to remember. Each file in the plan store carries a `format_version`. A file written at an *older* version is upgraded forward when it loads; a file written at a *newer* version still loads, with the keys this build doesn't know about ignored — it just refuses to be rewritten until you're on a build that understands it. Nothing refuses to load because a version number moved, which is exactly what the old single-file store did, three times, each time losing detail.

If something does go wrong, the plan's own git history is the recovery path, because every mutating command commits to it:

```bash
git -C "$ROOT.plan" log --oneline
git -C "$ROOT.plan" show <commit>:features/<id>.yaml
git -C "$ROOT.plan" checkout <commit> -- .      # then re-run the forgectl command
```

`forgectl export > backup.json` and `forgectl import backup.json` still exist and are still the right tool for moving a plan to another machine or rebuilding one from a JSON dump; the import stays tolerant of additive or removal-only changes (unknown JSON keys ignored, missing keys defaulted). `SCHEMA_VERSION` versions that JSON envelope and nothing else now — bumping it does not make anything on disk unreadable.

## No PRs, no GitHub-side review

Don't propose opening a pull request, requesting a GitHub review, or waiting on GitHub status checks as a gate — none of that is part of this workflow. CI and review gates are whatever `forgectl check-merge-ready` reports, evaluated locally.

### Recovery only: if `gh` muscle memory takes over

Everything above is the actual workflow — plan with `forgectl`, not `gh`. If a `gh` command still slips out of habit from another repo, `forgectl` recognizes a pinned set of `gh` command paths (`pr create`, `issue list`, `repo view`, and the like) ahead of its own argument parsing and answers with one line naming the canonical `forgectl` command or doc to use instead — it exists purely as a recovery net for that mistake, not as a second, gh-shaped way to run this workflow, and it's never surfaced in `--help`. A few of those paths (`pr list`, `pr checks`, `pr merge`) answer directly from forgectl's own plan/CI/merge data instead of just printing a pointer, but they still never touch GitHub — go back to the canonical commands above rather than lean on any of this. `forgectl gh-map` (also hidden) lists everything this recovery layer currently recognizes, if you want to check; it's a fixed, reviewed list, not live coverage of all of `gh` — anything outside it just hits forgectl's ordinary "unrecognized" error.

## Explicit commands

For direct control instead of conversational flow, this plugin provides:

| Command | Does |
| --- | --- |
| `demo-loop` | Demo forgectl's primitives in one bounded turn. `workctl run` is the production loop |
| `status` | Dashboard: counts, group completion, what's ready |
| `next` | Pick the next feature, or show a specific one |
| `add` | Create a feature with a full spec |
| `spec` | Add or update a feature's spec fields |
| `replan` | Inspect or reorganize the DAG (mostly needs `replan`) |
| `capture` | Commit stray trunk work onto a branch and into the ledger |
| `done` | Commit the branch, sync, check merge-readiness, merge |
| `backup` | Manual push of the trunk, or of a named branch (the normal path is automatic) |

## Planning new work

To add work rather than pick it up: `forgectl add-feature <id> <problem> <branch>`, `forgectl add-group <id> --name <name> --goal <goal>` (a group's children can be features or other groups — see `forgectl show-group`/`forgectl list-groups` for the current tree), `forgectl group-add-feature <group> <feature>`, `forgectl group-add-child <parent> <child>` to nest groups. `forgectl validate-feature <id>` and `forgectl audit-groups` catch missing metadata before it becomes a problem later.

Give a new feature a real spec at creation time — `--acceptance-criteria`, `--test-plan`, `--agent-handoff`, `--risk`, `--kind`, `--touchpoints`, `--test-surfaces`. A stub added now is a stub `audit-features` complains about later, and an agent that picks it up cold has nothing to work from. the `add` skill walks the whole shape; the `spec` skill updates it afterwards.

**Every spec setter replaces the entire field.** `set-criteria` with one `--criterion` drops the other three. Always `forgectl show-feature <id>` first and re-supply what you're keeping.

## Capabilities: who may reshape the plan

Commands that **re-wire the DAG** are gated behind a `replan` capability that is *not* granted by default. The reason is structural: an agent handed a single feature to implement should not be able to reorder the plan it was handed a slice of, and "the agent decided to reprioritize the project" is a failure mode that's very hard to notice after the fact. This is exactly why the split in "Capability posture" above runs between the *outer loop* and the *workers* it spawns, not between forgectl and its caller in the abstract: the outer loop is the operator's own coordinator and is assumed to hold the full `$FORGECTL_CAPS` grant, while a worker handed one feature is the "agent handed a single feature" this paragraph is about, and never gets `replan` — and neither of them can get gate authority from this environment variable at all any more, outer loop included.

Three families come from `$FORGECTL_CAPS` (comma- or space-separated; `all` grants all three):

| Capability | Gates | Default |
| --- | --- | --- |
| `spec` | `set-problem`, `set-criteria`, `set-test-plan`, `set-handoff`, `set-risk`, `set-kind`, `set-touchpoints`, `set-spec-quality` | granted |
| `plan` | `add-feature`, `add-group`, `group-add-feature`, `group-add-child`, `adhoc-start`, `capture`, `set-group-serialization-reason` | granted |
| `replan` | `add-dependency`/`remove-dependency`, `group-remove-feature`/`group-remove-child`, `set-group-depends`/`remove-group-depends`, `set-parallel-safe`, `set-parallel-group`, `set-group-parallel`, `add-parallel-group`/`remove-parallel-group`, `set-group-scout-feature`, `bump`, `bump-now`, `clear-bump-now`, `reopen`, `adhoc-integrate`, `remove-feature` | **denied** |

A fourth family, `gate` (`set-ci`, `set-review`, `merge-feature`, `set-default-branch`, `import`), is not on this list — `$FORGECTL_CAPS=all` does not include it, and `$FORGECTL_CAPS=gate` is a rejected, unknown token (exit 2). See "Gate authority: an operator-set flowd policy" below.

This table is written out by hand and `forgectl show-capabilities` generates the same lists from the gate itself, so where they disagree the command is right. Note where the line actually falls around groups: putting work *into* one is `plan` and granted, taking it back out is `replan` and denied. "Default" here is the forgectl binary's own unset-`$FORGECTL_CAPS` default; this command's outer loop overrides it with the standing `FORGECTL_CAPS=all` posture described above, on its own commands only.

Unset `$FORGECTL_CAPS` means the default grant (`spec` + `plan`). Set-but-empty (`FORGECTL_CAPS=`) grants nothing — the read-only posture. Queries and everything that records git/CI reality without declaring a verdict on it (`sync-*`, `run-ci`, `set-branch`, `ensure-worktree`, …) are never gated: they describe reality rather than reshaping the plan.

Run `forgectl show-capabilities` to see what the current caller holds for `spec`/`plan`/`replan`. A refusal for one of those three exits 3 and names the command, the capability, and what to grant. `show-capabilities` shows `gate` too, marked `[pol]` rather than `[yes]`/`[NO ]`, because this environment variable never decides it either way.

### Gate authority: an operator-set flowd policy

`set-ci`, `set-review`, `merge-feature`, `set-default-branch` and `import` are checked against the node's own flowd daemon over its unix socket, not against `$FORGECTL_CAPS` — `docs/technical/daemon.md` §4/§7 is the full protocol. An operator grants this loop's caller the gate commands it needs **once, out of band, before starting the loop**, by adding an entry to the `policy.yaml` beside that node's flowd `--config` (`flowd --help` prints the default path):

```yaml
gate:
  - uid: 1000                          # the uid this loop's forgectl processes run as
    project: ctl                       # or "*" for every project on this node
    commands: [merge-feature, set-ci, set-review, set-default-branch, import]
    features: ["*"]                    # optional; restrict to specific feature ids
    # expires_at: 2026-12-31T00:00:00Z # optional; absent = never expires
```

Both the `config.yaml` and the `policy.yaml` beside flowd's `--config` are re-read on every request, so a revoked entry takes effect on the very next gate command this loop runs — no restart needed, on either side. With no matching entry, every gate-family command refuses with exit 3, naming this exact stanza in its own message; an expired entry is named as expired, not silently treated as absent. flowd not running refuses cleanly by name (`systemctl status flowd`; is this uid in `flowd-clients`?) — there is no fallback to any local check. None of this is something the loop's own prompt, environment, or a worker subagent can create or work around: it is entirely the operator's file, on the operator's node.

### Exit codes

`forgectl` and `workctl` mean the same thing by these, and a mutating command's status is the only place a *lost* mutation shows up — the change reported on stdout lives in the process's memory until the save lands.

| code | meaning |
| --- | --- |
| 0 | it worked |
| 1 | `tree-status`: the trunk working tree is dirty. Elsewhere: an import or a load failed |
| 2 | `FORGECTL_CAPS` could not be parsed (includes the retired `gate` token) |
| 3 | `spec`/`plan`/`replan`: the command needs a capability this caller does not hold. Gate-family: the `policy.yaml` beside flowd's `--config` has no matching entry (or it expired) |
| 4 | **the mutation was refused**: another forgectl/workctl process reached those entities first, or the plan checkout had to be restored. Nothing was written over — run the same command again |
| 5 | **the mutation failed**: the store is at a plan format this build must not write, its path is occupied, `local.json` will not parse, or git/the disk said no. Re-running will not help until a human deals with what the message names |
| 128 | `tree-status`: the question does not apply here (not a repo, not forge-managed, a linked worktree, or HEAD off trunk) |

A 4 is the one worth retrying automatically, and the only one. Retrying a 5 loops.

**Do not self-grant `$FORGECTL_CAPS` in reaction to a refusal.** It's trivially self-granted — that's exactly why granting it must be a deliberate, prior decision, not a workaround reached for the moment a gate refuses you. This binds a worker subagent absolutely: it never sets `FORGECTL_CAPS` itself, on any command, for any reason (see "Capability posture" above). It binds the outer loop too, for anything beyond the standing `FORGECTL_CAPS=all` posture it was started with — if a `spec`/`plan`/`replan` command is still refused under that grant, something is wrong (a stale build, a misspelled capability name) and the fix is to find out why, not to add more capabilities. `$FORGECTL_CAPS` was never a way to self-grant gate authority to begin with, and is even less so now: `all` never included it, and `gate` as a token is rejected outright. On a gate-family refusal — from either the outer loop or a worker — there is nothing to self-grant at all: report the refusal (it already names the loaded policy file and the stanza) and hand it to the operator, the same way "outside this command's own loop" advice always applied to `replan`. `$FORGECTL_AGENT` grants nothing — in a refusal it only labels who was refused. It is not inert, though: it is the identity claims are recorded under, so give each worker a distinct one on the command itself (`FORGECTL_AGENT=<name> forgectl claim <id>`) or in its `.claude/settings.json`.
