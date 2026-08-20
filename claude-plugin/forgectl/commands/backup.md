---
description: Push main to origin now, as a manual backup (the normal path is automatic — see the forgectl-workflow skill)
---

Run `git push origin "${FORGECTL_BACKUP_BRANCH:-main}"` in the repo root.

This is the manual escape hatch — after a normal `forgectl merge-feature`, this plugin's hook already pushes automatically, so this command is only for: backing up a long-running feature branch before it's merge-ready, or retrying a push that failed automatically (e.g. no network at merge time). If the push fails, report the actual git error rather than retrying silently.
