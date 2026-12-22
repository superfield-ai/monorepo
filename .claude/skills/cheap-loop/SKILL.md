---
name: cheap-loop
description: Start or stop a cheap development loop. A cron fires every 5 minutes, fills N developer slots (default 3) with subagents, each takes one ready forgectl task, finishes all its acceptance criteria before running any test, then runs a test loop and reports green. The coordinator merges to main. Use only when the user explicitly asks for the cheap loop.
argument-hint: "[slots=3 | status | stop]"
---

# cheap-loop

A loop that uses forgectl as the planner only. It does not use `workctl` (except the read-only `workctl queue`), `flowd`, or forgectl's CI, sync, or merge commands. See "Planner only, decided 30 October 2026" in [docs/engineering-strategy.md](../../../docs/engineering-strategy.md) section 4.

Commands for worktrees, gates, and the CI image are in "The loop" in [AGENTS.md](../../../AGENTS.md). Follow them. Do not copy them here.

Cheap means: no test runs until every acceptance criterion is implemented, and the cheapest test scope runs first.

## Arguments

- `/cheap-loop` or `/cheap-loop slots=N`: start the loop with N slots (default 3).
- `/cheap-loop status`: print the slot table and stop.
- `/cheap-loop stop`: cancel the cron and stop.

## Start

1. Check `forgectl tree-status` exits 0. If the main checkout is dirty, tell the user and stop.
2. Check `forgectl show` works from the repo root with `~/.local/bin` and `~/.bun/bin` on `PATH`. A build older than the unified read commands (owner decision, 31 October 2026) answers `unrecognized subcommand 'show'` (exit 2). Until the release that adds `show` and `next` is installed, read `show-plan` where this file says `show`, and `select-batch` where it says `next -n`. Both spellings print the same ready set in the new build, with a one-line deprecation note on stderr.
3. Schedule the cron with CronCreate: `*/5 * * * *`, recurring, prompt `Run the cheap-loop tick with slots=N (see the cheap-loop skill, section Tick).` Say the job id. Say it lives only in this session and expires after 7 days.
4. Run one tick now.

## Stop

CronDelete the job. Leave running workers to finish. Do not kill them. List the features that still hold a claim.

## Tick

A tick is short and never blocks on a worker. Do these in order.

1. **Reap.** List the features claimed by `cheap-loop-*` (`forgectl show --claimed --json`, field `claimed_by`). A claimed feature with no live worker for two ticks in a row gets `forgectl release-claim <id>`. Its worktree stays so the next worker resumes from it.
2. **Merge what is ready.** For each worker that reported GREEN, run "Merge" below. One merge at a time.
3. **Count free slots.** `free = N - live workers`. If `free` is 0, report the slot table and stop.
4. **Pick.** Run `workctl queue --json` (read only; it starts no loop, agent or flowd). Its `queue` array is the dev queue in order: dependencies closed and no one else's claim, then bump, then `priority_rank`, then `downstream_value`, then id. Its `left_out` array names ready features it skipped and why. Take picks from the head of `queue`, up to `free`. If it lists none, say so and stop. `forgectl show --claimed` lists unblocked features that a worker already holds.
   The queue is the only picker. forgectl's `next` order is a listing, not a recommendation. Never claim a ready feature the queue leaves out. This loop is the integrator, so it enforces the file policy: run `forgectl show-feature <id>` on each pick, and hold back one whose touchpoints are empty or share a path with another pick or a claimed feature. Take the rest. A held-back pick waits for a later tick. An ordering that must hold is a `depends_on` edge (`forgectl add-dependency`), never a flag.
   If `workctl queue` answers `unrecognized subcommand` (exit 2), the ctl build on `PATH` predates it. Pick with `forgectl next -n <free> --json` for that tick, hold back a pick whose `overlaps` is non-empty or whose `touchpoints_declared` is `false`, and tell the user the build on `PATH` lacks the dev queue.
5. **Claim and start.** For each pick:
   - `FORGECTL_AGENT=cheap-loop-<id> forgectl claim <id>`. If the claim is refused (someone took it since the queue was read), skip the pick and read the queue again next tick.
   - `forgectl ensure-worktree <id>`. This puts the worktree under `~/tmp/superfield-worktrees/`. Do not use the Agent tool's own worktree isolation: it puts the worktree inside the repo.
   - Start one background subagent (Agent tool, run in the background) with the worker prompt below.
6. **Report** one line per slot: feature, phase, and age.

Never start more than N workers. Never claim a feature that `workctl queue --json` does not list in `queue`.

## Worker prompt

Give the worker this, with the feature id and worktree path filled in:

> You are a developer slot in the cheap loop. Feature `<id>`, worktree `<path>`, branch `<branch>`. Work only in that worktree. Never touch the main checkout, never push, never merge to main. Read the repo `AGENTS.md`, then `forgectl show-feature <id>`.
>
> **Phase 1: implement.** Implement every acceptance criterion and write every test the test plan names, including the defeat run. Tick each checklist item with `forgectl complete-checklist-item` once its code exists. Commit as you go. Do not run any test, `cargo test`, or `scripts/ci-gates.sh` in this phase. You may run a compile or type check to catch typos. When every criterion has code and every named test exists, say so in one line and go to phase 2.
>
> **Phase 2: test loop.** Run the cheapest scope first, and move on only when it is green:
>
> 1. The tests the feature adds, by name, then the defeat run.
> 2. `bash scripts/ci-gates.sh fast`.
> 3. For a code change: `bash ci/select-packages.sh`, then `cargo test -p <pkg>` for each selected package. For a docs-only change, follow `AGENTS.md` instead. If a code change also touches documents, run `docs` mode in the CI image, as `AGENTS.md` shows, with the melt image store mount from "What CI evidence covers" in `docs/engineering-strategy.md`. Never run `ci` mode: that section says it cannot pass by hand. List it in `not_run` as `ci: cannot pass by hand per canon`. That entry does not make the report BLOCKED.
>
> A test that fails the same way on main's commit without your change is not your failure. Name it in `not_run`, and say whether a plan feature tracks it. The coordinator files one if none does, per "Rules that keep the loop honest" in `docs/engineering-strategy.md`.
>
> On a failure, fix the cause and rerun from the failing step. Never delete, skip, ignore, or weaken a test to make it pass. At most 6 rounds. After that stop.
>
> **Phase 3: report.** Reply with JSON only: `{"status": "GREEN" | "BLOCKED", "commit": "<sha>", "branch": "<branch>", "ran": ["<each stage that passed>"], "not_run": ["<stage: why>"], "reason": "<why BLOCKED, else empty>"}`. Say GREEN only when every stage passed. Say BLOCKED when a criterion needs an owner decision, when a stage above needs something the sandbox lacks, or after 6 failed rounds. A fresh CI image build that fails on main is not this feature's failure: use the existing `monorepo-ci` image and name it in `not_run`. A BLOCKED worker commits nothing it is unsure of.

## Merge

The coordinator merges. Workers never do. Do this for one GREEN worker at a time. The steps below are for a code change. Land a docs-only change as "The loop" in `AGENTS.md` says.

1. In the feature worktree, check the branch holds current `main` (`git merge-base --is-ancestor main <branch>`). If not, merge `main` into the branch there. If that changed any file the feature's packages depend on, rerun steps 2 and 3 of the test loop in that worktree. If it fails, send the worker back with the failure (SendMessage) and stop.
2. Compose a batch of one: `bash scripts/integration-batch.sh create <name> <id>`. The name is not a feature id. It adds the batch worktree under `~/tmp/superfield-worktrees/monorepo/`.
3. In the batch worktree, run one package job: `bash scripts/gate-packages.sh --evidence <file> $(bash scripts/integration-batch.sh packages)`. If it fails, send the worker back with the failure (SendMessage) and stop.
4. In the batch worktree: `bash scripts/integration-batch.sh land --evidence <file>`. It runs `forgectl batch-record` and `forgectl merge-feature --batch <name> --no-push`, which marks the feature merged. A refusal (exit 2) changed nothing: fix the feature on its branch and go back to step 2. A failure after `main` moved (exit 1) is finished by `forgectl queue-reconcile`. Never clean up the main checkout by hand. Tell the user about a blocked landing.
5. `git worktree remove <path>` for the feature worktree. `forgectl release-claim <id>` if the claim is still held.
6. `git push origin main`. If the network refuses, say so and go on.

The rules behind these steps are "Recording a merge" under "Planner only" in `docs/engineering-strategy.md` section 4.

A worker whose only red tests also fail on main, unchanged, counts as GREEN. Land it, and say so in a dated note on the feature. If no plan feature tracks those tests yet, file one before the merge.

A BLOCKED worker: leave the claim and worktree in place. Tell the user the feature, the reason, and the decision needed. Do not retry it until the user answers.

## Rules

- A worker that makes no commit in two ticks gets a status message (SendMessage). A worker in the test loop commits nothing while long runs go, so its reply to that message counts as life and resets the count. Release its claim only after four ticks with neither a commit nor a reply.
- A login or quota error in a worker's reply is not a BLOCKED feature. Stop the loop and tell the user. Do not release claims for it.
- Keep disk above 40 GB. A worker that builds with cargo builds in `$HOME/tmp/monorepo-ci-user/<worktree name>` (the one root, named after its worktree, per root AGENTS.md), never another dir name, and releases it with the `trap` in the AGENTS.md command, or `rm -rf` on that path if the shell was killed.
- Never use `pkill` or `pgrep -f`. Stop by exact PID.
- Record an owner decision in the canonical document it changes, never in this file.
