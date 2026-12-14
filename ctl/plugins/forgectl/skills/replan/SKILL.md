---
name: replan
description: Inspect or reorganize the feature DAG — dependencies, parallelism, ordering, moving work between groups
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `forgectl` on `PATH` — never a build under `<repo-root>/target/`, which is work in progress, not an installed release. `forgectl` used to also answer to a short name, `fctl`, now retired; an operator with an old `fctl` still on PATH, or `$FORGECTL_BIN` pointing at one, needs to reinstall so a `forgectl` binary exists at one of these positions instead. If none resolves, say so and name those as the fix — don't guess at a path. *Building* the binary is the operator's job, not this plugin's.

## Reorganizing is not gated, so ask first

forgectl gates none of the commands below: its capability families were removed on 4 November 2026. That makes the rule a matter of conduct rather than enforcement. An agent handed one feature to implement must not quietly reorder the DAG it was handed a slice of.

- **If the user asked you to reorganize the plan**: proceed, but still show the plan before applying it (below).
- **Otherwise**: you may do the whole read-only half of this command — read the DAG, diagnose the problem, and write up the exact commands you would run. Then **stop and hand that plan to the user.**

## Read before you write

Reorganization is the highest-blast-radius thing forgectl can do — it changes what every other agent picks up next. Build the picture first:

- `<bin> show-waterfall` — the current execution order
- `<bin> list-groups` and `<bin> show-group <id>` — the group tree and dependencies
- `<bin> show --ready` — what is unblocked and unclaimed right now (`--include-claimed` adds what others hold)
- `<bin> plan-position <id>` — where a specific feature sits
- `<bin> audit-groups` and `<bin> validate-feature <id>` — existing cycles or missing metadata

## Propose, then apply

State the change as a diff in plain english — which edges are added or removed, which features move, and **what it does to what's ready next** — and get agreement before mutating. "Reorganized the plan" with no before/after is not a reviewable action.

The commands this command runs:

| Intent | Command |
| --- | --- |
| Feature ordering | `add-dependency <feature> --depends-on <dep>` / `remove-dependency` |
| Move a feature between groups | `group-remove-feature <group> <id>` then `group-add-feature <group> <id>` (the add needs only `plan`) |
| Group tree | `group-add-child <parent> <child>` (needs only `plan`) / `group-remove-child` |
| Group ordering | `set-group-depends <group> --depends-on <dep>` / `remove-group-depends` |
| Parallelism | Nothing to set: every feature is presumed parallel safe (owner decisions, 12 November 2026, `ctl/docs/decisions.md`). Record a real ordering with `add-dependency`. The old setters refuse |
| Force ordering | `bump <id>` (earliest group whose deps are closed), `bump-now <id>` (bypass ordering entirely), `clear-bump-now <id>`, `set-priority-rank <id> --rank <n>` (explicit rank among eligible work: lower first, default 0, never bypasses a dependency or a group gate; `next -n N` prints each candidate's bump, rank and tie-break) |
| Milestone barriers | `add-barrier <id> --name <n> --from-group <group>` (snapshots that group's descendant features as a frozen prerequisite set) or `--prerequisite <feature>` repeated, `set-feature-barrier <feature> --barrier <id>` / `remove-feature-barrier`; `show-barrier <id>` and `list-barriers` are read-only. A barrier is a scheduling object: later group edits never change it, and `next -n N` names an unsatisfied barrier as the reason a feature is not ready |
| Land exploration | `adhoc-integrate <id> --group <group>` |
| Scout | `set-group-scout-feature <group> <id>` |
| Put dropped work back | `reopen <id>` (a `wontfix` decision undone) |
| Delete a junk record | `remove-feature <id>` — refused while another feature depends on the id, or a group lists it as a child, names it as its scout feature, or a barrier lists it as a prerequisite; the refusal names the holder |

## Afterwards

Cycles are the failure mode here. `add-dependency` rejects feature cycles inline, but **group cycles are not blocked at mutation time** — they only surface in an audit. So after any group-tree or group-dependency change, run `<bin> audit-groups`, and re-run `<bin> show-waterfall` to confirm the new order is the one you described. Report both.

`remove-feature` deserves one too, in the other direction: it and `remove-parallel-group` are the two commands here that destroy a record rather than unwire one, and `wontfix` is not a substitute for either. `wontfix` is a verdict on real work — the record stays, `archive-status` counts it, `reopen` undoes it. Only the owner closes a feature without a gated merge, with `force-close <id> --wontfix --reason <text>`, and it is marked UNATTESTED; `set-status` is removed. Reach for `remove-feature` only when the record should never have existed: a mistyped id, a throwaway from exercising the CLI, a duplicate filed by two sessions. The plan store is a git repository and the delete is one commit whose subject is the invocation, so `git -C <store> log` says what went and `git revert` puts it back.

`bump-now` deserves a specific caution: it bypasses phase ordering outright. Use it when the user has explicitly asked for something to jump the queue, and say plainly what it is jumping ahead of.
