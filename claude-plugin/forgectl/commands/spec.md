---
description: Add or update the spec (criteria, test plan, handoff, risk, touchpoints) on an existing forgectl feature
argument-hint: <feature-id>
---

Resolve the binary in this order, first hit wins: `$FORGECTL_BIN`, `<repo-root>/target/debug/fctl`, `<repo-root>/target/release/fctl`, `fctl` on `PATH`, `forgectl` on `PATH` — where `<repo-root>` is `git rev-parse --show-toplevel`. The repo-local cargo build deliberately wins over `PATH`: when working *on* forgectl, that's the build under test.

Spec edits need the `spec` capability, which is granted by default.

Require a feature id in `$ARGUMENTS` — if it's missing, ask rather than guessing which feature is meant.

1. **Read the current spec first**: `<bin> show-feature $ARGUMENTS`. Never overwrite a field you haven't read — every setter below replaces the whole field, so a partial `set-criteria` silently drops the criteria you didn't repeat.
2. **Apply only the fields that are actually changing**:
   - `<bin> set-criteria <id> --criterion "..." --criterion "..."` — repeat the flag per criterion (a comma inside a criterion would otherwise split it)
   - `<bin> set-test-plan <id> --step "..." --step "..."` — same repeat-per-value rule
   - `<bin> set-handoff <id> "<text>"`
   - `<bin> set-risk <id> <1-10>`, `<bin> set-kind <id> <kind>`
   - `<bin> set-touchpoints <id> <comma,separated>`, `<bin> set-test-surfaces <id> <comma,separated>`
   - `<bin> set-spec-quality <id> <quality|none>`
3. **Re-validate**: `<bin> validate-feature <id>`, and report the result.

Two things this command must not do:

- **Don't set status.** `set-status` isn't a spec field, and forgectl derives readiness from git and CI on purpose. Use `<bin> sync-all <id>` to refresh state from reality.
- **Don't touch dependencies, groups, or parallelism.** Those reshape the plan, not the spec, and are gated behind `replan` — use `/forgectl:replan`.
