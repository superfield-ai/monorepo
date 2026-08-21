# forgectl Claude Code plugin (private)

**Not published to any public marketplace** — discovered only through this repo's own private local marketplace (see Installing below). This is a plugin for repos that use `forgectl`/`fctl` (from this repo) as their local task-planning tool instead of GitHub Issues/Projects, and push directly to the trunk branch on GitHub purely as a backup mirror — no PR review workflow.

It bundles:

- **A skill** (`skills/forgectl-workflow`) that teaches Claude to use `forgectl` as the source of truth for "what should I work on", to record progress via `sync-all`/`set-branch` rather than guessing, to check `check-merge-ready` before merging, and to not propose a PR-based workflow.
- **Commands**: `/forgectl:status`, `/forgectl:next [feature-id]`, `/forgectl:add <id> [problem]`, `/forgectl:spec <id>`, `/forgectl:replan [change]`, `/forgectl:capture <id>`, `/forgectl:done <feature-id>`, `/forgectl:backup`.
- **A backup-push hook** (`PostToolUse`) that pushes the configured trunk branch to `origin` right after any Bash command matching `forgectl merge-feature`/`fctl merge-feature` succeeds as a *process* — see `scripts/backup-push.sh` for why it always attempts the push rather than trying to detect whether the merge actually happened (short version: the push is idempotent, so it doesn't need to). It mirrors **trunk commits, and only those**: an unmerged feature branch, and the `.forgectl.db` plan file itself (gitignored by design), are not covered by it.
- **A trunk-hygiene hook** (`Stop`) that won't let a session end silently with work stranded in the trunk working tree. It runs `fctl check-clean` and, when trunk is dirty, asks Claude to `fctl capture` it first — the case forgectl's own loop has no route for, since `merge-feature` merges a branch and never commits a working tree. Like the backup hook it never fails the session: it declines via the Stop hook's JSON channel and always exits 0, so a misconfigured or unrecognised setup is a no-op rather than a wedged session. See `scripts/trunk-clean-check.sh`.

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

Either way, the repo you run Claude Code in needs a `.forgectl.db` (see the root `architecture.md` for how `forgectl` itself is used) and an `origin` git remote for the backup push to have somewhere to go.

## Finding the binary

Every command resolves `fctl` the same way, first hit wins:

1. `$FORGECTL_BIN`
2. `<repo-root>/target/debug/fctl`
3. `<repo-root>/target/release/fctl`
4. `fctl` on `PATH`
5. `forgectl` on `PATH`

The repo-local cargo build outranks `PATH` on purpose. When the repo you're in *is* forgectl, `target/debug/fctl` is the build under test, and running a stale installed copy would silently exercise the wrong binary — while remembering to `cargo install` after every change is exactly the step that gets forgotten. In any other repo those paths don't exist and resolution falls through to `PATH` as normal.

## Replanning is capability-gated

`/forgectl:replan` covers the commands that re-wire the DAG — dependency edges, group nesting, parallelism, `bump`/`bump-now`. `fctl` refuses those unless the caller holds the `replan` capability, and it is **not** granted by default: an agent handed one feature to implement shouldn't be able to reorder the plan it was handed a slice of.

Grant it for a single command, deliberately:

```
FORGECTL_CAPS=all fctl add-dependency f12 --depends-on f7
```

`fctl show-capabilities` reports what the current caller holds. The full model — `spec`/`plan`/`replan`, the three states of `FORGECTL_CAPS`, and why this is a guardrail rather than a security boundary — is documented under *Capabilities* in the root `architecture.md`. The plugin's own rule is in the skill: **an agent that hits the gate writes up the commands and hands them to the user rather than granting itself the capability.**

## Scope

- Only covers the "forgectl alone" workflow — a `workctl`-supervised loop shells out to `forgectl merge-feature` as a subprocess of `workctl` itself, which is invisible to this plugin's hook (the hook only sees Bash commands Claude runs directly).
- The backup push targets whatever `fctl show-default-branch`/`forgectl show-default-branch` reports (falling back to `main` if neither binary is resolvable, or `$FORGECTL_BACKUP_BRANCH` if explicitly set) — it asks forgectl itself rather than hardcoding a branch name, so it stays correct even though this repo's own trunk is `master`, not `main`.
