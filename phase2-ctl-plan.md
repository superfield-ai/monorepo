# Phase 2: v1 feature-complete for flowd, forgectl, workctl

**Status: proposed, written 2026-09-16.** Scope is exactly the three shipped
binaries — `flowd`, `forgectl`, `workctl`. `contextctl` is explicitly out of
scope: it is unspecified (README.md's own `## contextctl (coming soon)`
section is the only place it is mentioned anywhere in the repo) and no
feature, group, or doc treats it as tracked work.

## Where the ledger actually stands

`forgectl show-plan` reports 178 features, 170 archived (merged or wontfix),
27/28 groups complete. **`forgectl` and `workctl` have zero open features of
their own** — every non-terminal feature left in the plan belongs to one
group, `flowd v2 transport`, and forms a single linear dependency chain
sourced from `docs/flowd-transports.md` §10:

```
✓ flowd-v1-boundary-repairs            [archived]
✓ flowd-v2-transport-prototype         [archived]
✓ flowd-v2-carrier-auth-correction     [archived]
✓ flowd-v2-enrollment-sessions         [archived]
✓ flowd-v2-durable-operations          [archived]
→ flowd-v2-execution-attempts-provenance   [specced, risk 9]  — ready now
  flowd-v2-runtime-supervision             [specced, risk 9]  needs: execution-attempts-provenance
  flowd-v2-peer-receipts-protected-push    [specced, risk 9]  needs: runtime-supervision
  flowd-v2-client-migration                [specced, risk 6]  needs: peer-receipts-protected-push
  flowd-v2-platform-qualification          [specced, risk 5]  needs: client-migration
  flowd-v2-retire-uid-authority             [specced, risk 7]  needs: platform-qualification
  flowd-v2-decisions-recorded              [specced, risk 3]  needs: retire-uid-authority
```

Every one of these is already fully specced (problem, acceptance criteria,
test plan, agent handoff, touchpoints) in the plan store — this document does
not re-derive that spec, it sequences the work and folds in the doc debt that
has to move alongside it so `docs/architecture.md` stops describing a repo
that no longer exists.

`docs/plan/phase-flowd.md` is **stale and superseded** — every feature it
names (`flowd-bound-scaffold`, `flowd-switch-run-executor`, `flowd-secrets`,
`flowd-network-egress`, `flowd-ci-workflow-executor`, `flowd-gate-authority`,
`workctl-flow-show-dry-run`, `workctl-resumable-workers`,
`eng-plan-integration`, `eng-plan-tests`, `flowd-adoption`) is merged. It
plans the v1 daemon build this repo already has; it is not a plan for what
remains. Don't reuse it as a template for this document's phases.

## Phase A — flowd v2 transport (the only substantive engineering left)

Work the chain above in strict dependency order — every step in it is
`parallel_safe: false` with a single predecessor, so there is no wave to
parallelize within the chain itself. This *is* the v1-feature-complete
milestone for flowd; forgectl and workctl only need the client-migration step
below.

1. **`flowd-v2-execution-attempts-provenance`** (risk 9) — authority-owned
   execution attempts: one reserved slot + isolated workspace per sequential
   CI attempt, daemon-resolved manifests/source, confined image builds,
   RFC 8785 JCS canonical manifests, exact merge-candidate binding. Read
   `docs/flowd-transports.md` §§7.1, 8.1 and `crates/ci/src/workflow.rs`
   before starting — this preserves the existing one-workflow/one-slot/
   shared-worktree sequential semantics while moving ownership into flowd.
2. **`flowd-v2-runtime-supervision`** (risk 9) — external, authority-controlled
   watchdog for every admitted execution; deterministic crash reconciliation;
   idempotent cancellation confirmed only after process-tree/container
   teardown; bounded, scrubbed, resumable output streaming. Read
   `docs/flowd-transports.md` §§8.2–8.4. Needs its own external watchdog
   mechanism chosen and documented per platform — Docker containers survive
   the daemon process dying, so an in-process timer doesn't suffice.
3. **`flowd-v2-peer-receipts-protected-push`** (risk 9) — signed,
   domain-separated complete-attempt receipts from a dedicated Ed25519 key,
   project-scoped executor trust policy, verification riding the existing
   git fact-sync transport, exact non-rewinding conditional pushes with
   reconciliation for lost/uncertain outcomes. Read
   `docs/flowd-transports.md` §§7.2–7.3 and `docs/technical/multimaster-forge.md`.
4. **`flowd-v2-client-migration`** (risk 6) — **this is forgectl's and
   workctl's actual remaining stake in v1 completeness**: migrate
   `forge-ci`/`forgectl` onto the shared v2 client and single carrier, with
   `workctl` continuing through the existing forge-ci/forgectl seam rather
   than growing a second transport. `show-plan`, status, selection, and
   cached-fact readiness must keep working with flowd unavailable; flowd
   calls stay limited to protected effects and explicit inspection. v1 stays
   explicitly configured during the transition — a v2 failure never falls
   through to v1 or a local dev daemon.
5. **`flowd-v2-platform-qualification`** (risk 5) — qualify native
   Linux/macOS/Windows clients against a Linux authority; publish an honest
   support matrix (native client vs. local authority, per profile:
   qualified/experimental/unsupported) without implying a native macOS/
   Windows *service* exists just because the client does.
6. **`flowd-v2-retire-uid-authority`** (risk 7) — remove `SO_PEERCRED`/UID as
   a source of authority in v2 deployments; no downgrade path from an
   authenticated v2 failure to v1; any retained v1 listener stays explicit,
   bounded, and visibly legacy.
7. **`flowd-v2-decisions-recorded`** (risk 3, chore) — final conformance
   audit: every §11 decision (RPC/TLS library, receipt-signing library,
   resource budgets, rotation/recovery procedures, canonical schemas,
   platform matrix) recorded with rationale; confirm no leftover mTLS/
   signed-grant/queue/UID-authority assumption survives; any divergence from
   `docs/flowd-transports.md` becomes a dated amendment. Documentation and
   conformance tests only — if something claimed here isn't actually built,
   this feature reopens the owning step rather than papering over it.

## Phase B — dogfood the loop and retire the stopgap

Independent of Phase A, and unblocked today. `stopgap-retirement` is
`wontfix`, but its own acceptance criteria were never met — it wasn't
skipped because the trigger didn't fire, it's still sitting there because no
one has yet driven `workctl run` through flowd end-to-end on this repo. Its
dependencies (`workctl-resumable-workers`, `eng-plan-integration`,
`flowd-gate-authority`) are all merged, so nothing blocks it except doing the
run.

1. **Reopen `stopgap-retirement`** (or add a fresh feature — reopening
   preserves its already-correct spec) and satisfy its actual criterion:
   `workctl run` drives at least one real feature of this repo from claim to
   merge through flowd, unattended, and the run is named in the result.
2. Once demonstrated: delete the plugin-loop stopgap surface per its own
   handoff note — `plugins/common/commands/demo-loop.md`'s continuous-mode
   section collapses to a pointer at `workctl run`; the per-host loop entries
   (Claude command, Codex skill entry, OpenCode loop agent/command) and every
   OS-scheduler restart recipe are deleted.
3. Fix the two stale passages this unblocks in `docs/architecture.md` (lines
   ~62 and ~91 as of this writing): both still say
   `workctl-resumable-workers` "has not landed" and describe the plugin
   `demo-loop` skill as the currently-active unattended loop. Both features
   it's waiting on are merged; once step 1 is demonstrated, rewrite those
   passages to describe `workctl run` as the live loop.
4. Delete or rewrite `next_agent.md` — it's a session-continuity note, stale
   by one feature (still names the now-merged `flowd-v2-durable-operations`
   as "next"), and `docs/plan/phase-flowd.md`'s own "documents this
   supersedes" section already says it should have been deleted when that
   plan shipped.

## Phase C — small named leftovers (cheap, no dependencies, can run anytime)

Each of these is called out by name in `docs/architecture.md` or
`docs/technical/statemachine-dsl-unification.md` as an unfinished remainder
of already-adopted work, not new scope:

- **Delete the dead `FlowExecutor` struct** (`crates/flow/src/executor.rs`) —
  survives only in that crate's own test module; nothing constructs one in
  production. Named in `statemachine-dsl-unification.md` as "the unfinished
  half of its consolidation phase" (its own phase 1).
- **DSL phase 6**: move flow definitions out of the database into files under
  `.forgectl/flows/`. `workctl flow register` still copies YAML into the plan
  store's local sidecar. Called "wholly unbuilt" in that doc's own status
  header — worth scoping as its own feature rather than folding into
  anything above, since nothing in Phase A/B depends on it.
- **CI importer gaps**: `forgectl ci import` reports `strategy`/`matrix`,
  per-step `timeout-minutes`, `services`, job-level `needs`, array
  `runs-on`, and top-level `env`/`permissions` as unsupported even though
  hand-written flow YAML already has several of those fields directly
  (`timeout-minutes`/`env`/`container`/`working-directory`). This is the
  importer catching up to what the step type can already express, not new
  step-type work — low risk, no dependency on Phase A.
- **`ci.workflow` DAG fan-out**: steps in a `.forgectl.yaml` `ci.workflow`
  list still run sequentially in one worktree/slot rather than as a real
  DAG. Both `docs/architecture.md` mentions of this call it a stated interim
  restriction, not a bug — worth a decision on whether v1-complete requires
  it or whether it's explicitly deferred past v1.

None of Phase C blocks Phase A or B and none of it is on the critical path
to "v1 feature complete" — it's tracked here so it doesn't quietly vanish the
way `stopgap-retirement`'s trigger did.

## Explicitly excluded from this plan

- **`contextctl`** — unspecified, per instruction.
- **`grouping-vs-scheduling.md`** — its own status line says "proposal, for
  review. Nothing here is implemented." It is a design under consideration,
  not committed scope; a decision to adopt or drop it is a prerequisite this
  plan doesn't make for it.
- Anything in `docs/plan/phase-flowd.md` — fully superseded, see above.

## Sequencing summary

- **Critical path to v1-complete**: Phase A, steps 1→7, strictly serial. This
  is the long pole — three risk-9 features in a row before the chain's risk
  drops.
- **Runs in parallel with Phase A**: Phase B (needs no flowd-v2 work) and
  Phase C (needs no flowd-v2 work; touches unrelated files: `crates/flow`,
  `.forgectl/flows/` layout, `forgectl ci import`, `.forgectl.yaml`
  scheduling).
- **Definition of done**: Phase A complete through `flowd-v2-decisions-recorded`,
  Phase B's dogfooding demonstrated and the stopgap actually deleted, and
  `docs/architecture.md` containing no remaining "not yet landed" claim about
  a feature the ledger shows as merged.
