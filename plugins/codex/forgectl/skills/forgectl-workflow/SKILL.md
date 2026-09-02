---
name: forgectl-workflow
description: Use forgectl as the source of truth for planning and status in a forgectl-managed repo, including picking, claiming, implementing, recording, merging, or continuously driving feature work without workctl. Do not use GitHub Issues, Projects, or pull requests for this workflow.
---

# Working with forgectl

This repo plans and tracks work with `forgectl` instead of GitHub Issues, Projects, or PRs. GitHub is only used as a **backup mirror of the trunk branch** (`forgectl show-default-branch` — `main` unless configured otherwise) — there is no PR review step, and features are merged locally.

## Before doing anything else: confirm forgectl is actually in use

The plan is not a file inside the repo — it's a sibling git repository. For a checkout at `<root>`, the plan store is `<root>.plan` (a working checkout of branch `plan`, whose bare repo is `<root>.plan.git`), and the file that proves it is `<root>.plan/plan.yaml`:

```bash
ROOT=$(git rev-parse --show-toplevel 2>/dev/null)
[ -f "$ROOT.plan/plan.yaml" ] && echo forge-managed || echo "not forge-managed"
```

Check for the *file*, not the directory — an empty or half-built `<root>.plan` is not a plan. A project may point `--db` somewhere else, in which case ask the user or check `git log`/`README` for the actual path; once you have the binary resolved (next section), `<bin> tree-status --porcelain` answers for whatever path that invocation resolves, printing `reason no-database` when there is none. **If there's no plan store, this workflow doesn't apply** — don't assume the repo uses forgectl just because this skill loaded, and don't create a plan unprompted; the first mutating command creates one, so running `add-feature` "just to see" adopts the repo.

## Binary resolution

Resolve the binary **once** at the start of the session and reuse that path — don't re-derive it per command. Take the first of these that exists and is executable:

1. `$FORGECTL_BIN` — explicit override, always wins.
2. `<repo-root>/target/release/forgectl` — where `<repo-root>` is `git rev-parse --show-toplevel`.
3. `forgectl` on `PATH`.

Never `<repo-root>/target/debug/forgectl`, at any position.

```bash
ROOT=$(git rev-parse --show-toplevel 2>/dev/null)
FORGECTL="${FORGECTL_BIN:-}"
[ -x "$FORGECTL" ] || FORGECTL="$ROOT/target/release/forgectl"
[ -x "$FORGECTL" ] || FORGECTL=$(command -v forgectl)
echo "$FORGECTL"
```

**This plugin builds nothing.** Producing a binary is the operator's job; the plugin only finds one that already exists.

Entry 2 is a probe, not an assumption that the repo builds anything: where that path does not exist, resolution falls through at no cost. `target/debug` is excluded at every position because a build sitting in a tree someone is editing is not a build anyone decided was good enough, and nothing here can tell the difference from outside.

If nothing resolves, say so, name the three positions that were tried, and stop. Don't guess at a path, don't skip the command, and don't build one: obtaining a `forgectl` binary — and deciding which build a repo should be running — is the operator's job, and a repo that builds the tool from source has its own rules about that which this plugin cannot know. The binary used to also answer to a short name, `fctl`; that name is retired; an operator with an old `fctl` still on `PATH`, or `$FORGECTL_BIN` pointing at one, needs to reinstall or rebuild so a binary named `forgectl` exists at one of the three positions above — resolution no longer looks for the old name at any of them. Commands below are written as `forgectl <command>`.

## The loop

0. **Check the tree is clean**: `forgectl check-clean`. If trunk is dirty, `forgectl capture <id>` it first — the selection commands refuse on a dirty trunk anyway, and starting new work on top of stray edits strands them.
1. **Pick work**: `forgectl show-plan` prints the whole picture in one shot — the next feature, everything ready now, the full group tree, and this loop — and is the best first command in an unfamiliar repo. Then `forgectl show-ready` to see what's unblocked, or `forgectl select-next --claim` to have forgectl pick the single best next feature (plan order + risk) *and* take it — this stamps you as `claimed_by` and advances the feature to `in-progress`. A claim excludes only a caller whose identity *differs* from the one holding it, and that identity is an agent id — `<node-id>/<agent-name>`, whose name half is `$FORGECTL_AGENT` or a global `agent_name:`, and a per-process `anon-…` nonce when neither is set. So two sessions that both leave it unset are two callers now and the second is refused, but `claimed_by: anon-3f9c…` names nobody a human can find. Put that identity on the claiming command itself — `FORGECTL_AGENT=<name> forgectl select-next --claim` — because the binary reads the variable once from its own environment at startup and each Bash call is a fresh shell, so an `export` in an earlier call has already gone by the time the claim runs; an operator wanting it for the whole session puts it in the `env` block of `.claude/settings.json`. The command prints `Claimed <id> for <caller>`, and a `for <node>/anon-…` on that line means the name never reached the binary. The lease runs 4 hours from `claimed_at` (`CLAIM_LEASE_SECS`) and is refreshed only by claiming again, but it is not the only way out: `forgectl release-claim <id>` hands a claim back on the spot — but it compares agent ids, so if you claimed without naming yourself, the next `forgectl` process is a different `anon-…` and needs `--force` to give your own claim back (a third reason to name yourself), and `merge-feature` releases it on the way through. Hand a claim back rather than leaving a feature locked to a session that has stopped working on it — releasing is not abandoning the work, since the status stays exactly where you left it. `forgectl claim <id>` is the other half: it takes the feature you name rather than the one the selector would pick, refusing (exit 6, nothing written) when somebody else's lease is still live and naming the holder and the time left. Drop `--claim` for a look-but-don't-take query. `forgectl show-group <id>` and `forgectl plan-position <id>` give context on where a feature sits.
2. **Do the work** on the feature's branch, in a worktree of its own: `forgectl ensure-worktree <id>` puts that branch in `../wt-<id>`, and `forgectl show-feature <id>` has the branch name, acceptance criteria, and test plan.
3. **Commit it, on that branch, in that worktree**, before any gate runs. Every gate reads git refs, so uncommitted files count for nothing: a branch with no commit of its own is a draft, and `check-merge-ready` answers `branch-has-no-commits` (or `no-branch`) rather than "you forgot to commit". A commit on trunk is not a substitute — `merge-feature` merges the branch. `check-clean` won't warn you, because it only ever answers for trunk — and from inside a linked worktree it has no trunk working tree to look at and does not say so, printing `<trunk> is clean.` and exiting 0 regardless. `forgectl worktree-status` is what names a dirty feature worktree.
4. **Record git/CI reality as it changes** — `forgectl set-branch <id> --sha <sha>`, `forgectl sync-all <id>` (re-derives status from git + CI). **You cannot hand-set a feature's status** — `set-status` now only accepts `wontfix`; every other status (`specced`, `in-progress`, `coded`, `qa`) is derived automatically from git/CI/review reality by `sync-branch`/`sync-all`, and `merged` is only ever set by `merge-feature`. forgectl derives readiness from git and CI, not from a model's claim — that's the whole point of using it instead of freeform tracking. The only status nudge left to you is `forgectl set-status <id> wontfix`, for marking something out of scope. `wontfix` is a verdict, not a delete: it says a decision was taken about real work, the record stays, `archive-status` counts it and `reopen` undoes it. For a record that should never have existed — a mistyped id, a throwaway from exercising the CLI, a duplicate filed by two sessions — use `forgectl remove-feature <id>` (needs `replan`), which deletes the file in one commit; it refuses while another feature depends on the id, or a group lists it as a child, names it as its scout feature, or has it in a parallel group, and it names the holder. `sync-all` is also the CI gate: it runs `sync-branch`, then `run-ci`, then review, and the order is fixed because `sync-branch` records the branch SHA the other two stamp their verdicts against — review before any `sync-branch` fails outright with `no SHA (run sync-branch first)`, and CI before it stamps a stale SHA that then hides `ci-stale`. `run-ci` is the CI gate proper: it runs the configured command (`forgectl show-ci-command`) inside the branch's worktree and writes the green/red result onto the feature. Nothing you run outside forgectl records anything, so a `cargo test` of your own leaves `checks-not-green` however green your terminal was — and `set-ci --green`, which writes that same field by hand, is a hand-set for exactly the reason `set-status` is one: it declares a gate passed instead of observing that it did. Run `sync-all` from the main checkout, because mergeability is a trial merge of the branch into the current `HEAD`, and inside the feature's own worktree `HEAD` is that branch, so it merges cleanly with itself and `branch-not-mergeable` can never fire.

   **The merge queue is active.** Do not wait for a GitHub-style draft, ready-for-review state, or universal human approval. Complete and record the feature's checklist and test requirements; if the checklist calls for human review, obtain and record it as that feature's own evidence. Once the branch is current and conflict-free and `check-merge-ready` has no reasons, run `merge-feature` immediately. Forgectl is agnostic about the source of checklist evidence and decides only from the recorded branch, CI, and derived review facts.
5. **Check before merging**: `forgectl check-merge-ready <id>` lists every blocking reason (draft branch — meaning nothing is committed on it, missing criteria, CI not green or stale, stale/failing review, not mergeable, …). Don't merge past a reason you haven't actually resolved.
6. **Merge**: `forgectl merge-feature <id>` (needs `gate`, see below), run from the main checkout rather than from inside the feature worktree, since the merge checks trunk out and git refuses to check out a branch another worktree already holds. This does a local `git merge --no-ff` into the configured trunk branch (`forgectl show-default-branch`), deletes the feature branch, and — when an `origin` remote exists — pushes trunk to `origin` itself. Pass `--no-push` to keep a merge fully local.
7. **Go back to 0.** One merge is one turn of the loop, not the end of it: the merge closed a dependency, so the next `forgectl show-plan` may offer work that was blocked a minute ago. For an ordinary whole-plan request, keep going until `forgectl show-ready` comes back empty and `forgectl idle-work` explains what is left. Stop early only when the operator asked for one feature. When the operator explicitly asked for a continuous loop, use the coordinator protocol below instead of treating idle as completion.

### Continuous agent-driven mode without workctl

**Interim scaffolding.** This mode exists because workctl is not yet dogfoodable on this repo. When `workctl-continuous-loop` and `workctl-resumable-workers` are dogfooded here, these vendor surfaces are retired and this section becomes a pointer to workctl (tracked as `plugin-loop-stopgap` in the plan). Nothing in this section is load-bearing for workctl — it is thin, forgectl-only scaffolding the vendor plugin surfaces execute per host.

Use this only when the operator explicitly asks the session to stay alive and drive the plan. Forgectl remains the ledger and source of decisions; it is not the process supervisor or agent loop. Do not run `forgectl tick` or `forgectl auto-loop`: they cannot implement work or operate subagents, and leaving either in the foreground prevents the coordinator from alternating between selection and execution.

Keep one main coordinator and a fixed-size worker pool when the host supports subagents; otherwise use the same protocol serially. Workers receive finite assignments and become idle when they report a terminal result. The coordinator owns this cycle:

1. Re-read reality with `forgectl show-plan`, `forgectl worktree-status`, and `forgectl select-batch --explain`. Never schedule from a prior chat message or remembered selection.
2. Treat the returned wave as an upper bound. Run `FORGECTL_AGENT=<worker-name> forgectl claim <id>` separately for every feature, and dispatch only after its `Claimed <id> for <caller>` acknowledgement names the intended worker. A refused claim removes that feature from this cycle; it does not stop the other workers.
3. Run `forgectl ensure-worktree <id>` and give the worker only the feature id and returned worktree. Require it to begin with `forgectl show-feature <id>`, implement only that specification, commit on the feature branch, and report its commit and test evidence. A worker does not select another feature, merge, alter the DAG, or wait for work.
4. Record semantic checkpoints rather than narration: the acknowledged claim records ownership; after a commit run `forgectl sync-branch <id>`; when the worker finishes run `forgectl sync-all <id>` from the main checkout, followed by `forgectl check-merge-ready <id>`. Chat messages alone never advance a feature.
5. Merge a ready feature from the main checkout only when the caller already has `gate`. If it does not, print the exact `forgectl merge-feature <id>` command for the operator and continue reconciling other work; never grant yourself a capability.
6. A failed worker affects only its feature. Keep its acknowledged claim while that worker remains responsible and wait for new evidence before resuming it; if the worker is abandoned, explicitly release the claim. Never release and immediately redispatch the same unchanged feature.
7. After every completion, failure, or merge, start the cycle again from fresh forgectl output. When no feature is ready, run `forgectl idle-work` and keep cycling: the loop ends only when `forgectl show-ready` has nothing and nothing is in flight — report the run then: features merged, features blocked, and `forgectl idle-work`'s explanation of each blocked feature. The loop never pauses for human input, never idles alive waiting for work that is not yet in the plan, and never shell-sleeps or mutates the plan just to remain alive; if the operator wants the session to keep waiting for new features after the plan is exhausted, they say so explicitly.

**Restart reconstruction.** An OS scheduler re-invoking the headless entry (tmux, systemd, or cron) is crash recovery only, not the loop's heartbeat — the loop itself runs the whole plan in one session. A fresh root must re-read `forgectl show-plan`, `worktree-status`, and `show-ready` and rebuild the worker pool from forgectl's durable records (claims, branches, CI), never from the previous model's memory. Claims survive a restart because the lease runs 4 hours from `claimed_at`; renew one by claiming again at a checkpoint, and hand back or force-release what a dead session left behind.

**Wave size is forgectl's call.** Dispatch the whole touchpoint-approved wave each cycle — `select-batch --explain` is the deterministic concurrency boundary; never manufacture parallelism beyond it. In this repo `parallel_safe` is false on every feature (granted only via replan), so waves are typically one feature at a time; the loop widens automatically as the plan's parallel policy widens, and when `forgectl lease-batch --json` lands the claim-each-feature step in step 2 is replaced by a single atomic lease-batch call.

Retry automatically only when a mutating forgectl command exits 4, at most three times for that checkpoint. Every other non-zero result becomes visible `NEEDS_OPERATOR` evidence for that operation while the coordinator continues any independent work it can safely perform. Continuous means restartable monitoring until explicit cancellation, not an unbounded retry of a failing mutation and not a promise that one model process can survive external termination.

## Running several features at once

Several workers can drive this loop against one plan at the same time. The store is shared whichever checkout they run from — it resolves through the repository's common git dir, so a linked worktree finds the same `<root>.plan` as the main checkout, and a concurrent save that loses the race exits 4 and just wants the command re-run. Three things have to hold for a wave to be worth running, and forgectl enforces none of them.

**A distinct `$FORGECTL_AGENT` per worker.** It is the name half of the agent id a claim is recorded under. Leaving it unset no longer collapses your workers into one caller — each process gets an `anon-…` nonce — but it does make the ledger unreadable, since nothing on the `claimed_by` line says which worker is which. Set it per invocation (`FORGECTL_AGENT=worker-1 forgectl select-next --claim`) or in each worker's `.claude/settings.json` `env` block — an `export` in one Bash call is gone by the next. `Claimed <id> for <caller>` is where a worker checks which of the two happened.

**One worktree per feature, and a claim to go with it.** `forgectl ensure-worktree <id>` creates `../wt-<id>` on the feature's branch and refuses if another worktree already holds that branch, `forgectl find-worktree <id>` returns the path, and `forgectl worktree-status` reports each feature worktree clean or dirty — the only command that surfaces uncommitted feature work, since `check-clean` answers for trunk alone. One checkout cannot be on two branches. A worktree is not a claim, though: `ensure-worktree` writes nothing to the ledger, so a wave you picked by touchpoint and fanned out with it is invisible to every other worker until each feature is claimed. Run `FORGECTL_AGENT=worker-N forgectl claim <id>` per feature — that is what `worktree-status` reads back, and a worktree whose row says `UNCLAIMED` is work nothing is stopping a second worker from starting.

**A wave whose files don't overlap.** `forgectl select-batch` compares `expected_touchpoints` for the wave it proposes (see below), and `forgectl show-feature <id>` prints one feature's. Nothing checks a wave you assembled by hand: `ensure-worktree`, `claim` and `merge-feature` will each take a feature whose files another in-flight feature is already editing. Overlap doesn't cost anything while the workers are editing, because each has its own worktree; it costs at the end, when merges serialize on trunk and the second feature's diff conflicts at `merge-feature` time, long after both workers thought they were done.

`forgectl select-batch` proposes a wave of its own — one primary pick, the only one `--claim` claims, plus speculative picks drawn from features that are `parallel_safe` and sit in a different group from the primary. `parallel_safe` gates that speculative slot and nothing else; it is `false` on every feature `add-feature` creates, and set with `forgectl set-parallel-safe <id> --safe true`, which needs `replan`. `show-plan`'s READY NOW header reports "N ready, wave of M" — the two are different facts, since ready only asks whether a feature's dependencies are closed while the wave asks whether it can run *alongside* the primary, and a plan nobody has flagged `parallel_safe` can read ten ready with a wave of one. **Ask `forgectl select-batch --explain` "why is my wave narrow"**: it lists every ready feature the wave left out and the actual reason — not parallel-safe, same group as the primary, a touchpoint conflict naming the paths, or claimed by someone else — reusing the exact selection code rather than a guess, and the plain (non-`--explain`) output still names the single most common cause in one line when the wave has narrowed all the way to one.

A speculative pick also has to be disjoint from the rest of the wave on `expected_touchpoints`, compared as path prefixes so a feature naming a directory collides with one naming a file inside it. A candidate that declares nothing is refused the slot rather than assumed safe. Each refusal prints as `SKIP <id>: <reason>` under the picks — the shared path when both sides declared, the empty declaration when one did not — so a short wave says why it is short. Three things still stay with you. The primary pick is never gated on touchpoints — plan order owns it, and a `bump-now` head can be several features at once, so two bumped features naming the same file are both handed out with no `SKIP` line. The comparison is between two *declarations*, so a file neither feature listed in `expected_touchpoints` is a collision `select-batch` cannot see. And `forgectl audit-features` reports `missing expected_touchpoints` only from `specced` onward — on a `proposed` feature, which is what a bare `add-feature` leaves, it says `missing acceptance_criteria` and nothing about the empty list, so `select-batch`'s own `SKIP` line is where you find out. `validate-feature` and `show-feature` are quiet about it too — all three checked against the binary, not assumed.

The dirty-trunk refusal on `select-next`, `select-batch` and `ensure-worktree` is about the working tree the process is standing in, not a shared lock: it fires only in the main checkout with `HEAD` on trunk, so a worker running from `../wt-<id>` is never refused however dirty the main checkout is. Don't read a successful selection as evidence trunk is clean, and don't wait for a stall that will only ever hit whoever runs from the main checkout.

## Work that isn't a feature yet

Sometimes work happens in the trunk working tree before any feature tracks it — a quick fix, an exploration that grew, edits made before anyone thought to plan them. forgectl has no route for that on its own: `merge-feature` merges a *branch*, and never commits a working tree. Left alone those edits are tracked by nothing, merged by nothing, and pushed by nothing.

`forgectl capture <id>` is the on-ramp. It commits trunk's working tree onto a new branch, registers it as an adhoc feature with its branch SHA recorded, and leaves trunk clean. `forgectl capture <id> -- <paths>` captures only some paths, so a tree holding two unrelated concerns becomes two features rather than one blob commit. `/forgectl:capture` walks the whole shape.

`forgectl check-clean` reports what is currently stranded, attributed to the features whose touchpoints cover each path. `select-next`, `select-batch` and `ensure-worktree` refuse to hand out new work while trunk is dirty — starting on a dirty base strands those edits where no branch will carry them. `--allow-dirty` overrides when the dirt is genuinely unrelated.

## Pushing: automatic after a merge, yours the rest of the time

`forgectl merge-feature <id>` pushes the trunk branch to `origin` itself, right after the local merge, whenever an `origin` remote is configured. This lives in `merge-feature` rather than a plugin hook, so it happens the same way whether the caller is Claude Code, a `workctl`-supervised loop, or anything else that shells out to it — not just Bash commands run directly in this session. **After a merge, don't push yourself** — it's redundant and produces a confusing double-push message. Pass `--no-push` to keep a merge fully local.

At any other time pushing is yours to do — `merge-feature` only pushes as a side effect of an actual merge. Nothing pushes a feature branch that hasn't been merged yet, and nothing pushes trunk if no merge ran. Use `forgectl backup` (or `/forgectl:backup`) for the trunk — also the right tool after a `--no-push` merge, or when the automatic push failed. It resolves the configured trunk itself and runs the same push `merge-feature` does, so nothing outside the binary has to know what the trunk is called; `forgectl backup <branch>` pushes a named branch instead, which is how a long-running feature branch gets backed up before it is merge-ready. `forgectl capture <id> --push` pushes as part of capturing. Don't compose `git push` yourself, and don't assume the trunk is called `main`.

## Before a change to the plan's file format: read the history, don't export

A format change no longer risks the plan, and there is no export-before-rebuild dance to remember. Each file in the plan store carries a `format_version`. A file written at an *older* version is upgraded forward when it loads; a file written at a *newer* version still loads, with the keys this build doesn't know about ignored — it just refuses to be rewritten until you're on a build that understands it. Nothing refuses to load because a version number moved, which is exactly what the old single-file store did, three times, each time losing detail.

If something does go wrong, the plan's own git history is the recovery path, because every mutating command commits to it:

```bash
git -C "$ROOT.plan" log --oneline
git -C "$ROOT.plan" show <commit>:features/<id>.yaml
git -C "$ROOT.plan" checkout <commit> -- .      # then re-run the forgectl command
```

`forgectl export > backup.json` and `forgectl import backup.json` still exist and are still the right tool for moving a plan to another machine or rebuilding one from a JSON dump; the import stays tolerant of additive or removal-only changes (unknown JSON keys ignored, missing keys defaulted). `SCHEMA_VERSION` versions that JSON envelope and nothing else now — bumping it does not make anything on disk unreadable.

## No PRs, no GitHub-side review

Don't propose opening a pull request, requesting a GitHub review, or waiting on GitHub status checks as a gate — none of that is part of this workflow. CI and review gates are whatever `forgectl check-merge-ready` reports, evaluated locally.

## Explicit commands

For direct control instead of conversational flow, this plugin provides:

| Command | Does |
| --- | --- |
| `/forgectl:status` | Dashboard: counts, group completion, what's ready |
| `/forgectl:next [feature-id]` | Pick the next feature, or show a specific one |
| `/forgectl:add <id> [problem]` | Create a feature with a full spec |
| `/forgectl:spec <id>` | Add or update a feature's spec fields |
| `/forgectl:replan [change]` | Inspect or reorganize the DAG (mostly needs `replan`) |
| `/forgectl:capture <id>` | Commit stray trunk work onto a branch and into the ledger |
| `/forgectl:done <feature-id>` | Commit the branch, sync, check merge-readiness, merge |
| `/forgectl:backup [branch]` | Manual push of the trunk, or of a named branch (the normal path is automatic) |

## Planning new work

To add work rather than pick it up: `forgectl add-feature <id> <problem> <branch>`, `forgectl add-group <id> --name <name> --goal <goal>` (a group's children can be features or other groups — see `forgectl show-group`/`forgectl list-groups` for the current tree), `forgectl group-add-feature <group> <feature>`, `forgectl group-add-child <parent> <child>` to nest groups. `forgectl validate-feature <id>` and `forgectl audit-groups` catch missing metadata before it becomes a problem later.

Give a new feature a real spec at creation time — `--acceptance-criteria`, `--test-plan`, `--agent-handoff`, `--risk`, `--kind`, `--touchpoints`, `--test-surfaces`. A stub added now is a stub `audit-features` complains about later, and an agent that picks it up cold has nothing to work from. `/forgectl:add` walks the whole shape; `/forgectl:spec` updates it afterwards.

**Every spec setter replaces the entire field.** `set-criteria` with one `--criterion` drops the other three. Always `forgectl show-feature <id>` first and re-supply what you're keeping.

## Capabilities: who may reshape the plan

Commands that **re-wire the DAG** are gated behind a `replan` capability that is *not* granted by default. The reason is structural: an agent handed a single feature to implement should not be able to reorder the plan it was handed a slice of, and "the agent decided to reprioritize the project" is a failure mode that's very hard to notice after the fact.

Capabilities come from `$FORGECTL_CAPS` (comma- or space-separated; `all` grants everything):

| Capability | Gates | Default |
| --- | --- | --- |
| `spec` | `set-problem`, `set-criteria`, `set-test-plan`, `set-handoff`, `set-risk`, `set-kind`, `set-touchpoints`, `set-test-surfaces`, `set-spec-quality` | granted |
| `plan` | `add-feature`, `add-group`, `group-add-feature`, `group-add-child`, `adhoc-start`, `capture`, `set-group-serialization-reason` | granted |
| `replan` | `add-dependency`/`remove-dependency`, `group-remove-feature`/`group-remove-child`, `set-group-depends`/`remove-group-depends`, `set-parallel-safe`, `set-parallel-group`, `set-group-parallel`, `add-parallel-group`/`remove-parallel-group`, `set-group-scout-feature`, `bump`, `bump-now`, `clear-bump-now`, `reopen`, `adhoc-integrate`, `remove-feature` | **denied** |
| `gate` | `set-ci`, `set-review`, `merge-feature`, `set-default-branch`, `import` | **denied** |

This table is written out by hand and `forgectl show-capabilities` generates the same four lists from the gate itself, so where they disagree the command is right. Note where the line actually falls around groups: putting work *into* one is `plan` and granted, taking it back out is `replan` and denied.

Unset `$FORGECTL_CAPS` means the default grant (`spec` + `plan`). Set-but-empty (`FORGECTL_CAPS=`) grants nothing — the read-only posture. Queries and everything that records git/CI reality without declaring a verdict on it (`sync-*`, `run-ci`, `set-branch`, `ensure-worktree`, …) are never gated: they describe reality rather than reshaping the plan. Declaring a verdict and acting on it — `set-ci`, `set-review`, `merge-feature`, `set-default-branch`, `import --force` — needs `gate`, not granted by default either.

Run `forgectl show-capabilities` to see what the current caller holds. A refusal exits 3 and names the command, the capability, and what to grant.

### Exit codes

`forgectl` and `workctl` mean the same thing by these, and a mutating command's status is the only place a *lost* mutation shows up — the change reported on stdout lives in the process's memory until the save lands.

| code | meaning |
| --- | --- |
| 0 | it worked |
| 1 | `tree-status`: the trunk working tree is dirty. Elsewhere: an import or a load failed |
| 2 | `FORGECTL_CAPS` could not be parsed |
| 3 | the command needs a capability this caller does not hold |
| 4 | **the mutation was refused**: another forgectl/workctl process reached those entities first, or the plan checkout had to be restored. Nothing was written over — run the same command again |
| 5 | **the mutation failed**: the store is at a plan format this build must not write, its path is occupied, `local.json` will not parse, or git/the disk said no. Re-running will not help until a human deals with what the message names |
| 128 | `tree-status`: the question does not apply here (not a repo, not forge-managed, a linked worktree, or HEAD off trunk) |

A 4 is the one worth retrying automatically, and the only one. Retrying a 5 loops.

**Do not set `$FORGECTL_CAPS` to get past a refusal.** It's trivially self-granted — that's exactly why granting it must be the user's deliberate act, not an agent's convenience. When you hit the gate, write up the exact commands you would run and hand them to the user. `$FORGECTL_AGENT` grants nothing — in a refusal it only labels who was refused. It is not inert, though: it is the identity claims are recorded under, so give each worker a distinct one on the command itself (`FORGECTL_AGENT=<name> forgectl select-next --claim`) or in its `.claude/settings.json`.
