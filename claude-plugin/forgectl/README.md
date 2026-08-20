# forgectl Claude Code plugin (private)

**Not published to any public marketplace** — discovered only through this repo's own private local marketplace (see Installing below). This is a plugin for repos that use `forgectl`/`fctl` (from this repo) as their local task-planning tool instead of GitHub Issues/Projects, and push directly to the trunk branch on GitHub purely as a backup mirror — no PR review workflow.

It bundles:

- **A skill** (`skills/forgectl-workflow`) that teaches Claude to use `forgectl` as the source of truth for "what should I work on", to record progress via `sync-all`/`set-branch` rather than guessing, to check `check-merge-ready` before merging, and to not propose a PR-based workflow.
- **Commands**: `/forgectl:status`, `/forgectl:next [feature-id]`, `/forgectl:done <feature-id>`, `/forgectl:backup`.
- **A hook** that automatically pushes the configured trunk branch to `origin` right after any Bash command matching `forgectl merge-feature`/`fctl merge-feature` succeeds as a *process* — see `scripts/backup-push.sh` for why it always attempts the push rather than trying to detect whether the merge actually happened (short version: the push is idempotent, so it doesn't need to).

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

## Scope

- Only covers the "forgectl alone" workflow — a `workctl`-supervised loop shells out to `forgectl merge-feature` as a subprocess of `workctl` itself, which is invisible to this plugin's hook (the hook only sees Bash commands Claude runs directly).
- The backup push targets whatever `fctl show-default-branch`/`forgectl show-default-branch` reports (falling back to `main` if neither binary is resolvable, or `$FORGECTL_BACKUP_BRANCH` if explicitly set) — it asks forgectl itself rather than hardcoding a branch name, so it stays correct even though this repo's own trunk is `master`, not `main`.
