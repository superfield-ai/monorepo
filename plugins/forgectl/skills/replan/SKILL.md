---
name: replan
description: Inspect or reorganize the feature DAG — dependencies, parallelism, ordering, moving work between groups (mostly requires the replan capability)
---

Resolve the binary once: `$FORGECTL_BIN` if it is set and executable, otherwise `<repo-root>/target/release/forgectl` (`git rev-parse --show-toplevel`), otherwise `forgectl` on `PATH` — never `target/debug`, which is the build being edited. `forgectl` used to also answer to a short name, `fctl`, now retired; an operator with an old `fctl` still on PATH, or `$FORGECTL_BIN` pointing at one, needs to reinstall or rebuild so a `forgectl` binary exists at one of these positions instead. If none resolves, say so and name those as the fix — don't guess at a path. *Building* the binary is the operator's job, not this plugin's.

## This skill is capability-gated

Reorganizing the plan needs the `replan` capability, and it is **not** granted by default — an agent handed one feature to implement must not be able to quietly reorder the DAG it was handed a slice of.

Two of the commands below are the exception and need only `plan`, which is granted by default: `group-add-feature` and `group-add-child` put work *into* a group, which is recording where new work belongs rather than re-wiring what is already placed. Taking it back out (`group-remove-feature`, `group-remove-child`) is `replan`. `<bin> show-capabilities` prints the whole split, generated from the gate, and is the answer to trust over this file.

Start by running `<bin> show-capabilities`.

- **If `replan` is not held**: you may still do the whole read-only half of this command — read the DAG, diagnose the problem, and write up the exact commands you would run. Then **stop and hand that plan to the user.** Do not set `FORGECTL_CAPS` yourself to get past the gate. The variable is trivially self-granted, which is precisely why granting it has to be a human's deliberate act rather than an agent's convenience; an agent that grants itself `replan` has defeated the only thing this mechanism does.
- **If `replan` is held**: proceed, but still show the plan before applying it (below).

## Read before you write

Reorganization is the highest-blast-radius thing forgectl can do — it changes what every other agent picks up next. Build the picture first:

- `<bin> show-waterfall` — the current execution order
- `<bin> list-groups` and `<bin> show-group <id>` — the group tree, dependencies, parallel groups
- `<bin> show-ready` — what is unblocked right now
- `<bin> plan-position <id>` — where a specific feature sits
- `<bin> audit-groups` and `<bin> validate-feature <id>` — existing cycles or missing metadata

## Propose, then apply

State the change as a diff in plain english — which edges are added or removed, which features move, and **what it does to what's ready next** — and get agreement before mutating. "Reorganized the plan" with no before/after is not a reviewable action.

The commands this command runs (every one is `replan` unless marked):

| Intent | Command |
| --- | --- |
| Feature ordering | `add-dependency <feature> --depends-on <dep>` / `remove-dependency` |
| Move a feature between groups | `group-remove-feature <group> <id>` then `group-add-feature <group> <id>` (the add needs only `plan`) |
| Group tree | `group-add-child <parent> <child>` (needs only `plan`) / `group-remove-child` |
| Group ordering | `set-group-depends <group> --depends-on <dep>` / `remove-group-depends` |
| Parallelism | `set-parallel-safe <id> --safe <bool>`, `set-parallel-group <id> --group <name>`, `set-group-parallel <group> --parallel <bool>`, `add-parallel-group` / `remove-parallel-group` |
| Force ordering | `bump <id>` (earliest group whose deps are closed), `bump-now <id>` (bypass ordering entirely), `clear-bump-now <id>`, `set-priority-rank <id> --rank <n>` (explicit rank among eligible work: lower first, default 0, never bypasses a dependency or a group gate; `select-batch --explain` prints each candidate's bump, rank and tie-break) |
| Milestone barriers | `add-barrier <id> --name <n> --from-group <group>` (snapshots that group's descendant features as a frozen prerequisite set) or `--prerequisite <feature>` repeated, `set-feature-barrier <feature> --barrier <id>` / `remove-feature-barrier`; `show-barrier <id>` and `list-barriers` are read-only. A barrier is a scheduling object: later group edits never change it, and `select-batch --explain` names an unsatisfied barrier as the reason a feature is not ready |
| Land exploration | `adhoc-integrate <id> --group <group>` |
| Scout | `set-group-scout-feature <group> <id>` |
| Put dropped work back | `reopen <id>` (a `wontfix` decision undone) |
| Delete a junk record | `remove-feature <id>` — refused while another feature depends on the id, or a group lists it as a child, names it as its scout feature, or has it in a parallel group; the refusal names the holder |

## Afterwards

Cycles are the failure mode here. `add-dependency` rejects feature cycles inline, but **group cycles are not blocked at mutation time** — they only surface in an audit. So after any group-tree or group-dependency change, run `<bin> audit-groups`, and re-run `<bin> show-waterfall` to confirm the new order is the one you described. Report both.

`remove-feature` deserves one too, in the other direction: it and `remove-parallel-group` are the two commands here that destroy a record rather than unwire one, and `wontfix` is not a substitute for either. `set-status <id> wontfix` is a verdict on real work — the record stays, `archive-status` counts it, `reopen` undoes it. Reach for `remove-feature` only when the record should never have existed: a mistyped id, a throwaway from exercising the CLI, a duplicate filed by two sessions. The plan store is a git repository and the delete is one commit whose subject is the invocation, so `git -C <store> log` says what went and `git revert` puts it back.

`bump-now` deserves a specific caution: it bypasses phase ordering outright. Use it when the user has explicitly asked for something to jump the queue, and say plainly what it is jumping ahead of.
