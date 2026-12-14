# Engineering plan

Status: canonical, written 2026-10-19. This is the order in which ctl reaches
its goal: four milestones in priority order, each with its goal, the plan
features that deliver it, and the test that says it is done. `forgectl show-plan` is the
live status of every feature named here. Where this page and the plan disagree
about status, the plan wins.

## Goal

An operator installs flowd on one Linux node, points `workctl run` at a
repository with specced features in a forgectl plan, and walks away. They come
back to a trunk with those features merged in dependency order. Every merge is
backed by a green containerised gate that flowd ran and recorded. A feature the
loop cannot finish is parked with a named reason, never held for approval.
Nothing an agent process can set, read or send over a socket gives it the power
to merge, push or reach a secret. That last sentence holds on the protected
install profile only ([`technical/daemon.md`](technical/daemon.md#2-boundary-claims-stated-precisely)
§2, §9.1): a same-user install runs flowd as the agent's own uid, so its
config, keys and ledger are the agent's files, and a run it records is
developer evidence.

The thesis behind the goal: agents driving development through ctl spin less on
project management and git than the same agents driving it through a hosted
forge. Measuring it comes after the four milestones ("After the milestones").

## Milestones

Priority order, set 2026-10-19:

1. A useful flowd for every consumer.
2. Autonomous workctl and forgectl.
3. contextctl fully functional.
4. Monorepo agent sessions dogfooding these tools.

Plan ranks enforce the order: milestone 1 features are rank -30 (its blocker
-31), milestone 2 rank -20, milestone 3 rank -10. Milestone 4 is work in the
monorepo, not in this plan. A later milestone may start early on a second
worker when its files do not overlap. When the ranks and this page disagree,
fix one of them.

### 1. A useful flowd for every consumer

Goal: any repository on any node can install flowd as an ordinary user and use
it as its CI gate. A run gets exactly the network, images, crates and secrets
it was granted, releases what it held when it ends, and reports refusals by
name. This is the clause of the goal that says every merge is backed by a
green containerised gate that flowd ran, made true for consumers and not only
for ctl.

Why first: every other tool rests on flowd. Today the monorepo cannot pass
`forgectl run-ci`, merges by hand through a manual gate, and primes its cargo
cache by hand on every `Cargo.lock` change.

| Feature | Delivers |
|---|---|
| `docker-api-job-keeps-granted-egress` | a docker API job with the network grant still reaches the egress network (the monorepo's blocker, rank -31) |
| `docker-proxy-granted-egress-via-flowd-proxy` | that egress goes through flowd's proxy |
| `docker-api-images-from-node-registry` | docker API images come from the node registry |
| `oci-registry-sync-command` | a new registry pin is stocked without a restart |
| `ci-uses-host-compile-store`, `ctl-ci-uses-provided-rustc-cache` | CI compiles through the host's compile store and the installed wrapper |
| `flowd-ci-elastic-cpu-cap` | a CI job's CPU cap follows the host's free capacity |
| `secret-delivery-mount-holders-released`, `flowd-orphan-custody-hardening` | holder files and slots are released when a step ends |
| `ci-scratch-mount-world-writable` | a mount over the system temp dir keeps its sticky, world-writable mode |
| `flowd-messages-name-loaded-config` | refusals name the config file actually loaded |
| `ci-scheduled-and-tag-triggered-runs` | a project can run a CI profile nightly or on a release tag |
| `no-root-assumptions`, `ctl-unprivileged-by-default` | no root and no system layout assumed by flowd, forgectl, workctl or the installer |

Done: `oci-fill-off-the-startup-path` (merged 2026-10-19). Already built: the
protected install and its clean-VM test (`clean-vm-install-test`,
`protected-install-profile`).

Exit test: on a clean node, as a user with no root, the monorepo's
`forgectl run-ci` goes green with no cache primed by hand. In that run a job
with a network grant reaches its allowed hosts and cannot reach a listener on
the host. When the run ends flowd reports no slot, holder file, container or
network still held. The next monorepo merge goes through
`forgectl merge-feature` on that recorded run, and the manual gate is
removed.

### 2. Autonomous workctl and forgectl

Goal: workctl and forgectl take a repository's plan from claim to merge with
no one watching. Every green verdict means what it says, a stuck unit is
parked with a reason and never races its own retry, and the plan's record of
what merged is exact. This is the goal's "walks away" clause: the gate is the
approval, so the gate and the loop must be trustworthy.

| Feature | Delivers |
|---|---|
| `ci-report-counts-skips` | every skipped test named with its reason; an undeclared skip fails the gate |
| `merge-feature-checks-merged-tree` | `merge-feature` refuses a verdict that does not contain current trunk |
| `adopt-merged-requires-branch-tip` | `adopt-merged` refused a commit without the branch tip (the command was removed by `forgectl-adopt-merged-removed`) |
| `workctl-outer-timeout-runtime-cancellation` | an outer timeout kills the unit it started before the claim is touched |
| `workctl-vendor-login-profiles` | a job chooses which vendor login its sandboxed agent uses (waits on `no-root-assumptions`) |
| *needs a feature* | a defeat-run test for every "Prevented" line in [`technical/daemon.md` §2](technical/daemon.md#2-boundary-claims-stated-precisely) and every row of the confinement table in [`architecture.md`](architecture.md#what-is-confined-and-what-is-not) |
| *needs a feature* | an unattended `workctl run` refuses `--debug-no-sandbox`; the agent container never sees flowd's config, keys, ledger or the docker socket |
| `stopgap-retirement` (`wontfix`; reopen it) | the recorded unattended, sandboxed `workctl run` on this repository, then removing the plugin loop surfaces that stand in for it (`plugin-loop-stopgap` stays `wontfix`) |

Exit test: one recorded `workctl run`, with its agent sandboxed, merges a
feature of this repository with no human input. The defeat-run feature above
has turned the "Prevented" lines of `daemon.md` §2 and the rows of the
confinement table into a table with one test id per guard, and deleting any
guard in it turns that test red. Not every guard is a test: a clause that
holds only on the protected profile is listed as such, with the profile check
that refuses it elsewhere.

### 3. contextctl fully functional

Goal: work that outlives one agent session continues from durable, governed
context instead of starting over. A later session picks up where an earlier
one stopped, with what it knew, and nothing stale or unauthorised leaks in.
This extends the goal from features that fit in one run to work that spans
many. The requirements are in [`technical/contextctl-requirements.md`](technical/contextctl-requirements.md), and
its §17 traces each requirement to the feature that delivers it.

| Feature | Delivers |
|---|---|
| `ctx-maintained-projections` | projections refresh without overwriting curator work |
| `ctx-retention-export` | backup, import and deletion rules for portable state |
| `ctx-governed-proposals` | corrections accepted only through authorised proposals |
| `ctx-workctl-adapter` | workctl prepares, captures and hands off context |
| `ctx-bounded-maintenance` | bounded, repeatable refresh and challenge propagation |
| `ctx-company-profile`, `ctx-support-profile` | the company knowledge and customer support profiles |
| `ctx-continuation-qualification` | the first durable continuation, qualified end to end |
| `ctx-continuation-evaluation` | the coding comparison with and without contextctl, against a plain maintained handoff |

Exit test, in two parts. First, `ctx-continuation-qualification`'s
end-to-end test passes in CI: one protected separate-identity deployment,
driven through the independent coding adapter, surviving every named crash,
retry, race, intake, change and cross-scope case (the operator reshaped this
on 2026-10-20; the preregistered comparison and its release decision moved to
`ctx-continuation-evaluation`). That proves coding continuation survives its
boundaries and nothing more: its handoff records (audit of 2026-10-08) that
maintained projections are not its prerequisite. Second,
`ctx-company-profile` and `ctx-support-profile` are merged with their
preregistered margins met, which is where §17 of the prd puts the
authority, applicability and leak checks (R4, R7, O1, O2, O4–O6).

### 4. Monorepo agent sessions dogfood the tools

Goal: the monorepo's own agent sessions do their daily work through flowd,
forgectl, workctl and contextctl, with no hand-run gates, no hand-primed caches
and no stopgap loops. This is the whole goal demonstrated on the largest
consumer, by the agents that use it every day.

This milestone is delivered in the monorepo. ctl's part is to fix what those
sessions find: each defect is filed in this plan's Consumer findings group and
ranked into milestone 1, 2 or 3 by what it breaks.

Exit test: for one week of monorepo work, every merge goes through
`forgectl merge-feature` on a green flowd run, the sessions run under
`workctl` with their agents sandboxed, and they resume through contextctl.

## After the milestones

The thesis measured. The matched-corpus harness is built
(`matched-corpus-evaluation`, `crates/eval`), and the metrics and two-arm
design are in [`plan/phase2-ctl-plan.md`](plan/phase2-ctl-plan.md), Phases 0
and 2. `ctx-continuation-evaluation` built the coding gate on top of it and
runs a fixed-seed fixture through all three arms, which is a demonstration of
the gate and not a result: no real harness, model or repository workload has
been run on either arm, and the gate holds the release until one is. Doing
that — spending the model budget on a real corpus and recording the report —
is the operator-run step that remains, and it is not ranked.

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
