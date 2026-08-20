---
description: Use forgectl/fctl as the source of truth for planning and status in a repo that has adopted it instead of GitHub Issues/Projects for task tracking. Covers picking what to work on, recording progress, and merging finished work.
when_to_use: the user asks what to work on next, wants a status/progress summary, wants to plan or add a feature or group, or wants to finish/merge a feature, in a repo that uses forgectl
---

# Working with forgectl

This repo plans and tracks work with `forgectl` (or its short alias `fctl`) instead of GitHub Issues, Projects, or PRs. GitHub is only used as a **backup mirror of the trunk branch** (`fctl show-default-branch` — `main` unless configured otherwise) — there is no PR review step, and features are merged locally.

## Before doing anything else: confirm forgectl is actually in use

Run `git rev-parse --show-toplevel` and check for a `.forgectl.db` file there (the default DB path; a project may override it with `--db`, in which case ask the user or check `git log`/`README` for the actual path). **If there's no forgectl database, this workflow doesn't apply** — don't assume the repo uses forgectl just because this skill loaded, and don't create a `.forgectl.db` unprompted.

## Binary resolution

Prefer `fctl` (the short alias) if it's on `PATH`; otherwise use `forgectl`. Both are the same binary — commands below are written as `fctl <command>` for brevity.

## The loop

1. **Pick work**: `fctl show-ready` to see what's unblocked, or `fctl select-next` to have forgectl pick the single best next feature (plan order + risk). `fctl show-group <id>` and `fctl plan-position <id>` give context on where a feature sits.
2. **Do the work** on the feature's branch (`fctl show-feature <id>` has the branch name, acceptance criteria, and test plan).
3. **Record git/CI reality as it changes** — `fctl set-branch <id> --sha <sha>`, `fctl sync-all <id>` (re-derives status from git + CI). **Never hand-set a feature's status from your own judgment of "I finished it."** forgectl derives readiness from git and CI, not from a model's claim — that's the whole point of using it instead of freeform tracking. If something needs a status nudge that isn't git/CI-derived (e.g. `set-status`), be explicit that you're doing so and why.
4. **Check before merging**: `fctl check-merge-ready <id>` lists every blocking reason (draft branch, missing criteria, CI not green, stale/failing compliance or review, not mergeable, …). Don't merge past a reason you haven't actually resolved.
5. **Merge**: `fctl merge-feature <id>`. This does a local `git merge --no-ff` into the configured trunk branch (`fctl show-default-branch`) and deletes the feature branch — it does **not** push anywhere.

## Backup pushes are automatic — don't do them yourself

This plugin's hook pushes the trunk branch to `origin` automatically right after `merge-feature` runs, so `origin` stays a mirror of local work. **Don't run `git push` yourself after a merge** — it's redundant with the hook and can produce a confusing double-push message. If you genuinely need an out-of-band push (e.g. backing up a long-running feature branch before it's ready to merge), say so and use `/forgectl:backup`, or push the specific branch explicitly rather than assuming it's called `main`.

## No PRs, no GitHub-side review

Don't propose opening a pull request, requesting a GitHub review, or waiting on GitHub status checks as a gate — none of that is part of this workflow. CI and review gates are whatever `fctl check-merge-ready` reports, evaluated locally.

## Explicit commands

For direct control instead of conversational flow, this plugin also provides `/forgectl:status`, `/forgectl:next [feature-id]`, `/forgectl:done <feature-id>`, and `/forgectl:backup`.

## Planning new work

To add work rather than pick it up: `fctl add-feature <id> <problem> <branch>`, `fctl add-group <id> --name <name> --goal <goal>` (a group's children can be features or other groups — see `fctl show-group`/`fctl list-groups` for the current tree), `fctl group-add-feature <group> <feature>`, `fctl group-add-child <parent> <child>` to nest groups. `fctl validate-feature <id>` and `fctl audit-groups` catch missing metadata before it becomes a problem later.
