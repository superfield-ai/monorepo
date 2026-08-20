# forgectl Claude Code plugin (private)

**Not published to any marketplace.** This is a private plugin for repos that use `forgectl`/`fctl` (from this repo) as their local task-planning tool instead of GitHub Issues/Projects, and push directly to `main` on GitHub purely as a backup mirror — no PR review workflow.

It bundles:

- **A skill** (`skills/forgectl-workflow`) that teaches Claude to use `forgectl` as the source of truth for "what should I work on", to record progress via `sync-all`/`set-branch` rather than guessing, to check `check-merge-ready` before merging, and to not propose a PR-based workflow.
- **Commands**: `/forgectl:status`, `/forgectl:next [feature-id]`, `/forgectl:done <feature-id>`, `/forgectl:backup`.
- **A hook** that automatically pushes `main` to `origin` right after any Bash command matching `forgectl merge-feature`/`fctl merge-feature` succeeds as a *process* — see `scripts/backup-push.sh` for why it always attempts the push rather than trying to detect whether the merge actually happened (short version: the push is idempotent, so it doesn't need to).

## Installing

This plugin isn't listed anywhere — point Claude Code at the directory directly.

**Try it for one session:**
```
claude --plugin-dir claude-plugin/forgectl
```

**Install a persistent personal copy** (survives across sessions, doesn't require the flag every time):
```
claude plugin init forgectl
# then copy this directory's contents into the created
# ~/.claude/skills/forgectl/ directory, replacing the scaffold
```

Either way, the repo you run Claude Code in needs a `.forgectl.db` (see the root `architecture.md` for how `forgectl` itself is used) and a `origin` git remote for the backup push to have somewhere to go.

## Scope

- Only covers the "forgectl alone" workflow — a `workctl`-supervised loop shells out to `forgectl merge-feature` as a subprocess of `workctl` itself, which is invisible to this plugin's hook (the hook only sees Bash commands Claude runs directly).
- The backup push targets `main` by default, matching `forgectl merge-feature`'s own hardcoded merge target — override with `FORGECTL_BACKUP_BRANCH` if a repo's trunk is named differently (this repo's own trunk, for example, is `master`, not `main`).
