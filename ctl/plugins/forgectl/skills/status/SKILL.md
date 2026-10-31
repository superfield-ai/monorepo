---
name: status
description: Show forgectl status — features, groups, and what's ready to work on
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `forgectl` on `PATH` — never a build under `<repo-root>/target/`, which is work in progress, not an installed release. `forgectl` used to also answer to a short name, `fctl`, now retired; an operator with an old `fctl` still on PATH, or `$FORGECTL_BIN` pointing at one, needs to reinstall so a `forgectl` binary exists at one of these positions instead. If none resolves, say so and name those as the fix — don't guess at a path. *Building* the binary is the operator's job, not this plugin's.

Run `<bin> show`. One command gives the ready, unblocked-but-claimed, blocked and done counts, everything ready now in pick order with its risk, and the tree of incomplete groups — present it rather than re-deriving any of it. Run `<bin> next` for the single next feature. If nothing is ready, run `<bin> show --blocked` to explain what's blocking progress instead of just reporting an empty list.

`show` reports how many trunk paths are uncommitted but not which; if it reports any, run `<bin> check-clean` for the actual paths and include them, then point at the `capture` skill. A status report that shows a tidy plan while real work sits unsaved is the thing this is meant to prevent.

If the repo has no plan store — no `plan.yaml` in the `<repo-root>.plan` directory beside it, which is also what `<bin> tree-status --porcelain` reports as `reason no-database` — say so plainly and stop. Don't guess at project status from other sources, and don't create a plan to have something to report.
