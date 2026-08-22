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
/plugin marketplace add /path/to/superfield/mini
/plugin install forgectl@superfield-forgectl
```
Note: this **copies** the plugin into `~/.claude/plugins/cache/` at install time — it does not run in place. After editing anything under `claude-plugin/forgectl/`, run `/plugin marketplace update superfield-forgectl` to pick the changes up; editing the source alone has no effect on an already-installed copy.

**Try it for one session without installing anything** (always reflects the current files, no update step needed):
```
claude --plugin-dir claude-plugin/forgectl
```

Either way, the repo you run Claude Code in needs a forgectl plan store — the sibling `<repo-root>.plan` directory, created by the first mutating `fctl` command (see the root `architecture.md` for how `forgectl` itself is used) — and an `origin` git remote for `merge-feature`'s automatic push to have somewhere to go.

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
