---
description: Demo the forgectl-only agent loop (interim stopgap, plugin-loop-stopgap) — cycling reconcile → dispatch → collect → merge, spawning a subagent per claimed feature, ending only when the operator cancels. A demonstration of driving forgectl standalone, not the production loop — that is `workctl run`.
argument-hint: []
---

# The forgectl demo loop (/forgectl:demo-loop)

**This is a demo, not the production loop.** It exists so a user can try the agent-driven loop against a `forgectl`-managed repo without also standing up `workctl` — every command below is a bare `forgectl` primitive, nothing else. The actual, industrial continuous loop this repo intends operators to run is `workctl run` (see `docs/architecture.md`'s "The continuous loop: `workctl run`"): durable claim/execution correspondence across a supervisor restart, exactly-once dispatch, and a real supervisor process, none of which this command has. Reach for `/forgectl:demo-loop` to see forgectl's primitives work end to end on a small repo or in a walkthrough; reach for `workctl run` for anything meant to keep running unattended.

This is the /forgectl:demo-loop command: the per-host entry point for the **plugin stopgap loop** — one bounded turn per invocation, an OS scheduler's re-invocation is what makes it continuous — against `forgectl`, reconciling, dispatching, collecting, and merging until the operator cancels. It is a different, older entry point than `workctl run`'s continuous loop (which waits for future work and runs until SIGTERM — see `docs/architecture.md`'s "The continuous loop: `workctl run`"): the whole surface here is **interim scaffolding**, tracked as `plugin-loop-stopgap` in the plan. `workctl-continuous-loop` has already landed — `workctl run` is real — but this repo does not yet dogfood its own unattended work through it, because `workctl-resumable-workers` has not landed; this stopgap is retained alongside `workctl run`, not deleted by it, and is retired only once both features are dogfooded here. Do not treat any of it as load-bearing for workctl.

This repo plans and tracks work with `forgectl` instead of GitHub Issues, Projects, or PRs. GitHub is only used as a **backup mirror of the trunk branch** (`forgectl show-default-branch` — `main` unless configured otherwise) — there is no PR review step, and features are merged locally.

## Before doing anything else: confirm forgectl is actually in use

The plan is not a file inside the repo — it's a sibling git repository. For a checkout at `<root>`, the plan store is `<root>.plan` (a working checkout of branch `plan`, whose bare repo is `<root>.plan.git`), and the file that proves it is `<root>.plan/plan.yaml`:

```bash
ROOT=$(git rev-parse --show-toplevel 2>/dev/null)
[ -f "$ROOT.plan/plan.yaml" ] && echo forge-managed || echo "not forge-managed"
```

Check for the *file*, not the directory — an empty or half-built `<root>.plan` is not a plan. A project may point `--db` somewhere else, in which case ask the user or check `git log`/`README` for the actual path; once you have the binary resolved (next section), `<bin> tree-status --porcelain` answers for whatever path that invocation resolves, printing `reason no-database` when there is none. **If there's no plan store, this command's workflow doesn't apply** — don't assume the repo uses forgectl just because this command ran, and don't create a plan unprompted; the first mutating command creates one, so running `add-feature` "just to see" adopts the repo.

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

## The continuous loop

The loop runs one bounded turn per host invocation, driven by an OS scheduler (tmux session, systemd timer, or cron). The scheduler's re-invocation is what continues the loop, and a fresh root rebuilds the worker pool from forgectl's durable records (claims, branches, CI), never from this turn's memory. Never shell-sleep or mutate the plan just to stay alive, and never retry a failed mutation more than three times when it exits 4.

### Bounded turn protocol (per-host entry point)

This command is the per-host entry point for the continuous agent-driven loop. Each invocation runs one bounded turn and exits. The OS scheduler re-invokes it — `claude -p "/forgectl:demo-loop"`, `opencode run "/forgectl-demo-loop"`, or the codex loop prompt — and that re-invocation is what continues the loop; a fresh root rebuilds the worker pool from forgectl's durable records, never from the previous turn's memory.

0. **Check the tree is clean**: `forgectl check-clean`. If trunk is dirty, `forgectl capture <id>` it first — the selection commands refuse on a dirty trunk anyway, and starting new work on top of stray edits strands them.

1. **Pick work**: `forgectl show-plan` prints the whole picture in one shot — the next feature, everything ready now, the full group tree, and this loop — and is the best first command in an unfamiliar repo. Then `forgectl show-ready` to see what's unblocked, or `forgectl select-batch --explain` as an upper bound on the wave the loop will dispatch. If trunk is dirty, report it and run `forgectl idle-work`; do not start a wave on a dirty trunk.

2. **Dispatch the wave**: `FORGECTL_AGENT=<worker-name> forgectl lease-batch --capacity <N>` claims a touchpoint-safe wave — primary and speculative picks alike — in one atomic call; nothing is claimed unless the whole wave is, so there is no per-feature race to lose. Spawn one subagent (Task) per feature the call actually claimed — read that back from its report (or `--json`'s `assignments` list) rather than assuming the wave you expected; a feature the call could not claim is simply absent from `assignments`, and does not stop the others. Give each worker one claimed feature, its `../wt-<id>` worktree, and a named identity.

   A claim excludes only a caller whose identity *differs* from the one holding it. That identity is an agent id — `<node-id>/<agent-name>`, whose name half is `$FORGECTL_AGENT` or a global `agent_name:`, and a per-process `anon-…` nonce when neither is set — so two sessions that both leave it unset are two callers and the second is refused, but `claimed_by: anon-3f9c…` names nobody a human can find. Put the identity on the claiming command itself, because the binary reads the variable once from its own environment at startup and each Bash call is a fresh shell, so an `export` in an earlier call has already gone by the time the claim runs. The lease runs 4 hours from `claimed_at` and is refreshed only by claiming again, but it is not the only way out: `forgectl release-claim <id>` hands a claim back on the spot — it compares agent ids, so a claim taken without a name needs `--force` to give back — and `merge-feature` releases it on the way through. Hand a claim back rather than leaving a feature locked to a session that has stopped working on it.

3. **Record semantic checkpoints**: the claim acknowledgement records ownership; after a worker commits, run `forgectl sync-branch <id>`; when it reports a terminal result, run `forgectl sync-all <id>` from the main checkout followed by `forgectl check-merge-ready <id>`. Chat messages alone never advance a feature. Statuses are derived, not narrated: `sync-branch`/`sync-all` re-derive status from git/CI/review reality, `merged` is only ever set by `merge-feature`, and the only status nudge left is `forgectl set-status <id> wontfix`. `wontfix` is a verdict, not a delete: it says a decision was taken about real work, the record stays, `archive-status` counts it and `reopen` undoes it. For a record that should never have existed — a mistyped id, a throwaway from exercising the CLI, a duplicate filed by two sessions — use `forgectl remove-feature <id>` (needs `replan`), which deletes the file in one commit; it refuses while another feature depends on the id, or a group lists it as a child, names it as its scout feature, or has it in a parallel group, and it names the holder.

4. **Merge**: merge each ready feature directly with `forgectl merge-feature <id>` from the main checkout — no `$FORGECTL_CAPS` involved (see "Gate authority: an operator-set flowd policy" below). A refusal here means the node's flowd has no `/etc/flowd/policy.yaml` entry granting this caller `merge-feature` (or the entry has expired) — the refusal itself names the exact stanza to add; print that stanza and hand it to the operator rather than attempting to grant it yourself by any means.

5. **Cycle, don't stop**: after every completion, failure, or merge, start the cycle again from fresh forgectl output. When no feature is ready, run `forgectl idle-work` and keep cycling — the loop never pauses for human input, never idles alive waiting for work that is not yet in the plan, and never shell-sleeps or mutates the plan just to remain alive. The loop only ends when the operator explicitly cancels. A fresh root must re-read `forgectl show-plan`, `worktree-status`, and `show-ready` and rebuild the worker pool from forgectl's durable records (claims, branches, CI), never from the previous model's memory. Claims survive a restart because the lease runs 4 hours from `claimed_at`; renew one by claiming again at a checkpoint, and hand back or force-release what a dead session left behind.

6. **Retry only on exit 4**: retry automatically only when a mutating forgectl command exits 4, at most three times for that checkpoint. Every other non-zero result becomes visible `NEEDS_OPERATOR` evidence for that operation while the coordinator continues any independent work it can safely perform. Continuous means restartable monitoring until explicit cancellation, not an unbounded retry of a failing mutation and not a promise that one model process can survive external termination.

### Capability posture: the outer loop holds `spec`/`plan`/`replan`; gate authority is the operator's flowd policy

The outer agent running this command's bounded-turn protocol — the one calling `lease-batch`, spawning workers, and merging — is assumed to hold every `$FORGECTL_CAPS`-governed capability (`spec`, `plan`, `replan`): put `FORGECTL_CAPS=all` on its own mutating commands. That grant is what lets the loop reorganize the plan (bump, dependency edits, and the rest of `replan`) unattended, on its own operating posture, decided once by whoever starts it — not a refusal-triggered self-grant, which "Do not self-grant `$FORGECTL_CAPS` in reaction to a refusal" (under "Exit codes" below) still forbids for these three.

`FORGECTL_CAPS=all` no longer covers `merge-feature`, `set-ci`, `set-review`, `set-default-branch` or `import` — gate authority for those five moved entirely behind flowd (`docs/technical/daemon.md`), and no environment variable on this loop's own process can grant it any more. For the loop to run unattended end to end (dispatch → collect → merge), the **operator** sets a `/etc/flowd/policy.yaml` entry once, out of band, before starting the loop, naming this caller's uid, the project, and the gate commands it needs (see "Gate authority: an operator-set flowd policy" below for the exact stanza). Once that entry exists, every gate-family command this loop runs is checked against it automatically — there is nothing left for the loop's own prompt or environment to do about it.

A **worker subagent** claimed one feature to implement is a different caller and does not inherit either grant. Never tell a worker to set `FORGECTL_CAPS`, and never have it attempt a gate-family command at all; its forgectl calls run under the ambient default (`spec`+`plan`), which is exactly enough to claim its worktree, sync its own branch, and read/write its own feature's spec fields. Its prompt should say plainly that `merge-feature`, `set-ci`, `set-review`, `set-default-branch`, and every `replan`-gated command (`bump`, `add-dependency`, `remove-feature`, …) are the outer loop's job, not the worker's — a worker that hits one of those and reaches for more capability to push through has misread its assignment and should stop and report back instead. There is no self-grant available for it to reach for even if it tried: a worker's own environment cannot touch flowd's policy any more than the outer loop's can.

### Wave size is forgectl's call

Dispatch the whole touchpoint-approved wave each cycle — `select-batch --explain` is the deterministic concurrency boundary; never manufacture parallelism beyond it. In this repo `parallel_safe` is false on every feature (granted only via replan), so waves are typically one feature at a time; the loop widens automatically as the plan's parallel policy widens. `forgectl lease-batch` (step 2 above) is what actually claims the wave; the older pattern of claiming each feature separately is superseded for this loop's own dispatch and survives only as the manual fallback in "Running several features at once" below, for a wave you assemble by hand across independent workers.

### Running several features at once

Several workers can drive this loop against one plan at the same time. The store is shared whichever checkout they run from — it resolves through the repository's common git dir, so a linked worktree finds the same `<root>.plan` as the main checkout, and a concurrent save that loses the race exits 4 and just wants the command re-run. Three things have to hold for a wave to be worth running, and forgectl enforces none of them.

**A distinct `$FORGECTL_AGENT` per worker.** It is the name half of the agent id a claim is recorded under. Leaving it unset no longer collapses your workers into one caller — each process gets an `anon-…` nonce — but it does make the ledger unreadable, since nothing on the `claimed_by` line says which worker is which. Set it per invocation (`FORGECTL_AGENT=worker-1 forgectl claim <id>`) or in each worker's `.claude/settings.json` `env` block — an `export` in one Bash call is gone by the next. `Claimed <id> for <caller>` is where a worker checks which of the two happened.

**One worktree per feature, and a claim to go with it.** `forgectl ensure-worktree <id>` creates `../wt-<id>` on the feature's branch and refuses if another worktree already holds that branch, `forgectl find-worktree <id>` returns the path, and `forgectl worktree-status` reports each feature worktree clean or dirty — the only command that surfaces uncommitted feature work, since `check-clean` answers for trunk alone. One checkout cannot be on two branches. A worktree is not a claim, though: `ensure-worktree` writes nothing to the ledger, so a wave you picked by touchpoint and fanned out with it is invisible to every other worker until each feature is claimed. Run `FORGECTL_AGENT=worker-N forgectl claim <id>` per feature — that is what `worktree-status` reads back, and a worktree whose row says `UNCLAIMED` is work nothing is stopping a second worker from starting.

**A wave whose files don't overlap.** `forgectl select-batch` compares `expected_touchpoints` for the wave it proposes, and `forgectl show-feature <id>` prints one feature's. Nothing checks a wave you assembled by hand: `ensure-worktree`, `claim` and `merge-feature` will each take a feature whose files another in-flight feature is already editing. Overlap doesn't cost anything while the workers are editing, because each has its own worktree; it costs at the end, when merges serialize on trunk and the second feature's diff conflicts at `merge-feature` time, long after both workers thought they were done.

**Redirecting a worker you already dispatched is not the same call as dispatching one.** The tool that spawns a worker and the tool (if any) that resumes an already-running one are not interchangeable, and a coordinator's own tool layer may not reject the wrong one: an unrecognized parameter can be silently ignored rather than refused, so a call that looks like "redirect worker-N" can instead spawn a brand-new, fresh-context agent that knows nothing of worker-N's progress — while worker-N keeps running. Both are now writing into the same `../wt-<id>` worktree with no coordination between them. Before trusting that a redirect landed, verify it: list running agents and confirm there is exactly one live process for that feature, and check the worktree's actual diff (`git status`/`git diff --stat`) is a single coherent change, not two interleaved ones. If a worker's own self-check ever reports files changing under it that it did not touch, that is this hazard — the correct response is to stop and let exactly one writer continue, never to add a third.

`forgectl select-batch` proposes a wave of its own — one primary pick, the only one `--claim` claims, plus speculative picks drawn from features that are `parallel_safe` and sit in a different group from the primary. `parallel_safe` gates that speculative slot and nothing else; it is `false` on every feature `add-feature` creates, and set with `forgectl set-parallel-safe <id> --safe true`, which needs `replan`. `show-plan`'s READY NOW header reports "N ready, wave of M" — the two are different facts, since ready only asks whether a feature's dependencies are closed while the wave asks whether it can run *alongside* the primary, and a plan nobody has flagged `parallel_safe` can read ten ready with a wave of one. **Ask `forgectl select-batch --explain` "why is my wave narrow"**: it lists every ready feature the wave left out and the actual reason — not parallel-safe, same group as the primary, a touchpoint conflict naming the paths, or claimed by someone else — reusing the exact selection code rather than a guess, and the plain (non-`--explain`) output still names the single most common cause in one line when the wave has narrowed all the way to one.

A speculative pick also has to be disjoint from the rest of the wave on `expected_touchpoints`, compared as path prefixes so a feature naming a directory collides with one naming a file inside it. A candidate that declares nothing is refused the slot rather than assumed safe. Each refusal prints as `SKIP <id>: <reason>` under the picks — the shared path when both sides declared, the empty declaration when one did not — so a short wave says why it is short. Three things still stay with you. The primary pick is never gated on touchpoints — plan order owns it, and a `bump-now` head can be several features at once, so two bumped features naming the same file are both handed out with no `SKIP` line. The comparison is between two *declarations*, so a file neither feature listed in `expected_touchpoints` is a collision `select-batch` cannot see. And `forgectl audit-features` reports `missing expected_touchpoints` only from `specced` onward — on a `proposed` feature, which is what a bare `add-feature` leaves, it says `missing acceptance_criteria` and nothing about the empty list, so `select-batch`'s own `SKIP` line is where you find out. `validate-feature` and `show-feature` are quiet about it too — all three checked against the binary, not assumed.

The dirty-trunk refusal on `select-next`, `select-batch` and `ensure-worktree` is about the working tree the process is standing in, not a shared lock: it fires only in the main checkout with `HEAD` on trunk, so a worker running from `../wt-<id>` is never refused however dirty the main checkout is. Don't read a successful selection as evidence trunk is clean, and don't wait for a stall that will only ever hit whoever runs from the main checkout.

### Fleet awareness: peers, claim identity, and where CI actually ran

Everything above — claiming, worktrees, sync, merge — works exactly the same with zero peers as with several: that's the single-player default, and nothing below changes it for a solo user. A checkout where `forgectl node init` has never run has no node identity at all; `Claimed <id> for <caller>` and `show-feature`'s `Claim:` line then just name the agent (`worker-1`), because a node-less checkout falls back to the bare agent name (`forge_core::node::agent_id`). Don't read the rest of this section as something a solo session needs to worry about.

A fleet starts when `forgectl node init` gives this checkout a persistent Ed25519-derived id (`forgectl node show` prints it, `forgectl node list` shows the roster) and an operator names at least one peer explicitly — peers are admitted (`forgectl node pair`/`join`), never auto-discovered, and then named by hand on the commands that talk to them: `--peer <node-id>=<path-to-its-plan-store>` on `who-holds`, `sync-plan`, `peers`, and `ci-worker`; `--peer-repo <node-id>=<path-to-its-code-repo>` on `ci-enqueue`. Once a node has an id, that id prefixes every claim it takes — `<node-id>/<agent-name>`, e.g. `Claimed demo for e691333.../worker-1`. `show-feature <id>` and `worktree-status` print the same `Claim: claimed by <node-id>/<agent-name> (<age>)` line; that is where "which node holds this feature" comes from — there's no separate fleet-only view of it.

**Claim acknowledgement is not optional to check.** `forgectl claim <id>` (and `select-next --claim` / `select-batch --claim`) only report success after the write to the shared plan store actually lands — a losing race exits 4, never a silent no-op — so the printed `Claimed <id> for <caller>` line, naming *your own* worker, is the acknowledgement. Don't start a worker on a feature before its own name has appeared in that line. On a fleet this is the whole guard: two nodes can legitimately race the same feature, and the one whose ack line doesn't name it lost and must not start work.

**CI may execute on a node other than the one that queued or reads it.** The ordinary `sync-branch` → `run-ci` → `sync-all` path (what this command's step 3 uses) always runs CI on whichever node invokes it — that's single-player behavior, unaffected by fleet size. The fleet-aware path is separate and explicit: `forgectl ci-enqueue` publishes a step any node's `ci-worker` can pull (pushing the commit to every named `--peer-repo` first, so a worker never claims a job it can't build); `forgectl ci-worker` claims and runs the earliest queued step its own `runs-on` labels and free slots allow, using the same acknowledged-claim protocol `forgectl node claim` exposes directly to decide who wins a contested job; `forgectl ci-exec` runs one step statelessly (no plan access at all), for dispatching to a bare machine over ssh. `forgectl peers` shows each named node's live slots/load/free resources and what it's *currently* running — good for "is anyone else about to pick this up," not a history of past runs.

**Reading a result a peer produced needs no special step of its own.** A CI result is recorded in the plan store keyed by `(sha, workflow, image, step)` — never by which node computed it, so there is no field anywhere naming the node a given green/red came from. When nodes share one plan store (worktrees of the same checkout, which is this repo's normal case), a peer's result is already there the moment it's written; `sync-branch`/`sync-all`/`check-merge-ready` read it exactly like a local result — no different command. When nodes keep separate plan stores on separate machines, `forgectl node sync-plan --peer <node-id>=<path>` pulls a peer's plan branch (results and claims both) into this node's own store first — that's the one genuinely fleet-specific step, and it requires `forgectl peer-status` to have already run on the peer, since `sync-plan` refuses outright when it can't confirm protocol-version compatibility. If you actually need to know which machine ran a step, the per-node CI log (`forgectl ci grep`, `forgectl ci cost`) only ever covers *that* node's own runs — there's no cross-node query for it today.

### Work that isn't a feature yet

Sometimes work happens in the trunk working tree before any feature tracks it — a quick fix, an exploration that grew, edits made before anyone thought to plan them. forgectl has no route for that on its own: `merge-feature` merges a *branch*, and never commits a working tree. Left alone those edits are tracked by nothing, merged by nothing, and pushed by nothing.

`forgectl capture <id>` is the on-ramp. It commits trunk's working tree onto a new branch, registers it as an adhoc feature with its branch SHA recorded, and leaves trunk clean. `forgectl capture <id> -- <paths>` captures only some paths, so a tree holding two unrelated concerns becomes two features rather than one blob commit. `/forgectl:capture` walks the whole shape.

`forgectl check-clean` reports what is currently stranded, attributed to the features whose touchpoints cover each path. `select-next`, `select-batch` and `ensure-worktree` refuse to hand out new work while trunk is dirty — starting on a dirty base strands those edits where no branch will carry them. `--allow-dirty` overrides when the dirt is genuinely unrelated.

### Pushing: automatic after a merge, yours the rest of the time

`forgectl merge-feature <id>` pushes the trunk branch to `origin` itself, right after the local merge, whenever an `origin` remote is configured. This lives in `merge-feature` rather than a plugin hook, so it happens the same way whether the caller is Claude Code, a `workctl`-supervised loop, or anything else that shells out to it — not just Bash commands run directly in this session. **After a merge, don't push yourself** — it's redundant and produces a confusing double-push message. Pass `--no-push` to keep a merge fully local.

At any other time pushing is yours to do — `merge-feature` only pushes as a side effect of an actual merge. Nothing pushes a feature branch that hasn't been merged yet, and nothing pushes trunk if no merge ran. Use `forgectl backup` (or `/forgectl:backup`) for the trunk — also the right tool after a `--no-push` merge, or when the automatic push failed. It resolves the configured trunk itself and runs the same push `merge-feature` does, so nothing outside the binary has to know what the trunk is called; `forgectl backup <branch>` pushes a named branch instead, which is how a long-running feature branch gets backed up before it is merge-ready. `forgectl capture <id> --push` pushes as part of capturing. Don't compose `git push` yourself, and don't assume the trunk is called `main`.

### Before a change to the plan's file format: read the history, don't export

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

### Recovery only: if `gh` muscle memory takes over

Everything above is the actual workflow — plan with `forgectl`, not `gh`. If a `gh` command still slips out of habit from another repo, `forgectl` recognizes a pinned set of `gh` command paths (`pr create`, `issue list`, `repo view`, and the like) ahead of its own argument parsing and answers with one line naming the canonical `forgectl` command or doc to use instead — it exists purely as a recovery net for that mistake, not as a second, gh-shaped way to run this workflow, and it's never surfaced in `--help`. A few of those paths (`pr list`, `pr checks`, `pr merge`) answer directly from forgectl's own plan/CI/merge data instead of just printing a pointer, but they still never touch GitHub — go back to the canonical commands above rather than lean on any of this. `forgectl gh-map` (also hidden) lists everything this recovery layer currently recognizes, if you want to check; it's a fixed, reviewed list, not live coverage of all of `gh` — anything outside it just hits forgectl's ordinary "unrecognized" error.

## Explicit commands

For direct control instead of conversational flow, this plugin provides:

| Command | Does |
| --- | --- |
| `/forgectl:demo-loop` | Demo the forgectl-only loop — this command (one bounded turn per invocation; the scheduler's re-invocation continues it). `workctl run` is the production loop |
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

Commands that **re-wire the DAG** are gated behind a `replan` capability that is *not* granted by default. The reason is structural: an agent handed a single feature to implement should not be able to reorder the plan it was handed a slice of, and "the agent decided to reprioritize the project" is a failure mode that's very hard to notice after the fact. This is exactly why the split in "Capability posture" above runs between the *outer loop* and the *workers* it spawns, not between forgectl and its caller in the abstract: the outer loop is the operator's own coordinator and is assumed to hold the full `$FORGECTL_CAPS` grant, while a worker handed one feature is the "agent handed a single feature" this paragraph is about, and never gets `replan` — and neither of them can get gate authority from this environment variable at all any more, outer loop included.

Three families come from `$FORGECTL_CAPS` (comma- or space-separated; `all` grants all three):

| Capability | Gates | Default |
| --- | --- | --- |
| `spec` | `set-problem`, `set-criteria`, `set-test-plan`, `set-handoff`, `set-risk`, `set-kind`, `set-touchpoints`, `set-spec-quality` | granted |
| `plan` | `add-feature`, `add-group`, `group-add-feature`, `group-add-child`, `adhoc-start`, `capture`, `set-group-serialization-reason` | granted |
| `replan` | `add-dependency`/`remove-dependency`, `group-remove-feature`/`group-remove-child`, `set-group-depends`/`remove-group-depends`, `set-parallel-safe`, `set-parallel-group`, `set-group-parallel`, `add-parallel-group`/`remove-parallel-group`, `set-group-scout-feature`, `bump`, `bump-now`, `clear-bump-now`, `reopen`, `adhoc-integrate`, `remove-feature` | **denied** |

A fourth family, `gate` (`set-ci`, `set-review`, `merge-feature`, `set-default-branch`, `import`), is not on this list — `$FORGECTL_CAPS=all` does not include it, and `$FORGECTL_CAPS=gate` is a rejected, unknown token (exit 2). See "Gate authority: an operator-set flowd policy" below.

This table is written out by hand and `forgectl show-capabilities` generates the same lists from the gate itself, so where they disagree the command is right. Note where the line actually falls around groups: putting work *into* one is `plan` and granted, taking it back out is `replan` and denied. "Default" here is the forgectl binary's own unset-`$FORGECTL_CAPS` default; this command's outer loop overrides it with the standing `FORGECTL_CAPS=all` posture described above, on its own commands only.

Unset `$FORGECTL_CAPS` means the default grant (`spec` + `plan`). Set-but-empty (`FORGECTL_CAPS=`) grants nothing — the read-only posture. Queries and everything that records git/CI reality without declaring a verdict on it (`sync-*`, `run-ci`, `set-branch`, `ensure-worktree`, …) are never gated: they describe reality rather than reshaping the plan.

Run `forgectl show-capabilities` to see what the current caller holds for `spec`/`plan`/`replan`. A refusal for one of those three exits 3 and names the command, the capability, and what to grant. `show-capabilities` shows `gate` too, marked `[pol]` rather than `[yes]`/`[NO ]`, because this environment variable never decides it either way.

### Gate authority: an operator-set flowd policy

`set-ci`, `set-review`, `merge-feature`, `set-default-branch` and `import` are checked against the node's own flowd daemon over its unix socket, not against `$FORGECTL_CAPS` — `docs/technical/daemon.md` §4/§7 is the full protocol. An operator grants this loop's caller the gate commands it needs **once, out of band, before starting the loop**, by adding an entry to that node's `/etc/flowd/policy.yaml`:

```yaml
gate:
  - uid: 1000                          # the uid this loop's forgectl processes run as
    project: ctl                       # or "*" for every project on this node
    commands: [merge-feature, set-ci, set-review, set-default-branch, import]
    features: ["*"]                    # optional; restrict to specific feature ids
    # expires_at: 2026-12-31T00:00:00Z # optional; absent = never expires
```

Both `/etc/flowd/config.yaml` and `policy.yaml` are re-read on every request, so a revoked entry takes effect on the very next gate command this loop runs — no restart needed, on either side. With no matching entry, every gate-family command refuses with exit 3, naming this exact stanza in its own message; an expired entry is named as expired, not silently treated as absent. flowd not running refuses cleanly by name (`systemctl status flowd`; is this uid in `flowd-clients`?) — there is no fallback to any local check. None of this is something the loop's own prompt, environment, or a worker subagent can create or work around: it is entirely the operator's file, on the operator's node.

### Exit codes

`forgectl` and `workctl` mean the same thing by these, and a mutating command's status is the only place a *lost* mutation shows up — the change reported on stdout lives in the process's memory until the save lands.

| code | meaning |
| --- | --- |
| 0 | it worked |
| 1 | `tree-status`: the trunk working tree is dirty. Elsewhere: an import or a load failed |
| 2 | `FORGECTL_CAPS` could not be parsed (includes the retired `gate` token) |
| 3 | `spec`/`plan`/`replan`: the command needs a capability this caller does not hold. Gate-family: flowd's own `/etc/flowd/policy.yaml` has no matching entry (or it expired) |
| 4 | **the mutation was refused**: another forgectl/workctl process reached those entities first, or the plan checkout had to be restored. Nothing was written over — run the same command again |
| 5 | **the mutation failed**: the store is at a plan format this build must not write, its path is occupied, `local.json` will not parse, or git/the disk said no. Re-running will not help until a human deals with what the message names |
| 128 | `tree-status`: the question does not apply here (not a repo, not forge-managed, a linked worktree, or HEAD off trunk) |

A 4 is the one worth retrying automatically, and the only one. Retrying a 5 loops.

**Do not self-grant `$FORGECTL_CAPS` in reaction to a refusal.** It's trivially self-granted — that's exactly why granting it must be a deliberate, prior decision, not a workaround reached for the moment a gate refuses you. This binds a worker subagent absolutely: it never sets `FORGECTL_CAPS` itself, on any command, for any reason (see "Capability posture" above). It binds the outer loop too, for anything beyond the standing `FORGECTL_CAPS=all` posture it was started with — if a `spec`/`plan`/`replan` command is still refused under that grant, something is wrong (a stale build, a misspelled capability name) and the fix is to find out why, not to add more capabilities. `$FORGECTL_CAPS` was never a way to self-grant gate authority to begin with, and is even less so now: `all` never included it, and `gate` as a token is rejected outright. On a gate-family refusal — from either the outer loop or a worker — there is nothing to self-grant at all: report the refusal (it already names the `/etc/flowd/policy.yaml` stanza) and hand it to the operator, the same way "outside this command's own loop" advice always applied to `replan`. `$FORGECTL_AGENT` grants nothing — in a refusal it only labels who was refused. It is not inert, though: it is the identity claims are recorded under, so give each worker a distinct one on the command itself (`FORGECTL_AGENT=<name> forgectl claim <id>`) or in its `.claude/settings.json`.