---
description: Pick the next feature to work on via forgectl, or show details for a specific one
argument-hint: [feature-id]
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `fctl` on `PATH`, otherwise `forgectl` on `PATH`. If none resolves, say so and name those two as the fix — don't guess at a path. Building or choosing which build to use is the operator's job, not this plugin's.

First run `<bin> check-clean`. If it reports uncommitted paths, say so before selecting anything and offer `/forgectl:capture` — `select-next` refuses on a dirty trunk, and its refusal is the answer to report rather than something to work around with `--allow-dirty`.

If `$ARGUMENTS` is empty: run `<bin> select-next --claim` and report the chosen feature (id, problem, risk) plus its plan position. `--claim` records you as the one taking the feature (`claimed_by`/`claimed_at`) and advances it to `in-progress` if it hasn't started yet, so a concurrent session isn't handed the same feature — leave it off only if you're just looking, not about to start work.

If `$ARGUMENTS` names a feature id: run `<bin> show-feature $ARGUMENTS` and `<bin> plan-position $ARGUMENTS` and report both — this is "show me this specific feature," not a fresh selection.

If forgectl reports nothing ready either way, run `<bin> idle-work` and explain what's blocking.
