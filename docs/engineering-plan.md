# Engineering plan

Status: canonical, written 2026-10-19. This is the order in which ctl reaches
its goal: six milestones, each with what it delivers, the plan features that
deliver it, and the test that says it is done. `forgectl show-plan` is the
live status of every feature named here. Where this page and the plan disagree
about status, the plan wins.

## Goal

An operator installs flowd on one Linux node, points `workctl run` at a
repository with specced features in a forgectl plan, and walks away. They come
back to a trunk with those features merged in dependency order. Every merge is
backed by a green containerised gate that flowd ran and recorded. A feature the
loop cannot finish is parked with a named reason, never held for approval.
Nothing an agent process can set, read or send over a socket gives it the power
to merge, push or reach a secret.

The thesis behind the goal: agents driving development through ctl spin less on
project management and git than the same agents driving it through a hosted
forge. Milestone 6 measures it.

## Milestones

The milestones run in this order. Each one opens with its goal: what is true
when it is done, and which part of the overall goal that secures. Milestones 1
and 2 run together: the plan ranks contextctl's features first (rank -6), with
the consumer CI fixes behind them. From milestone 3 on, a later milestone may
start early on a second worker when its files do not overlap, but it does not
land ahead of an earlier milestone's exit test. Ranks in the plan are what
enforce this order; when they disagree with this page, fix one of them.

### 1. Consumer CI runs green

Goal: any repository that uses ctl can rely on `forgectl run-ci` as its only
gate. A green run means the project's own tests passed in flowd's sandbox,
with the network, images and crates the project was granted and nothing more.
This is the "every merge is backed by a green containerised gate that flowd
ran" clause of the goal, made true for consumers and not only for this repo.

Why first: the monorepo cannot pass `forgectl run-ci`. It merges by hand
through a manual gate, and every `Cargo.lock` change needs a cargo cache primed
by hand. Every consumer of ctl hits the same CI runtime.

Delivers: a docker API job that keeps the egress it was granted, a node
registry that never holds flowd's startup, images and crates fetched through
the node, and CI resources that are released and sized correctly.

| Feature | Delivers |
|---|---|
| `docker-api-job-keeps-granted-egress` | a docker API job with the network grant still reaches the egress network (the monorepo's blocker) |
| `docker-proxy-granted-egress-via-flowd-proxy` | that egress goes through flowd's proxy |
| `oci-fill-off-the-startup-path` | flowd binds its socket before the registry fill |
| `docker-api-images-from-node-registry` | docker API images come from the node registry |
| `oci-registry-sync-command` | a new pin is stocked without a restart |
| `ci-uses-host-compile-store`, `ctl-ci-uses-provided-rustc-cache` | CI compiles through the host's compile store and the installed wrapper |
| `flowd-ci-elastic-cpu-cap` | a CI job's CPU cap follows the host's free capacity |
| `secret-delivery-mount-holders-released`, `flowd-orphan-custody-hardening` | holder files and slots are released when a step ends |
| `ci-scratch-mount-world-writable` | a mount over the system temp dir keeps its sticky, world-writable mode |
| `flowd-messages-name-loaded-config` | refusals name the config file actually loaded |
| `ci-scheduled-and-tag-triggered-runs` | a project can run a CI profile nightly or on a release tag |

Exit test: the monorepo's `forgectl run-ci` goes green on a clean node with no
cache primed by hand, and the monorepo drops its manual gate.

### 2. contextctl continuation

Goal: work that outlives one agent session continues from durable, governed
context instead of starting over. A later session picks up where an earlier
one stopped, with what it knew, and nothing stale or unauthorised leaks in.
This extends the goal from features that fit in one run to work that spans
many.

Why: contextctl is the durable context layer the loop needs for work that
outlives one session. Its primitives are built. The first durable continuation
is not yet proven.

| Feature | Delivers |
|---|---|
| `ctx-maintained-projections` | projections refresh without overwriting curator work |
| `ctx-retention-export` | backup, import and deletion rules for portable state |
| `ctx-governed-proposals` | corrections accepted only through authorised proposals |
| `ctx-workctl-adapter` | workctl prepares, captures and hands off context |
| `ctx-bounded-maintenance` | bounded, repeatable refresh and challenge propagation |
| `ctx-company-profile`, `ctx-support-profile` | the company knowledge and customer support profiles |
| `ctx-continuation-qualification` | the first durable continuation, qualified end to end |

Exit test: `ctx-continuation-qualification` passes.

### 3. Gates that cannot lie

Goal: a green verdict means exactly what it says. It covers the tree trunk
will have after the merge, it names every test that did not run, and every
boundary the docs claim has a test that fails when the boundary is removed.
This is what lets the goal say "no human in the loop": the gate is the
approval, so the gate must be trustworthy.

Why: a green gate is the only thing that authorises a merge. A gate that stays
green when its guard is deleted, or that covers a tree trunk will not have,
authorises the wrong thing.

Delivers: skipped tests named and gated, merge verdicts that cover the merged
tree, and a merge record that cannot point at a commit without the work.

| Feature | Delivers |
|---|---|
| `ci-report-counts-skips` | every skipped test is named with its reason, and an undeclared skip fails the gate |
| `merge-feature-checks-merged-tree` | `merge-feature` refuses a verdict that does not contain current trunk |
| `adopt-merged-requires-branch-tip` | `adopt-merged` refuses a commit without the branch tip |
| *needs a feature* | a defeat-run test for every "Prevented" line in `technical/daemon.md` §2 and every row of the confinement table in `architecture.md` |

Exit test: deleting any guard named in `daemon.md` §2 or the confinement table
turns at least one test red.

### 4. Unprivileged by default

Goal: an operator installs and runs ctl as an ordinary user, with no root,
no system paths and no shared credentials, and each agent signs in to its
vendor with its own login. This is the "an operator installs flowd on one
Linux node" clause of the goal, for the node an operator actually has.

Why: the goal is an operator's install, not a root-owned system layout. Code
that assumes root, or a path under `/etc` or `/var`, fails on a developer node
and blocks per-agent vendor logins.

Already built: the protected install and its clean-VM test
(`clean-vm-install-test`, `protected-install-profile`).

| Feature | Delivers |
|---|---|
| `no-root-assumptions` | no operation is bound to the root user or a root-owned path |
| `ctl-unprivileged-by-default` | flowd, forgectl, workctl and the installer default to the user's own layout |
| `workctl-vendor-login-profiles` | a job chooses which vendor login its sandboxed agent uses (waits on `no-root-assumptions`) |

Exit test: a clean VM, as a user with no root and no system layout, installs
ctl and runs one feature from claim to merge.

### 5. Unattended dogfood

Goal: this repository is developed the way the goal describes. `workctl run`
claims, implements, gates and merges its features with no one watching, and
the stopgap loops are gone. This is the whole goal demonstrated once, on the
project that builds it, before it is claimed for anyone else.

Why: `workctl run` has never been recorded driving a feature of this
repository from claim to merge through flowd with no human input. Until it is,
the goal is a claim about other people's repositories that this one does not
meet.

| Feature | Delivers |
|---|---|
| `workctl-outer-timeout-runtime-cancellation` | an outer timeout kills the unit it started before the claim is touched, so a stale attempt cannot race a new one |
| *needs a feature* | the recorded unattended run on this repository, and then deleting the plugin loop surfaces that stand in for it (`plugin-loop-stopgap` and `stopgap-retirement` are both closed as `wontfix`) |

Exit test: one recorded `workctl run` merges a feature of this repository with
no human input, and the plugin loop surfaces are removed.

### 6. The thesis measured

Goal: a number, with spread, for how much less agents spin on project
management and git through ctl than through a hosted forge, on the same
tasks, models and budgets. This turns the reason ctl exists from a claim into
evidence, and it says whether the milestones before it were worth it.

Why: the thesis is the reason ctl exists, and it has no measured result.

Already built: the matched-corpus harness (`matched-corpus-evaluation`,
`crates/eval`: runner, metrics, report). The metrics and the two-arm design are
in [`plan/phase2-ctl-plan.md`](plan/phase2-ctl-plan.md), Phases 0 and 2.

| Feature | Delivers |
|---|---|
| *needs a feature* | the harness run on both arms (ctl and a hosted forge) with fixed models, budgets and snapshots, at least five runs each, and the report recorded |

Exit test: a committed report compares both arms on every metric, with spread.

## Rules for working the plan

- The plan decides the next feature: rank, then dependencies and group gates.
  A change to that order is a replan. A request from another session files a
  feature. It does not reorder the queue.
- A defect a consumer hits is filed in the plan's Consumer findings group, with
  criteria, a test plan that includes a defeat run, and a handoff.
- A feature is done when its criteria are met, real tests cover it, and a defeat
  run shows the test goes red without the guard. The three host gates and the
  per-feature loop are in the repository `AGENTS.md`.
- A merge that completes a plan group is a release: bump, build, install,
  restart flowd, tag, push (`AGENTS.md`, "The release cycle"). Work is driven
  only by the installed binaries on `PATH`.
- There are no pull requests and no review gate.

## Keeping this page true

- When a milestone's exit test passes, mark it done here with the date and the
  evidence (the run, the report, the merge).
- When a feature named here is merged, removed or renamed in the plan, update
  its row. When a "needs a feature" row gets one, put the id in.
- Direction changes go here. Design decisions go in the document that owns the
  topic in [`README.md`](README.md).
