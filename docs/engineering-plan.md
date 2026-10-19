# Engineering plan

Status: canonical, written 2026-10-19. This is the one document that says
what ctl is building, in what order work is chosen, and how a change reaches
the installed binaries. It owns direction and process. It does not own
status: `forgectl show-plan` is the live, ordered work list, and a number in
this page is a dated snapshot of it.

## Where the truth lives

| Question | Owner |
|---|---|
| What is the next feature, what is ready, what is done? | `forgectl show-plan`, from the plan store (`../ctl.plan`) |
| Why is the system shaped this way? | [`architecture.md`](architecture.md), then the owner of the topic in [`README.md`](README.md) |
| What is proven in code and what is only specified? | [`architecture-status.md`](architecture-status.md) |
| What is the direction, the order of work and the release process? | this page |
| How do I run the loop on this repo? | [`workctl-development-flow.md`](workctl-development-flow.md) and the repository `AGENTS.md` |

When this page and the plan disagree about what is ready or done, the plan
wins. When this page and a canonical design document disagree about behaviour,
the design document wins and this page is wrong.

## Goal

An operator installs flowd on one Linux node, points `workctl run` at a
repository with specced features in a forgectl plan, and walks away. They come
back to a trunk with those features merged in dependency order. Every merge is
backed by a green containerised gate that flowd ran and recorded. An audit
trail says which agent did what, and why anything that did not merge did not
merge. A feature the loop cannot finish is parked with a named reason, never
held for approval. Nothing an agent process can set, read or send over a socket
gives it the power to merge, push or reach a secret.

The thesis behind the goal is that agents driving development through ctl spin
less on project management and git than the same agents driving it through a
hosted forge. The measurement design is in
[`plan/phase2-ctl-plan.md`](plan/phase2-ctl-plan.md), Phases 0 and 2.

## What ctl is made of

| Part | Owns |
|---|---|
| `forgectl` | Plan facts, dependencies, claims, readiness, worktrees, CI submission, merge. No LLM knowledge. |
| `workctl` | Agent invocation, vendor routing, flow orchestration, recovery. The continuous loop. |
| `flowd` | Authenticated admission, execution, evidence, secrets, egress, protected effects (merge, push, tag). |
| `forge-sandbox` | Confinement mechanics, shared by agents and CI. |
| `contextctl` | Durable context, channels and knowledge governance. A peer of workctl, hosted by flowd. |

Ownership is detailed in [`architecture-status.md`](architecture-status.md).
A change that teaches forgectl about an agent, or gives workctl a protected
effect, is in the wrong crate.

## State on 2026-10-19

- 422 features in 40 groups. 395 features and 38 groups are done and archived.
- The flowd v2 chain (provenance, supervision, peer receipts, client
  migration, platform qualification, retiring UID authority, recorded
  decisions) is merged.
- Two groups are open. Both are fed by real runs, not by a top-down plan.

### Open group: Consumer findings

Defects that a repository using ctl hits in forgectl, workctl or flowd, each
reproduced from a real run. Current themes:

- **CI runtime and the node registry.** Fill the OCI registry off the startup
  path, a registry sync command, docker API images from the node registry,
  granted egress for docker API jobs, a compile store shared with the host,
  and an elastic CPU cap.
- **CI honesty.** Report skipped tests, count them in `show-feature` and
  `check-merge-ready`, and refuse a merge whose CI verdict does not contain
  current trunk.
- **flowd hardening.** Orphan custody, mount holders released after a step,
  messages that name the config file actually loaded.
- **Unprivileged by default.** No assumption of root or of the system layout in
  flowd, forgectl, workctl and the installer.
- **Plan integrity.** `adopt-merged` must require the branch tip.

### Open group: Plan model, protected install and contextctl

The contextctl chain, in dependency order: maintained projections, retention
and export, governed proposals, the workctl adapter, bounded maintenance, the
company and support profiles, then continuation qualification. Alongside it:
runtime cancellation of workctl's outer timeout, and vendor login profiles
(blocked on removing root assumptions).

## How work is chosen

1. The plan decides. Priority is the explicit rank, then dependencies and group
   gates. It is not the git log, a `TODO` or what looks urgent.
2. A change to order is a replan. The `replan` capability family covers
   dependencies, ranks and `bump`. A request from outside the operator, such as
   another session, files a feature. It does not reorder the queue.
3. A defect found by a consumer is filed as a feature in Consumer findings with
   criteria, a test plan that includes a defeat run, and a handoff.
4. There are no pull requests, no GitHub issues and no review gate. The
   `review` verdict is derived from recorded CI facts.

## How a change ships

Per feature: claim, `ensure-worktree`, implement with tests, the three host
gates, rebase on trunk, `forgectl sync-all`, then `forgectl merge-feature`.
The gates are `cargo test --workspace`, `cargo clippy --workspace --all-targets
-- -D warnings` and `cargo fmt --all -- --check`, run on the host while no CI
run is in flight.

Per plan group: a merge that completes a group is a release. The steps are
bump, build, install, restart flowd, tag, push. The exact commands, the
refusals and the node-specific fallback are in `AGENTS.md` ("The release cycle"
and "Cutting a release tag"). Work is driven only by the installed binaries
on `PATH`. A build under `target/` exercises tests and never drives the plan.

A plugin change under `plugins/forgectl/` also bumps both vendor manifests,
because the vendor caches are keyed by version.

## Evidence standard

A feature is done when its acceptance criteria are met, real tests cover the
behaviour, and a defeat run shows the test goes red when the guard is removed.
A production claim needs more: fault tests for concurrent admission, crash
recovery, cancellation, output limits, secret scrubbing, runtime supervision,
candidate substitution, moved trunk and protected push. Uncertainty is recorded
as unknown. A lost response or a sent kill signal is never recorded as success.

## Roadmap items with no feature in the plan

[`plan/phase2-ctl-plan.md`](plan/phase2-ctl-plan.md) proposed these on
2026-09-16. On 2026-10-19 no feature carries these ids. The work may have
landed under another id. Nobody has checked. Each needs either a feature or a
written decision that it is out.

- The evaluation harness: metrics taxonomy, corpus, transcript capture,
  classifier, GitHub-arm baseline and report.
- Vendor and model failover.
- A tested cold-start install on the separate-uid profile.
- Parallel fan-out of `ci.workflow` jobs.
- The decision on multi-node claims in the first release.
- Flows as files under `.forgectl/flows/`.

The unattended demonstration is also still open. `workctl run` has not been
recorded driving a feature of this repository from claim to merge through
flowd. [`architecture.md`](architecture.md) says so until it is.

## Keeping this page true

- Update the snapshot and the open-group themes whenever a group completes.
  The release cycle is the natural moment.
- Do not copy feature ids and ranks into this page. They go stale. Link to the
  plan command instead.
- A decision belongs in the design document that owns the topic. This page
  records only direction and process.
