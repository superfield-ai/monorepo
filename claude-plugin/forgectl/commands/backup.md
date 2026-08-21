---
description: Push the trunk branch to origin now, as a manual backup (the normal path is automatic — see the forgectl-workflow skill)
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `<repo-root>/target/release/fctl` (`git rev-parse --show-toplevel`), otherwise `fctl` on `PATH`, otherwise `forgectl` on `PATH` — never `target/debug`, which is the build being edited. If none resolves, say so and name those as the fix — don't guess at a path. *Building* the binary is the operator's job, not this plugin's. Run `<bin> show-default-branch` to get the configured trunk (falls back to `main` if never set), then `git push origin <that-branch>` in the repo root. `$FORGECTL_BACKUP_BRANCH`, if set in the environment, overrides this — use it instead if present.

This is the manual escape hatch — after a normal `forgectl merge-feature`, `merge-feature` itself already pushes trunk automatically (unless it was run with `--no-push`), so this command is only for: backing up a long-running feature branch before it's merge-ready, or retrying a push that failed automatically (e.g. no network at merge time). If the push fails, report the actual git error rather than retrying silently.
