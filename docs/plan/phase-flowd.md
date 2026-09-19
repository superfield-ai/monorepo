# Phase: flowd

> **Superseded.** The current delivery roadmap is
> [`phase2-ctl-plan.md`](../../phase2-ctl-plan.md) at the repository root;
> this document is kept as the reading order and exit criteria for the flowd
> phase it planned. See the [documentation index](../README.md) for the full
> owner map.

**Status: active engineering plan, 2026-09-03.** This is the reading order
and the exit criteria for one phase of work. It decides nothing:
[`daemon.md`](../technical/daemon.md) is the specification,
[`flowd.md`](../technical/flowd.md) the rationale, and the forgectl ledger
(`forgectl show-plan`) the source of truth for status and dependencies.

Two kinds of disagreement between this document and the ledger, settled
differently. **Status, ordering and dependencies:** the ledger is right and
this document is stale — fix the document, don't argue with it. **Scope —
what a feature must deliver:** neither side wins automatically. A
requirement in one and not the other means the two have drifted, and the
answer is to reconcile them deliberately: either the criterion belongs in
the ledger, where the builder reading `forgectl show-feature` will actually
see it, or it does not belong in this document either. What a feature has
to deliver lives in its criteria; a paragraph here is a summary of them and
never a substitute.

The phase has four parts and one exit:

| | Part | forgectl group | Proves |
|---|---|---|---|
| A | Create flowd | `flowd-create` | A daemon under its own uid answers the socket, holds the grants, and can refuse |
| B | Wire forgectl through flowd | `flowd-forgectl-wiring` | This repo's own CI gate runs confined through flowd; trunk moves only through flowd's ledger and key |
| C | Wire workctl through flowd | `flowd-workctl-wiring` | The agent loop confines run steps and merges without granting itself anything |
| D | Finish workctl to dogfooding | `workctl-dev-loop` | `workctl run` drives this repo unattended, restart-safe, hermetically tested |
| — | **Exit** | `flowd-phase-close` | The plugin stopgap loop is deleted, because workctl has replaced it on this repo |

All five are children of the `phase-flowd` group, which is where to start:

```
forgectl show-group phase-flowd     # the phase and its five parts
forgectl show-waterfall             # every phase, group and feature, with what blocks what
```

Group dependencies enforce the ordering above: B is blocked by A, C by B,
and the exit by B, C and D together. Phase D runs concurrently with A and B
until `eng-plan-integration`, which additionally waits on
`flowd-gate-authority`.

## Where we stand

Merged before this plan (context an implementer needs, not work left):

- `flow-ci-container-capabilities`, `ci-command-network-grant`,
  `ci-sandbox-network-enabled`, `ci-build-cache-capability` — per-step
  capability requests with an operator allow-list, this repo's `ci.command`
  able to request `network`, confined CI actually passing.
- `capability-grant-redesign` (research: three options),
  `flowd-daemon-proposal` (the module-shaped design),
  `flowd-daemon-design` (the reversal: flowd is a daemon),
  `flowd-daemon-spec` (`daemon.md`).
- `workctl-continuous-loop`, `eng-plan-standalone`, `eng-plan-binaries`,
  `eng-plan-vendors`, `loop-command-consolidation`.
- `plugin-loop-stopgap` — `wontfix`: the decision to retire it is recorded;
  the retirement itself is this phase's exit.
- `retire-forgectl-auto-loop` — `wontfix`: `tick`/`auto-loop`/`retry-stalled`/
  `remediate` **stay** in forgectl. Nothing in this plan waits on them
  leaving.

Active, in the order the dependency graph allows:

```
A   flowd-bound-scaffold
        │
B1  flowd-switch-run-executor
        ├── flowd-secrets                 ─┐
        ├── flowd-network-egress           │ independent of one another
        ├── flowd-ci-workflow-executor     │ (shared files: not parallel-safe)
        ├── flowd-gate-authority          ─┘
        └── workctl-flow-show-dry-run  (C)
D   workctl-resumable-workers  (in progress, claimed)
        └── eng-plan-integration  ← also needs flowd-gate-authority
                └── eng-plan-tests  ← also needs eng-plan-vendors (merged)
EXIT stopgap-retirement  ← resumable-workers, eng-plan-integration, gate-authority
     flowd-adoption       ← everything flowd-*, plus the dry-run feature
```

D runs concurrently with A and B until `eng-plan-integration`, which waits
for `flowd-gate-authority` because its criterion 5 pins the merge-authority
contract and that contract is flowd's.

## A — Create flowd

*Group: `flowd-create`*

**`flowd-bound-scaffold`** (risk 3). A new binary crate `crates/flowd`
hosting the resolution logic moved out of
`crates/core/src/container_capability.rs`, a unix-socket skeleton that
reads `SO_PEERCRED` and answers `run_step` with `refused` or a `Bound` —
no container spawned yet — and `crates/core/src/bound.rs` as the client
with the sealed `Bound`. Ships `scripts/install-flowd.sh` and the systemd
unit from `daemon.md` §9. Purely additive: `RunExecutor` still calls the
in-process `resolve` until B1.

*Proves:* the daemon exists, starts under its self-check, and refuses
correctly. *Exit:* every ported `container_capability` test passes against
the daemon-side logic; `systemctl is-active flowd`; a `run_step` for an
ungranted capability returns `refused` with the exact config to add.

## B — Wire forgectl through flowd

*Group: `flowd-forgectl-wiring`*

**B1 — `flowd-switch-run-executor`** (risk 7). The one seam.
`RunExecutor::run_full_env_with_grants` sends `run_step`; flowd resolves,
builds the `SandboxConfig`, spawns docker, returns output. The in-process
resolve is deleted, not flagged. The operator's uid leaves the `docker`
group; flowd's joins it. Crash recovery via the `flowd.run` label lands
here. Both forgectl (`ci-exec`/`ci-worker`) and workctl's flow engine
switch at once — that is the point of naming the blast radius. Defeat run
required.

*Proves:* this repo's own `forgectl sync-all` gate passes with the agent's
uid unable to reach docker. *Exit:* the two regression tests (granted
capability, no container; partially granted set) fail with the switch
reverted and pass with it.

**B2 — four independent extensions**, any order, one at a time (they share
`crates/flowd/src` and are marked not-parallel-safe; `select-batch
--explain` will serialize them):

- **`flowd-secrets`** (risk 7) — `secrets:` on steps, `secret_grants` in
  `/etc/flowd`, the `0700` secrets directory bind-mounted at
  `/run/secrets`, scrubbing inside flowd, `ci_workflow_hash` folding names
  in. Requires the independent security pass on `daemon.md` §6.4 before
  merge. Ships the fleet-upgrade runbook line.
- **`flowd-network-egress`** (risk 6) — `network_grants`, the egress-only
  network, `HTTP_PROXY`/`HTTPS_PROXY` pushed as literal env. Fail-closed on
  upgrade for anyone with a bare `network` grant; the runbook says so.
- **`flowd-ci-workflow-executor`** (risk 5) — `ci.workflow` steps walked
  through the same seam, sequential single-slot v1.
- **`flowd-gate-authority`** (risk 8) — the `gate` request. `merge-feature`
  pushes trunk only via flowd, only for a sha flowd's run ledger says
  passed under the current workflow hash, with flowd's key. `set-ci`,
  `set-review`, `set-default-branch`, `import` become policy-plus-audit.
  `FORGECTL_CAPS=gate` becomes an unknown token. This feature also carries
  the workctl half of C (below).

*Proves (B as a whole):* trunk on the arbiter cannot advance from the
agent's uid — not by `FORGECTL_CAPS=all`, not by a hand-written `set-ci`.
*Exit:* `flowd-gate-authority`'s prove-it-bites step: `FORGECTL_CAPS=all
forgectl merge-feature <ready>` with no policy refuses with exit 3; with
policy, merges and writes the audit line.

## C — Wire workctl through flowd

*Group: `flowd-workctl-wiring`*

Mostly falls out of B, which is the design working as intended; two things
are workctl's own.

- **Run steps** — no workctl change. `workctl`'s flow engine already links
  `forge-ci` and calls `RunExecutor` for `run` steps; B1 moves it behind
  flowd in the same commit as forgectl. *Verify, don't build:* B1's test
  surfaces include "workctl flow engine run-step confinement (indirect,
  same seam)".
- **Merge** — `flowd-gate-authority` deletes the
  `.env("FORGECTL_CAPS", "gate")` self-grant and the `granted_gate`
  parameter from `workctl/src/governance.rs`. The two-check contract (exit
  status *and* stdout announcement) stays: it guards against an old
  `forgectl` on `PATH`, a different threat.
- **`workctl-flow-show-dry-run`** (risk 4) — the one gap B opens.
  `workctl flow show` reports granted/refused per step by reading grants
  locally; after B1 they are unreadable. A `dry_run: true` flag on
  `run_step` (steps 1–3 of the sequence, nothing created, nothing logged)
  gives the answer without a query surface. Amends `daemon.md` §4.

*Proves:* workctl grants itself nothing and still merges; an operator can
still audit a flow without reading YAML. *Exit:* `workctl run` merges a
feature under flowd policy with the self-grant gone (asserted by
`eng-plan-integration`, below); `flow show` prints flowd's verdicts.

## D — Finish workctl to dogfooding

*Group: `workctl-dev-loop`*

- **`workctl-resumable-workers`** (risk 8, in progress) — durable
  claim/attempt/execution correspondence, three recovery states,
  exactly-once dispatch. Independent of flowd.
- **`eng-plan-integration`** (risk 6) — the hermetic end-to-end test:
  real `workctl` against real `forgectl` over a scratch repo, scripted
  stand-in vendor, in plain `cargo test --workspace`. Waits for
  `flowd-gate-authority`: its criterion 5 pins that the loop refuses to
  merge with no operator grant and merges with one, and the grant is now a
  `policy.yaml` entry plus a scripted flowd (the test's flowd stand-in is a
  shell script speaking the §4 protocol — hermetic means no real daemon).
- **`eng-plan-tests`** (risk 4) — clippy and fmt join the recorded gate;
  `ci/write-test-report.sh` reports `executed` honestly. Touches
  `crates/ci/src/exec.rs`, so not beside B1/B2 in a wave.

*Proves:* the loop survives a supervisor restart without double-dispatch,
and the whole select→claim→worktree→agent→sync→merge chain is asserted in
the gate that guards merges. *Exit:* `eng-plan-integration`'s defeat run
(revert the `announces_a_merge` check; the refusal case fails).

## Exit — retire the stopgap

*Group: `flowd-phase-close`*

**`stopgap-retirement`** (risk 4). Depends on `workctl-resumable-workers`,
`eng-plan-integration`, `flowd-gate-authority`. Its first criterion is the
trigger `plugin-loop-stopgap` wrote for itself: `workctl run` has driven at
least one feature of this repo from claim to merge through flowd,
unattended, and the run is named. Only then:

- `plugins/forgectl/skills/demo-loop/SKILL.md`'s continuous-mode section becomes a
  pointer to `workctl run`;
- the per-host loop entries (claude command, codex skill entry, opencode
  loop agent and command) and every OS-scheduler restart recipe are
  deleted;
- `scripts/check-plugin-version.sh` accepts the shared plugin snapshot,
  `tests/plugin_command_surface.rs` passes, plugin versions bump;
- `architecture.md` and `AGENTS.md` describe one loop.

`flowd-adoption` completes when every `flowd-*` and the dry-run feature do,
and owns the last documentation pass (`flowd.md` status, `architecture.md`
§Capabilities and §Sandboxing, README). It sits in `flowd-phase-close`
beside `stopgap-retirement`.

Track A coordination is the `workctl-dev-loop` group, not a feature. The
`workctl-engineering-plan` feature that used to hold it is `wontfix`: its
whole content was a dependency list on the five `eng-plan-*` features, which
the group already carries and the ledger already enforces, and as a feature
it would have needed a branch, CI and a review to merge no code. Groups
coordinate here; features are work.

## Working this plan

```
forgectl show-plan                 # what is ready, in pick order
forgectl select-batch --explain    # why a wave is the size it is
forgectl claim <id> && forgectl ensure-worktree <id>
forgectl show-feature <id>         # criteria, test plan, handoff — the spec for that step
FORGECTL_CAPS=all forgectl sync-all <id> && forgectl check-merge-ready <id>
FORGECTL_CAPS=all forgectl merge-feature <id>
```

Until `flowd-gate-authority` merges, `FORGECTL_CAPS=all` is how a session
holds `gate`; after it, `gate` comes from `/etc/flowd/policy.yaml` and the
env var is refused. The plan's own last feature changes how the plan is
worked — that is expected, and the `/loop` command text is updated in the
same feature.

## Documents this supersedes

- `next_agent.md` (repo root) — the handoff for the capability-grant
  decision. The decision is taken (Option 3; flowd is the daemon), its
  problem statement is restated in full in `capability-grants.md`, and the
  file is deleted in the same change as this plan. History:
  `git show 5fce823:next_agent.md`.
- `/tmp/workctl-plan.md` — the working draft outside the repo that
  preceded this document. Superseded; not committed.
