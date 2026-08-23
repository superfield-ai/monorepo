---
description: Push the trunk branch to origin now, as a manual backup (the normal path is automatic — see the forgectl-workflow skill)
argument-hint: [branch]
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `<repo-root>/target/release/fctl` (`git rev-parse --show-toplevel`), otherwise `fctl` on `PATH`, otherwise `forgectl` on `PATH` — never `target/debug`, which is the build being edited. If none resolves, say so and name those as the fix — don't guess at a path. *Building* the binary is the operator's job, not this plugin's. Run `<bin> backup` from the repo root, or `<bin> backup $ARGUMENTS` if a branch was named. It resolves the configured trunk itself and pushes it to `origin` — don't run `git` yourself, and don't ask any other command what the trunk is called.

This is the manual escape hatch — after a normal `forgectl merge-feature`, `merge-feature` itself already pushes trunk automatically (unless it was run with `--no-push`), so this command is only for: backing up a long-running feature branch before it's merge-ready (name it as the argument), or retrying a push that failed automatically (e.g. no network at merge time). `fctl backup` exits non-zero when nothing was pushed and prints git's own error on stderr; report that error as it stands rather than retrying silently.

`$FORGECTL_BACKUP_BRANCH` no longer does anything — the branch argument replaces it, and `--trunk`/`$FORGECTL_TRUNK` is what changes which branch counts as the trunk. If someone has it set, tell them to pass the branch instead.
