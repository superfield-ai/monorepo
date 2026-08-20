---
description: Sync, check merge-readiness, and merge a forgectl feature into the trunk branch
argument-hint: <feature-id>
---

Resolve the binary: use `fctl` if it's on `PATH`, otherwise `forgectl`. Require a feature id in `$ARGUMENTS` — if it's missing, ask for one rather than guessing which feature is meant.

1. Run `<bin> sync-all $ARGUMENTS` to refresh git/CI/compliance/review state from reality.
2. Run `<bin> check-merge-ready $ARGUMENTS`.
3. If it reports ready: run `<bin> merge-feature $ARGUMENTS`. Don't push anything yourself afterward — this plugin's hook pushes the trunk branch to `origin` automatically once the merge command runs.
4. If it reports NOT ready: list the exact blocking reasons it printed and stop. Don't force the merge, and don't silently "fix" a reason by hand-setting feature state — resolve the actual underlying issue (missing criteria, CI, compliance, review, rebase) and re-run this command.
