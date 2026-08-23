# forgectl Claude Code plugin (private)

**Not published to any public marketplace** — discovered only through this repo's own private local marketplace (see Installing below). This is a plugin for repos that use `forgectl`/`fctl` (from this repo) as their local task-planning tool instead of GitHub Issues/Projects, and push directly to the trunk branch on GitHub purely as a backup mirror — no PR review workflow.

It bundles:

- **A skill** (`skills/forgectl-workflow`) that teaches Claude to use `forgectl` as the source of truth for "what should I work on", to record progress via `sync-all`/`set-branch` rather than guessing, to check `check-merge-ready` before merging, and to not propose a PR-based workflow.
- **Commands**: `/forgectl:status`, `/forgectl:next [feature-id]`, `/forgectl:add <id> [problem]`, `/forgectl:spec <id>`, `/forgectl:replan [change]`, `/forgectl:capture <id>`, `/forgectl:done <feature-id>`, `/forgectl:backup`.
- **An automatic trunk push**, built into `merge-feature` itself: right after a successful merge (with an `origin` remote configured), `fctl merge-feature <id>` pushes the trunk branch to `origin`. This lives in the binary rather than a plugin hook, so it fires for every caller — Claude Code, a `workctl`-supervised loop, a bare shell — not just Bash commands Claude runs directly. `--no-push` keeps a merge fully local. It mirrors **trunk commits, and only those**: an unmerged feature branch, and the plan store itself (a sibling git repository with its own history, outside this one), are not covered by it.
- **A trunk-hygiene hook** (`Stop`) that won't let a session end silently with work stranded in the trunk working tree. It runs `fctl check-clean` and, when trunk is dirty, asks Claude to `fctl capture` it first — the case forgectl's own loop has no route for, since `merge-feature` merges a branch and never commits a working tree. It never fails the session: it declines via the Stop hook's JSON channel and always exits 0, so a misconfigured or unrecognised setup is a no-op rather than a wedged session. See `scripts/trunk-clean-check.sh`.

## Installing

This plugin isn't listed anywhere — it's discovered through a private local marketplace that lives in this same repo (`.claude-plugin/marketplace.json` at the repo root, named `superfield-forgectl`), not published anywhere.

**Persistent (recommended)** — one-time setup, survives across sessions on this machine:
```
/plugin marketplace add /path/to/superfield/ctl
/plugin install forgectl@superfield-forgectl
```
Note: this **copies** the plugin into `~/.claude/plugins/cache/` at install time — it does not run in place. Editing the source has no effect on an already-installed copy, and picking the edits up takes more than one step. Read *Version-keyed cache* below before you change anything under `claude-plugin/forgectl/`.

**Try it for one session without installing anything** (always reflects the current files, no cache and no refresh step):
```
claude --plugin-dir claude-plugin/forgectl
```

This is the honest way to test a plugin edit. The installed copy is a snapshot; `--plugin-dir` reads the files you are actually editing.

Either way, the repo you run Claude Code in needs a forgectl plan store — the sibling `<repo-root>.plan` directory, created by the first mutating `fctl` command (see the root `architecture.md` for how `forgectl` itself is used) — and an `origin` git remote for `merge-feature`'s automatic push to have somewhere to go.

## Version-keyed cache

An installed plugin is served from

```
~/.claude/plugins/cache/<marketplace>/<plugin>/<version>/
```

— for this one, `~/.claude/plugins/cache/superfield-forgectl/forgectl/0.8.0/`. The last path segment is the `version` field in `.claude-plugin/plugin.json`, and the directory is a byte-exact frozen copy of `claude-plugin/forgectl/` as it stood when that version was installed. **A local marketplace changes none of this.** The marketplace is read in place from the repo, which makes it easy to assume the plugin is too; it isn't, and that gap is the whole trap.

So: **editing plugin content without bumping the version leaves the cache serving the old copy, forever.** There is no staleness detection to lose a race with — the version is the only key, and if it hasn't moved there is nothing for a refresh to replace. Your source is correct, your session is running something else, and nothing anywhere reports a discrepancy.

That cost two bugs before anyone worked out they were one bug. A `PostToolUse` hook kept invoking `scripts/backup-push.sh` for 21 hours and 682 failed firings after that script was deleted from source, because the deleting commit didn't bump the version; and `/forgectl:next` served content predating the same session's edits to `commands/next.md`, because those edits didn't either. One stale directory, one symptom that looked like a hook bug and one that looked like a command bug.

**The bump is enforced, not remembered.** `scripts/check-plugin-version.sh` fails CI when a change touches `claude-plugin/` without moving `version` in `plugin.json`. Run it by hand against any two revisions — `scripts/check-plugin-version.sh HEAD~1` — if you want the answer before pushing.

### Forcing a refresh

Bumping the version is necessary but, on the evidence, **not sufficient on its own**. Do all of this:

```
/plugin marketplace add /path/to/superfield/ctl   # if the registered path is stale, see below
/plugin marketplace update superfield-forgectl
/plugin install forgectl@superfield-forgectl      # reinstall, to materialise the new version
/reload-plugins                                   # required for hooks; see below
```

Then confirm it actually took, rather than trusting that it did:

```
diff -rq ~/.claude/plugins/cache/superfield-forgectl/forgectl/<new-version>/ \
         claude-plugin/forgectl/
```

Silence means the installed plugin is the source. Anything else means you are still running the snapshot.

Three things that will waste your time otherwise:

- **The registered marketplace path can be dead.** `~/.claude/plugins/known_marketplaces.json` records the absolute directory you first added, and this repo was renamed `mini` → `ctl` — an `update` against the old path cannot succeed, and the cache stays frozen at whatever it last held. Re-`add` at the current path first.
- **Commands and skills pick the new cache up almost immediately; hooks do not.** Observed on the one turnover in the logs: the skill listing reflected the new version within three seconds, while the stale hook went on firing for another two and a half minutes and stopped only at an explicit `/reload-plugins`. Treat a reload (or a session restart) as mandatory whenever hooks changed.
- **A version bump alone was never observed to turn the cache over.** Seven bumps — 0.2.0 through 0.4.2, then 0.6.x and 0.7.x — left no cache directory behind at all; the one turnover on record happened eleven seconds after someone opened `/plugin` interactively, and jumped straight from 0.1.0 to 0.5.0, skipping every version in between.

**What is not settled:** that last point is read off install timestamps and logs, not from a controlled experiment. Which specific action inside the `/plugin` UI did the work — the marketplace update, the reinstall, or an "update available" prompt — is unknown, and so is whether a refresh would have worked *without* the preceding bump. The procedure above is deliberately belt-and-braces for that reason. If you run the experiment properly, replace this paragraph with what you find.

## Finding the binary

Every command resolves `fctl` the same way, first hit wins:

1. `$FORGECTL_BIN`
2. `<repo-root>/target/release/fctl`
3. `fctl` on `PATH`
4. `forgectl` on `PATH`

**The plugin builds nothing.** Producing a binary is the operator's job; the plugin only finds one that already exists.

Entry 2 is a probe, not an assumption. In a repo that isn't Rust the path simply doesn't exist and resolution falls through at no cost — but in the one repo that *is* forgectl it means dogfooding works with nothing exported and nothing installed, which is where this plugin is used hardest.

`target/debug` is excluded at every position, deliberately. The plugin used to prefer it so that working *on* forgectl automatically exercised local changes; that made the tool driving the workflow the same tool being edited, so a broken build took the plugin down with it and left no way to recover. A release build is one someone had to decide was good enough — the same convenience without that failure mode.

## Replanning is capability-gated

`/forgectl:replan` covers the commands that re-wire the DAG — dependency edges, group nesting, parallelism, `bump`/`bump-now`. `fctl` refuses those unless the caller holds the `replan` capability, and it is **not** granted by default: an agent handed one feature to implement shouldn't be able to reorder the plan it was handed a slice of.

Grant it for a single command, deliberately:

```
FORGECTL_CAPS=all fctl add-dependency f12 --depends-on f7
```

`fctl show-capabilities` reports what the current caller holds. The full model — `spec`/`plan`/`replan`, the three states of `FORGECTL_CAPS`, and why this is a guardrail rather than a security boundary — is documented under *Capabilities* in the root `architecture.md`. The plugin's own rule is in the skill: **an agent that hits the gate writes up the commands and hands them to the user rather than granting itself the capability.**

## Scope

- The automatic push targets whatever `fctl show-default-branch`/`forgectl show-default-branch` would report — `merge-feature` asks its own database for the configured trunk rather than hardcoding a branch name, so it stays correct whatever a project calls its trunk.
