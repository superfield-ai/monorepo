---
description: Show forgectl status — features, groups, and what's ready to work on
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `<repo-root>/target/release/forgectl` (`git rev-parse --show-toplevel`), otherwise `<repo-root>/target/release/fctl`, otherwise `forgectl` on `PATH`, otherwise `fctl` on `PATH` — never `target/debug`, which is the build being edited. `fctl` is `forgectl`'s retired short name, kept here only as a fallback for a binary nobody has rebuilt yet. If none resolves, say so and name those as the fix — don't guess at a path. *Building* the binary is the operator's job, not this plugin's.

Run `<bin> show-plan`. One command gives the done/ready counts, group completion, the next feature, everything ready now with its risk, and the whole group tree — present it rather than re-deriving any of it. If nothing is ready, run `<bin> idle-work` to explain what's blocking progress instead of just reporting an empty list.

`show-plan` reports how many trunk paths are uncommitted but not which; if it reports any, run `<bin> check-clean` for the actual paths and include them, then point at `/forgectl:capture`. A status report that shows a tidy plan while real work sits unsaved is the thing this is meant to prevent.

If the repo has no plan store — no `plan.yaml` in the `<repo-root>.plan` directory beside it, which is also what `<bin> tree-status --porcelain` reports as `reason no-database` — say so plainly and stop. Don't guess at project status from other sources, and don't create a plan to have something to report.
