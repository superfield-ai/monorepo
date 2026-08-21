---
description: Push the trunk branch to origin now, as a manual backup (the normal path is automatic — see the forgectl-workflow skill)
---

Resolve the binary in this order, first hit wins: `$FORGECTL_BIN`, `<repo-root>/target/debug/fctl`, `<repo-root>/target/release/fctl`, `fctl` on `PATH`, `forgectl` on `PATH` — where `<repo-root>` is `git rev-parse --show-toplevel`. The repo-local cargo build deliberately wins over `PATH`: when working *on* forgectl, that's the build under test. Run `<bin> show-default-branch` to get the configured trunk (falls back to `main` if never set), then `git push origin <that-branch>` in the repo root. `$FORGECTL_BACKUP_BRANCH`, if set in the environment, overrides this — use it instead if present.

This is the manual escape hatch — after a normal `forgectl merge-feature`, `merge-feature` itself already pushes trunk automatically (unless it was run with `--no-push`), so this command is only for: backing up a long-running feature branch before it's merge-ready, or retrying a push that failed automatically (e.g. no network at merge time). If the push fails, report the actual git error rather than retrying silently.
