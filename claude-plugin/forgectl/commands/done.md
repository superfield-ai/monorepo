---
description: Sync, check merge-readiness, and merge a forgectl feature into the trunk branch
argument-hint: <feature-id>
---

Resolve the binary in this order, first hit wins: `$FORGECTL_BIN`, `<repo-root>/target/debug/fctl`, `<repo-root>/target/release/fctl`, `fctl` on `PATH`, `forgectl` on `PATH` — where `<repo-root>` is `git rev-parse --show-toplevel`. The repo-local cargo build deliberately wins over `PATH`: when working *on* forgectl, that's the build under test. Require a feature id in `$ARGUMENTS` — if it's missing, ask for one rather than guessing which feature is meant.

0. Run `<bin> check-clean`. Merging with work stranded in the trunk working tree means the merge commit lands on top of edits nothing tracks; capture them first with `/forgectl:capture`.
1. Run `<bin> sync-all $ARGUMENTS` to refresh git/CI/compliance/review state from reality.
2. Run `<bin> check-merge-ready $ARGUMENTS`.
3. If it reports ready: run `<bin> merge-feature $ARGUMENTS`. Don't push *after the merge* — `merge-feature` itself pushes the trunk branch to `origin` automatically once the local merge succeeds (skip this by passing `--no-push` beforehand, not by pushing again after). It only pushes as a side effect of an actual merge; at any other time pushing is yours to do.
4. If it reports NOT ready: list the exact blocking reasons it printed and stop. Don't force the merge, and don't silently "fix" a reason by hand-setting feature state — resolve the actual underlying issue (missing criteria, CI, compliance, review, rebase) and re-run this command.
