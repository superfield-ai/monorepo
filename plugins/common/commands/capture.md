---
description: Commit uncommitted trunk work onto a feature branch and register it in the forgectl ledger
argument-hint: <feature-id> [-- <paths>]
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `<repo-root>/target/release/forgectl` (`git rev-parse --show-toplevel`), otherwise `forgectl` on `PATH` — never `target/debug`, which is the build being edited. `forgectl` used to also answer to a short name, `fctl`, now retired; an operator with an old `fctl` still on PATH, or `$FORGECTL_BIN` pointing at one, needs to reinstall or rebuild so a `forgectl` binary exists at one of these positions instead. If none resolves, say so and name those as the fix — don't guess at a path. *Building* the binary is the operator's job, not this plugin's.

Capture creates a feature, so it needs the `plan` capability, which is granted by default.

Use this when work exists in the trunk working tree that no feature tracks — the case forgectl otherwise has no route for, since `merge-feature` merges a *branch* and never commits a working tree.

1. **Look before capturing**: `<bin> check-clean` lists the uncommitted paths and names any feature whose declared touchpoints cover them. If a path belongs to a feature that already exists, the work probably belongs on that feature's branch instead — say so rather than inventing a second feature for it.
2. **Decide whether it is one change or several.** A tree holding two unrelated concerns should become two features. `<bin> capture <id> -- <paths>` captures only the paths given and leaves the rest dirty for a second capture. One blob commit spanning unrelated work is the thing to avoid.
3. **Preview**: `<bin> capture <id> --dry-run` prints exactly what would be committed and to which branch, and changes nothing.
4. **Capture**: `<bin> capture <id> -m "<what this work is>"`. The message becomes the commit subject and the feature's problem statement, so write it as a problem statement, not "wip". Add `--push` to mirror the branch to `origin` immediately rather than waiting for a merge.
5. **Report** what it printed: the branch, the commit, and any paths still dirty on trunk.

Capture refuses — without staging or switching anything — when the tree is clean, HEAD is off the configured trunk, the current directory is a linked worktree, a merge/rebase/revert/cherry-pick is in progress, the feature id or branch already exists, or the pathspecs match nothing. Report the refusal as-is; each one names a different thing to fix.

Afterwards the captured feature is adhoc and minimally specced. Give it a real spec with `/forgectl:spec <id>`, and if it belongs to a group, put it there with `<bin> group-add-feature <group> <id>` — that needs only the `plan` capability, which is granted by default. `/forgectl:replan` is for the re-wiring around it: dependencies, parallelism, taking it back out again.
