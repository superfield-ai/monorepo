---
description: Sync, check merge-readiness, and merge a forgectl feature into the trunk branch
argument-hint: <feature-id>
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `<repo-root>/target/release/fctl` (`git rev-parse --show-toplevel`), otherwise `fctl` on `PATH`, otherwise `forgectl` on `PATH` — never `target/debug`, which is the build being edited. If none resolves, say so and name those as the fix — don't guess at a path. *Building* the binary is the operator's job, not this plugin's. Require a feature id in `$ARGUMENTS` — if it's missing, ask for one rather than guessing which feature is meant.

0. Run `<bin> check-clean`. Merging with work stranded in the trunk working tree means the merge commit lands on top of edits nothing tracks; capture them first with `/forgectl:capture`.
1. Run `<bin> sync-all $ARGUMENTS` to refresh git/CI/review state from reality.
2. Run `<bin> check-merge-ready $ARGUMENTS`.
3. If it reports ready: run `<bin> merge-feature $ARGUMENTS`. Don't push *after the merge* — `merge-feature` itself pushes the trunk branch to `origin` automatically once the local merge succeeds (skip this by passing `--no-push` beforehand, not by pushing again after). It only pushes as a side effect of an actual merge; at any other time pushing is yours to do.
4. If it reports NOT ready: list the exact blocking reasons it printed and stop. Don't force the merge, and don't silently "fix" a reason by hand-setting feature state — resolve the actual underlying issue (missing criteria, CI, compliance, review, rebase) and re-run this command.
