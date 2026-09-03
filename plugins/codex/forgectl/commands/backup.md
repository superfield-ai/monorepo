---
description: Push the trunk branch to origin now, as a manual backup (the normal path is automatic — see the /forgectl:demo-loop command's binary-resolution rules)
argument-hint: [branch]
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `<repo-root>/target/release/forgectl` (`git rev-parse --show-toplevel`), otherwise `forgectl` on `PATH` — never `target/debug`, which is the build being edited. `forgectl` used to also answer to a short name, `fctl`, now retired; an operator with an old `fctl` still on PATH, or `$FORGECTL_BIN` pointing at one, needs to reinstall or rebuild so a `forgectl` binary exists at one of these positions instead. If none resolves, say so and name those as the fix — don't guess at a path. *Building* the binary is the operator's job, not this plugin's. Run `<bin> backup` from the repo root, or `<bin> backup $ARGUMENTS` if a branch was named. It resolves the configured trunk itself and pushes it to `origin` — don't run `git` yourself, and don't ask any other command what the trunk is called.

This is the manual escape hatch — after a normal `forgectl merge-feature`, `merge-feature` itself already pushes trunk automatically (unless it was run with `--no-push`), so this command is only for: backing up a long-running feature branch before it's merge-ready (name it as the argument), or retrying a push that failed automatically (e.g. no network at merge time). `forgectl backup` exits non-zero when nothing was pushed and prints git's own error on stderr; report that error as it stands rather than retrying silently.

`$FORGECTL_BACKUP_BRANCH` no longer does anything — the branch argument replaces it, and `--trunk`/`$FORGECTL_TRUNK` is what changes which branch counts as the trunk. If someone has it set, tell them to pass the branch instead.
