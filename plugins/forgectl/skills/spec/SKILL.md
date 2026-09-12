---
name: spec
description: Add or update the spec (problem, criteria, test plan, handoff, risk, touchpoints) on an existing forgectl feature
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `<repo-root>/target/release/forgectl` (`git rev-parse --show-toplevel`), otherwise `forgectl` on `PATH` — never `target/debug`, which is the build being edited. `forgectl` used to also answer to a short name, `fctl`, now retired; an operator with an old `fctl` still on PATH, or `$FORGECTL_BIN` pointing at one, needs to reinstall or rebuild so a `forgectl` binary exists at one of these positions instead. If none resolves, say so and name those as the fix — don't guess at a path. *Building* the binary is the operator's job, not this plugin's.

Spec edits need the `spec` capability, which is granted by default.

Require a feature id from the invoking request; if it is missing, ask rather than guessing which feature is meant. Use that id wherever `<feature-id>` appears below.

1. **Read the current spec first**: `<bin> show-feature <feature-id>`. Never overwrite a field you haven't read — every setter below replaces the whole field, so a partial `set-criteria` silently drops the criteria you didn't repeat.
2. **Apply only the fields that are actually changing**:
   - `<bin> set-criteria <id> --criterion "..." --criterion "..."` — repeat the flag per criterion (a comma inside a criterion would otherwise split it)
   - `<bin> set-test-plan <id> --step "..." --step "..."` — same repeat-per-value rule
   - `<bin> set-handoff <id> "<text>"`
   - `<bin> set-problem <id> "<text>"` — rewrites the problem statement a feature was created with, for when it has gone false. It refuses a blank one: a problem nothing downstream can read is worse than a stale one, and `add-feature` refuses it too.
   - `<bin> set-risk <id> <1-10>`, `<bin> set-kind <id> <feature|dev-scout|chore>`
   - `<bin> set-touchpoints <id> <comma,separated>`, `<bin> set-test-surfaces <id> <comma,separated>`
   - `<bin> set-spec-quality <id> <quality|none>`
3. **Re-validate**: `<bin> validate-feature <id>`, and report the result.

Two things this command must not do:

- **Don't set status.** `set-status` isn't a spec field, and forgectl derives readiness from git and CI on purpose. Use `<bin> sync-all <id>` to refresh state from reality.
- **Don't touch dependencies, group membership, or parallelism.** Those reshape the plan, not the spec — use the `replan` skill. Not all of them are gated the same way: re-wiring needs `replan`, while putting work *into* a group needs only `plan`, which you already hold. `<bin> show-capabilities` prints which command sits on which side, generated from the gate rather than written out here.
