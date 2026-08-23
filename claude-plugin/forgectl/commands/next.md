---
description: Pick the next feature to work on via forgectl, or show details for a specific one
argument-hint: [feature-id]
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `<repo-root>/target/release/fctl` (`git rev-parse --show-toplevel`), otherwise `fctl` on `PATH`, otherwise `forgectl` on `PATH` — never `target/debug`, which is the build being edited. If none resolves, say so and name those as the fix — don't guess at a path. *Building* the binary is the operator's job, not this plugin's.

Nothing in this command is capability-gated, but the work it hands you may be, so know the gates before you hit one — `<bin> show-capabilities` prints what this caller holds. Writing a spec (`set-criteria`, `set-test-plan`, `set-handoff`, `set-kind`, `set-risk`, `set-spec-quality`, `set-touchpoints`, `set-test-surfaces`) needs `spec`; creating one (`add-feature`, `add-group`, `group-add-feature`, `group-add-child`, `adhoc-start`, `capture`, `set-group-serialization-reason`) needs `plan`; both are granted by default. Re-wiring the DAG — `add-dependency`/`remove-dependency`, the `group-*`/`set-group-*` wiring commands, `set-parallel-safe`, `set-parallel-group`, `add-parallel-group`/`remove-parallel-group`, `bump`, `bump-now`, `clear-bump-now`, `adhoc-integrate` — needs `replan`, which is **not**; write those commands up for the user instead of granting them to yourself. Recording reality (`sync-*`, `run-ci`, `set-branch`, `set-ci`, `ensure-worktree`, `merge-feature`) is never gated.

First run `<bin> check-clean`. If it reports uncommitted paths, say so before selecting anything and offer `/forgectl:capture` — `select-next` refuses on a dirty trunk, and its refusal is the answer to report rather than something to work around with `--allow-dirty`.

Export a `FORGECTL_AGENT` naming you before you claim anything. It is the identity a claim is recorded under, and it is read once from the environment when the binary starts, so set it before the first claiming call rather than partway through.

If `$ARGUMENTS` is empty: run `<bin> select-next --claim` and report the chosen feature (id, problem, risk) plus its plan position. `--claim` records you as the one taking the feature (`claimed_by`/`claimed_at`) and advances it to `in-progress` if it hasn't started yet. A claim excludes only a caller whose identity *differs* from the one holding it — and with `$FORGECTL_AGENT` unset every caller resolves to the same `unidentified`, so two unset sessions are one caller to forgectl and the second is handed the feature the first just claimed. The lease runs 4 hours from `claimed_at`, is refreshed only by claiming again, and nothing else ever releases it. Leave `--claim` off only if you're just looking, not about to start work.

If `$ARGUMENTS` names a feature id: run `<bin> show-feature $ARGUMENTS` and `<bin> plan-position $ARGUMENTS` and report both — this is "show me this specific feature," not a fresh selection.

If forgectl reports nothing ready either way, run `<bin> idle-work` and explain what's blocking.
