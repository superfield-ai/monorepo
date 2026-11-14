# ctl decisions

Entries record a build that a library could have covered, and the step of "Buy versus build"
(`docs/engineering-strategy.md`, section 3) that decided it. Newest first.

## 12 November 2026: forgectl reports scores, workctl builds the dev queue (`workctl-dev-queue-from-forgectl-scores`)

This entry records owner decisions, not a buy-versus-build choice. It sits here because it changes what forgectl
and workctl build.

- **The owner's words, verbatim.**
  1. "Among two tasks that have equal weight (per human score) the one task that unlocks the most downstream
     dependents should be prioritized. As such the graph opens up to more parallelizable work when that happens."
  2. "forgectl needs to be unopinioned, as much as possible. people can set controls at another level of integration"
  3. "my current thinking is that forgectl should not decide the next task. workctl should decide the next task based
     on its algorithm. forgectl needs to provide different ranks and scores, which workctl can use to calculate a dev
     queue. I suggest workctl do this: first filter issues based on having no dependencies. Then pick ones with highest
     priority marks, of issues with same priortiy pick the ones whose downstream "value" is the highest (meaning that
     the cumulative priority and risks ("value") of that tasks and its dependents)."
  4. "yes update our docs to use workctl queue"
  5. "and also the examples dashboard needs to know to use workctl queue"
- **forgectl reports.** `forgectl scores [--json]` lists every open feature, sorted by id, with `depends_on_open`,
  `external_open`, `barriers_open`, `group_gates_open`, `deps_closed`, `claimed_by`, `claim_active`, `bumped`,
  `priority_rank`, `priority_weight`, `risk`, `dependents_direct_open`, `dependents_transitive_open` and
  `downstream_value` (`dag::scores`). Plan data only: no select history, no touchpoints, no caller. It writes nothing.
- **The value formula.** `w(f) = priority_weight(f) + risk(f)`. `priority_weight(f) = L - i(f)`, where the distinct
  `priority_rank` values of the open features are sorted ascending, `i(f)` is the 0-based index of `f`'s rank, and
  `L` is the number of distinct ranks: the highest priority gets `L`, the lowest gets 1.
  `downstream_value(t) = w(t) + Σ w(d)` over every open feature `d` that reaches `t` through one or more `depends_on`
  edges or a barrier whose prerequisites name `t`, each `d` once however many paths reach it. Done features and
  external dependencies are never edges, so no value flows through them. Group dependencies gate `deps_closed` and are
  left out of value: under `any` or `n-of-m` one feature does not block the dependent group.
- **The rejected alternative.** `priority_weight = max_rank_in_plan - priority_rank + 1`. Ranks are sparse insertion
  marks (the live plan spaces them by 10, from -1 to 900), so a rank-0 dependent would weigh 901 beside a risk of at
  most 10: risk would never count, and the gap a planner left for insertion would read as importance. A plain count of
  open dependents was rejected too: it ignores the owner's "cumulative priority and risks".
- **workctl builds the dev queue.** `workctl queue [--json]` (`workctl/src/queue.rs`) keeps features whose
  `deps_closed` is true and that no one but the caller holds, then orders them by bump, `priority_rank` ascending,
  `downstream_value` descending, and id. It is read-only and starts no loop, agent or flowd. `pick_wave` (`workctl
  run`), the `workctl loop` top-up and `workctl work` take their candidates from it in queue order; workctl's own
  policy (holds, parking, merge-ready, the file-overlap policy) then applies as before.
- **forgectl's pick commands keep their shape.** `next`, `next -n N`, `show --ready`, `select-next`, `select-batch` and
  `lease-batch` list eligible work by bump, `priority_rank` ascending, then id. `plan_order` (leaf-group position times
  ten plus risk) left the comparator, `OrderingKey` and every `--explain` line. Their `--json` carries
  `"order": "listing, not a recommendation; the dev queue is workctl queue"`, and their `--help` says the same. The
  migrate-groups preview keeps a private copy of the legacy score (`crates/core/src/migrate.rs`), because it previews
  the legacy selector by definition; its proposed ranks are unchanged.
- **Spin detection (the open question on `forgectl claim`).** Decided: `forgectl claim` records no select, and the spin
  guard stays where it is. `workctl queue` applies forgectl's own `is_spinning` to the select history it reads, and
  names a spinning feature under `left_out`. Recording a select on `claim` was rejected: a supervisor renews its lease
  by claiming again, so three renewals with no branch movement would trip the guard on work that is going fine.
  `lease-batch` and workctl's own loop keep feeding the history as before. A supervisor that claims by id with
  `forgectl claim` relies on its own retry and parking rules instead.
- **Atomic claims (open question 4 of the request).** Default kept: no `lease-batch --ids`. A supervisor claims each
  queue pick with `forgectl claim <id>`; a refused claim means someone took it, and the supervisor reads the queue
  again.

### Old and new order on the live plan

Read at plan commit a871a527 (`monorepo.plan`, branch `plan`), on a copy of the store, read only, unnamed caller.
All 13 ready features are the same under both builds; only the order changed.

- `forgectl next -n 5 --json`, the build on `PATH` (0.20.0, b085db23, before the parallel-by-default change):
  `ccsd-broker-reset-root-cause-core-timing`, `melt-queue-tenant-scope-scout`, `platform-anti-sybil-signals-scout`,
  `blueprint-engine-fails-closed-and-bounds-rule-disclosure` (four: that build still skipped overlapping and
  same-group picks). Its `show --ready` head was `flowd-lock-leak-fix-not-in-ctl-on-path` (plan order).
- `forgectl next -n 5 --json`, this build: `ccsd-broker-reset-root-cause-core-timing`,
  `flowd-lock-leak-fix-not-in-ctl-on-path`, `platform-remove-caller-as-executor-routes`,
  `orphan-code-keep-or-delete-decisions`, `fastenv-one-verb-reader-for-gate-and-server` (bump, rank, id).
- `workctl queue --json`, this build, as `id (rank, value)`: `ccsd-broker-reset-root-cause-core-timing (0, 37)`,
  `flowd-lock-leak-fix-not-in-ctl-on-path (0, 36)`, `platform-remove-caller-as-executor-routes (60, 66)`,
  `orphan-code-keep-or-delete-decisions (150, 165)`, `fastenv-one-verb-reader-for-gate-and-server (190, 34)`,
  `ccsd-key-store-quota-delete-and-durability (245, 30)`, `ccsd-proxy-slot-release-and-timeouts (250, 28)`,
  `ccsd-monitor-tail-policy-signature-and-wipes (255, 26)`, `melt-queue-tenant-scope-scout (300, 48)`,
  `platform-anti-sybil-signals-scout (330, 22)`, `forgectl-gate-authority-not-caller-chosen (400, 68)`,
  `blueprint-engine-fails-closed-and-bounds-rule-disclosure (500, 22)`, `loop-resume-conditions-checked (600, 19)`.
  The two rank-0 features are the only tie; value puts `ccsd-broker-reset-root-cause-core-timing` first.
- Every one of the 39 open features' `downstream_value` and transitive dependents was recomputed from
  `forgectl export` by an independent script with the formula above: 0 mismatches.

## 12 November 2026: every feature is presumed parallel safe; forgectl stores and reports, integrators enforce (`forgectl-same-group-parallel-by-default`)

This entry records owner decisions, not a buy-versus-build choice. It sits here because it changes what ctl
builds and what the plan stores.

- **The owner's words, verbatim.**
  1. "parallel_safe SHOULD NOT EXIST as a plan datum. Everything is presumed parallel safe. Anything that we deem to
     not be parallel safe, must have a dependency plan task/feature/issue."
  2. "forgectl needs to be unopinioned, as much as possible. people can set controls at another level of integration"
  3. "my current thinking is that forgectl should not decide the next task. workctl should decide the next task based
     on its algorithm. forgectl needs to provide different ranks and scores, which workctl can use to calculate a dev
     queue. I suggest workctl do this: first filter issues based on having no dependencies. Then pick ones with highest
     priority marks, of issues with same priortiy pick the ones whose downstream "value" is the highest (meaning that
     the cumulative priority and risks ("value") of that tasks and its dependents)."
- **The principle.** forgectl stores and reports; integrators enforce. Eligible means not done, `depends_on` closed
  (group dependencies and barriers are dependency forms), and not claimed by someone else. `depends_on` is the only
  thing that serialises work. A wave is bounded only by `-n`, the ready set and the bump prefix.
- **What went.** The plan data `parallel_safe` and `parallel_group` on features, and `parallelizable`,
  `serialization_reason` and `parallel_groups` on groups. Plan format version 6 drops them: a v5 file loads through
  the ancestor readers with the keys ignored, and the next save writes it without them. The selector's
  `parallel_safe` skip, its same-group skip, its refusals of an empty declaration and of an overlap, and its filter
  of a feature whose touchpoints meet a live claim are gone. No group-level serial flag replaces them.
- **What stays as a report.** Each pick in `next --json`, `select-batch --json`, `select-batch --explain` and
  `lease-batch` carries `overlaps` (`{with, paths, claimed}` for every other pick and every feature another caller
  claims whose declaration meets it) and `touchpoints_declared`. Text output prints `OVERLAP <id> <with>: <paths>`
  and `UNDECLARED <id>` lines. `show` keeps its conflict column as a report. `next --claim` and `lease-batch` claim
  the wave as picked; an integrator that holds a pick back releases it with `release-claim`.
- **Refused commands.** `add-feature --parallel-safe <bool>`, `set-parallel-safe`, `set-group-parallel` and
  `set-group-serialization-reason` print "removed by owner decision 12 November 2026 (ctl/docs/decisions.md): every
  feature is presumed parallel safe; record an ordering with add-dependency". `set-parallel-group`,
  `add-parallel-group` and `remove-parallel-group` print "removed by owner decision 12 November 2026
  (ctl/docs/decisions.md): forgectl stores and reports, integrators enforce; record an ordering with add-dependency".
  Each is a hidden stub that exits nonzero and writes nothing, so an old script fails loudly.
- **workctl keeps its policy.** Decision 2 allows controls at another level of integration. workctl refuses a pick
  with no touchpoints, a pick beside a unit with none, a pick whose touchpoints overlap running work or a pick
  already taken (checked as the wave grows, in `pick_wave` and the `workctl loop` top-up), and a pick whose report
  names a claimed overlap. Each held-back pick prints a SKIP line. The paused loop behaves as it did when it resumes.
- **Decision 3 resolves two open questions.** It answers (a) `plan_order` and (b) the most-unblocking request:
  ordering moves out of forgectl into workctl through the request `workctl-dev-queue-from-forgectl-scores`. This
  feature changed no ordering; that one removed `plan_order` (entry above).
- **Questions still open, with the default taken.** Each default is "keep a deterministic tie-break; add no new
  ordering heuristic without an owner call".
  - Spin detection (`is_spinning`, `SPIN_THRESHOLD` 3) hides eligible work on a select-history heuristic and could
    move to the integrator. Default: it stays in forgectl, unchanged.
  - The bump prefix hands out every bumped feature whatever `-n` is, so a wave can exceed `-n`. Default: it stays,
    unchanged.

### Stored values the migration drops

Re-read at plan commit 6b0990c5 (`monorepo.plan`, branch `plan`), read only, before any v6 file existed:

- 1289 feature files. All 1289 hold `parallel_group: null`. 947 hold `parallel_safe: false` and 342 hold
  `parallel_safe: true`; of the 47 active features, 12 are false and 35 are true.
- 82 group files. All 82 hold `parallel_groups: []`. 81 hold `parallelizable: true`; one, the archived
  `flowd-forgectl-wiring`, holds `parallelizable: false`.
- Two `serialization_reason` texts, both on archived groups, verbatim:
  - `flowd-forgectl-wiring`: "flowd-switch-run-executor moves the one enforcement seam and must land alone; the four
    extensions after it all edit Bound's construction in crates/flowd/src and are not parallel-safe against each
    other."
  - `workctl-dev-loop`: "Phase D of docs/plan/phase-flowd.md. workctl-resumable-workers makes the loop restart-safe;
    eng-plan-integration then pins the whole chain hermetically and waits on flowd-gate-authority because its
    merge-authority criterion is flowd's contract; eng-plan-tests puts clippy and fmt in the recorded gate last.
    (Historical note: this group's original reason named retire-forgectl-auto-loop as the first step; that feature
    is wontfix — tick, auto-loop, retry-stalled and remediate stay in forgectl, and nothing here waits on them
    leaving.)"

### Intent review

Each of the 12 open `parallel_safe=false` features and each of the six serial Fable review subgroups, by id, with its
outcome (reviewed at plan commit 6b0990c5):

- chord-rs-schema-gate-frame-limits-and-one-contract: file overlap only, left to the integrator (chord/frames.md with docs-reconcile-canonical-documents-with-code; studio/chord-server-rs/src/server.rs with studio-token-gate-origin-and-baseline). The needed order on orphan-code-keep-or-delete-decisions already exists.
- contextctl-change-feed-on-store-port: runs in parallel, no real ordering (its one dependency, contextctl-store-port-fallible-reads, is merged; no open feature shares its touchpoints).
- docs-reconcile-canonical-documents-with-code: file overlap only, left to the integrator (docs/engineering-strategy.md, ccsd/docs/plan.md, chord/frames.md and platform/docs with about 25 open features). Its criterion lets it name the code feature instead of waiting for it. It already depends on orphan-code-keep-or-delete-decisions.
- fastenv-one-verb-reader-for-gate-and-server: runs in parallel, no real ordering (its fastenv siblings are merged; no open feature shares its touchpoints).
- flowd-v2-gate-carries-session-and-drops-dead-transports: file overlap only, left to the integrator (docs/engineering-strategy.md). It already depends on forgectl-gate-authority-not-caller-chosen.
- melt-flow-execution-runs-under-start-digest: reviewed, not rewired until its claim ends (claimed, in progress at review time). No edge would be added: host.rs and log_store.rs overlap with melt-flow-host-logs-send-intent and melt-protocol-dead-surface-removal is file overlap only.
- melt-flow-host-logs-send-intent: file overlap only, left to the integrator (host.rs:150 and prompt_port.rs lookup and StepRequest::Batch code with melt-protocol-dead-surface-removal; host.rs with melt-flow-execution-runs-under-start-digest).
- melt-http-trusted-proxy-client-address: file overlap only, left to the integrator (melt-auth password.rs and passkey.rs with melt-auth-administrator-removes-a-persons-passkeys). Platform adopting the client address later is follow-up work, not an edge.
- melt-protocol-dead-surface-removal: file overlap only, left to the integrator (melt/crates/melt-flow with both melt-flow features; melt-queue/src with melt-queue-tenant-scope-scout). It already depends on melt-queue-tenant-scope-scout.
- orphan-code-keep-or-delete-decisions: file overlap only, left to the integrator (docs/engineering-strategy.md, scripts/ci-gates.sh, studio, crates/sharp). Six features already depend on it.
- platform-edge-hygiene-and-dead-surface: file overlap only, left to the integrator (platform/src and platform/docs with Dave routing, the Blueprint audit and the hosted Platform features). It already depends on platform-remove-caller-as-executor-routes.
- platform-remove-caller-as-executor-routes: file overlap only, left to the integrator (requests.rs, dispatch.rs, edge.rs and onboarding.md with the hosted Platform and Dave features).
- fable-review-ccsd: file overlap only, left to the integrator (ccsd/crates/core/src/daemon.rs between key-store-quota and monitor-tail; proxy-slot-release has no overlap).
- fable-review-fastenv: runs in parallel, no real ordering (only fastenv-one-verb-reader-for-gate-and-server is open).
- fable-review-melt: runs in parallel, no real ordering (open members are melt-queue-tenant-scope-scout and melt-protocol-dead-surface-removal; the existing edge between them covers the only order).
- fable-review-plan-and-docs: file overlap only, left to the integrator (docs/engineering-strategy.md across orphan-code, docs-reconcile and github-close). The existing edges to orphan-code-keep-or-delete-decisions cover the real order.
- fable-review-platform: runs in parallel, no real ordering (open members are remove-caller, edge-hygiene and anti-sybil-signals-scout; the existing edge-hygiene to remove-caller edge is the only order).
- fable-review-suite: file overlap only, left to the integrator (studio/chord-server-rs/src/server.rs between chord-rs-schema-gate and studio-token-gate; blueprint-engine and sharp-land-gate run in parallel).

Edges added: none (plan sha unchanged at 6b0990c5). The six fable-review-* group goals still say "Features here run
one at a time"; that text is stale under decision 1 and the plan owner updates it with set-group-goal (not done by
this feature).

### Old-versus-new waves

Plan commit 6b0990c5, each build on its own scratch copy of the store (bare repository, linked worktree and the
`derived.json` claims sidecar copied from the live store), caller
`superfield-auto-1-forgectl-same-group-parallel-by-default`. Neither command wrote to either copy.

`forgectl next -n 3 --json`:

```diff
  pick melt-test-live-recording-driver (primary)
- pick ccsd-key-store-quota-delete-and-durability
- pick ccsd-proxy-slot-release-and-timeouts
+ pick melt-deploy-native-provider-scram-verifier       touchpoints_declared true, overlaps []
+ pick melt-auth-administrator-removes-a-persons-passkeys touchpoints_declared true, overlaps []
- skip forgectl-gate-authority-not-caller-chosen (conflict): overlaps claimed forgectl-same-group-parallel-by-default at ctl/src/cmd/feature.rs
- skip melt-flow-host-logs-send-intent (conflict): overlaps claimed melt-flow-execution-runs-under-start-digest at melt/crates/melt-flow/src/host.rs
  skip (claimed) forgectl-same-group-parallel-by-default, melt-data-move-step-registry-in-batch-tx, melt-flow-execution-runs-under-start-digest
- beyond_n 14
+ beyond_n 16
```

`forgectl select-batch --max-speculative 5 --explain` (the ORDER block is identical in both builds):

```diff
  PRIMARY melt-test-live-recording-driver
- SPEC ccsd-key-store-quota-delete-and-durability
- SPEC ccsd-proxy-slot-release-and-timeouts
- SPEC melt-queue-tenant-scope-scout
- SPEC platform-anti-sybil-signals-scout
- SPEC blueprint-engine-fails-closed-and-bounds-rule-disclosure
+ SPEC melt-deploy-native-provider-scram-verifier
+ SPEC melt-auth-administrator-removes-a-persons-passkeys
+ SPEC melt-deploy-native-provider-broker-database-entry
+ SPEC melt-deploy-replica-leases-product-scopes
+ SPEC melt-flow-host-logs-send-intent
- SKIP melt-flow-host-logs-send-intent: touchpoints overlap melt-flow-execution-runs-under-start-digest (claimed, in flight) at melt/crates/melt-flow/src/host.rs
- SKIP forgectl-gate-authority-not-caller-chosen: touchpoints overlap forgectl-same-group-parallel-by-default (claimed, in flight) at ctl/src/cmd/feature.rs
- SKIP ccsd-monitor-tail-policy-signature-and-wipes: touchpoints overlap ccsd-key-store-quota-delete-and-durability at ccsd/crates/core/src/daemon.rs
+ OVERLAP melt-deploy-native-provider-scram-verifier melt-deploy-native-provider-broker-database-entry: melt/crates/melt-cli/src/deploy.rs, melt/crates/melt-cli/src/native_deploy.rs, melt/docs/design/deploy.md
+ OVERLAP melt-deploy-native-provider-scram-verifier melt-deploy-replica-leases-product-scopes: melt/crates/melt-cli/src/native_deploy.rs, melt/docs/design/deploy.md
+ OVERLAP melt-deploy-native-provider-broker-database-entry melt-deploy-replica-leases-product-scopes: melt/crates/melt-cli/src/native_deploy.rs, melt/docs/design/deploy.md
+ (and the three mirror lines of those overlaps)
+ OVERLAP melt-flow-host-logs-send-intent melt-flow-execution-runs-under-start-digest: melt/crates/melt-flow/src/host.rs (claimed, in flight)
  EXPLAIN
-   5 not parallel-safe: contextctl-change-feed-on-store-port, fastenv-one-verb-reader-for-gate-and-server, melt-http-trusted-proxy-client-address, orphan-code-keep-or-delete-decisions, platform-remove-caller-as-executor-routes
-   4 same group as the primary (melt): melt-auth-administrator-removes-a-persons-passkeys, melt-deploy-native-provider-broker-database-entry, melt-deploy-native-provider-scram-verifier, melt-deploy-replica-leases-product-scopes
-   3 touchpoint overlaps (as the SKIP lines above)
-   1 max_speculative already filled: loop-resume-conditions-checked
+   13 max_speculative already filled: every other eligible feature
    3 claimed by e69133331ca94ca8b58149c924ea24c80c68c36aba64bcc9c008302c31c50ac3/superfield-auto-1: forgectl-same-group-parallel-by-default, melt-data-move-step-registry-in-batch-tx, melt-flow-execution-runs-under-start-digest
```

What the diff shows: the wave now follows plan order into the melt group instead of jumping groups, and the
overlaps that used to be refusals arrive as report lines. The ordering itself is unchanged; decision 3 moves it to
workctl later.

The workctl pick for the same plan was not run from either build. The repository runs forgectl as the planner only
and forbids running workctl (`AGENTS.md`, "The loop"), and workctl's wave pick (`pick_wave`) runs only inside
`workctl run`, which has no read-only or dry-run mode. Derived from the code instead, with nothing running and three
free slots: the 0.20.0 workctl starts the 0.20.0 `next -n 3` wave as is; the new workctl starts
melt-test-live-recording-driver, melt-deploy-native-provider-scram-verifier and
melt-auth-administrator-removes-a-persons-passkeys, because all three declare touchpoints, none overlaps another
and none overlaps a claim.

### Rollout

The new build does not go on `PATH` until every node switches at once, and until the superfield-auto skill
(`~/superfield/prompts/skills/superfield-auto/SKILL.md`, outside this repository) also compares picks within one wave
and holds back undeclared picks. forgectl 0.20.0 reads every v6 file as newer and unreadable and skips it: against a
scratch copy of the store migrated to v6 it printed "is at plan format version 6 and this forgectl cannot make sense
of it, so it is being skipped" for 56 files, `show` reported "0 feature(s)", and `next -n 3` reported "No features
ready to develop." It wrote nothing. A plan migrated by one node is empty to an old binary on another.

## 12 November 2026: contextctl buys its line diff (`contextctl-knowledge-base-text-diff`)

- **Question.** An approver of a knowledge-base patch needs the text that will change, section by section.
  `template::diff_projections` and `template::diff_patch` render it. Build the line diff, or buy it?
- **Decision.** Buy `similar` (2.x, MIT OR Apache-2.0), with `default-features = false` and only its `text`
  feature, which pulls no dependency of its own. Step 5 of "Buy versus build" decided it: a line diff (Myers) is
  inert computation. It holds no state, schema, clock or identity (steps 1 and 2), it is not a hard part (step 3),
  and it changes only with the algorithm (step 4). `similar` is the mature, widely used Rust implementation.
  Correctness is the whole risk, so it is never hand-written. It is a plain function library, not a framework
  or a macro layer (step 6).
- **What stays ours.** The section walk, the fixed-section flag and the approver rendering are contextctl's,
  in `crates/contextctl/src/template.rs`. The diff runs over `str::lines`, so a last line with or without a
  newline is the same line, and a section whose bytes differ only there is still reported as replaced.
- **Boundary.** `crates/contextctl/tests/boundary.rs` adds `similar` to the direct allowlist. The
  `default-features = false` tree gains `similar` alone, which names no forbidden crate.

## 10 November 2026: `forge-flow-model` and `forge-flow` move to the shared `crates/` directory (`flow-crates-move-to-shared-crates`)

- **Question.** Design owner decision 1: may a product worker link the flow engine and the driver? Both crates lived in
  ctl, and ctl's rule 3 says the harness is not linked into products.
- **Decision.** Yes. The owner answered on 10 November 2026. `forge-flow-model` moved to `crates/flow-model` and
  `forge-flow` moved to `crates/flow`, beside `fastenv`, with `git mv`. Package names, versions and licenses are
  unchanged. Out of ctl they are libraries, not harness: `docs/engineering-strategy.md` lets Melt link listed
  Superfield libraries and bars only the harness binaries from products. `scripts/product-deps.toml` names them
  product `flow` and lets ctl and Melt link it. Platform and the rest still may not.
- **Neutral by test.** Neither crate depends on any ctl crate, on a crate that spawns a process or talks to a vendor,
  or on persistence. Each has `tests/boundary.rs`: a direct allowlist, a forbidden list over the whole tree, and a
  source scan (no `std::process` in `forge-flow`, no path into ctl in either). The checks are functions, and defeat
  tests feed them a bad input.
- **The last `forge-core` uses, cut without a behaviour change.** The capability name vocabulary
  (`capability_names`), `validate_mounts` (now `forge_flow_model::cache`) and `has_cycle_via` (now in
  `forge_flow_model::transitions`) are pure, so they moved into `forge-flow-model`. `forge-core` re-exports each, so
  every existing path still resolves. The condition evaluator and `CONDITION_TRUTH_TABLE` were already
  `forge-flow-model`'s. The one real `Database` user was `executor.rs` (`run_to_completion`, `StepRunner`,
  `StepContext`, `StepReply`, `FlowRunError`). No workctl command calls its loop, and workctl uses only
  `FlowRunError`. A loop over a whole `Database` belongs to the ledger, so the file moved to `forge-core` as
  `flow_run.rs`, unchanged apart from its imports. The driver is the engine. Deleting the dead loop is a separate
  feature, because this one changes no behaviour.
- **Tests that read ctl's own flows moved out.** `repository_flows_parse.rs` in ctl's tests holds the sweeps over
  ctl's `flows/` directory, with a guard that fails on zero files. The converter's own fixtures stay with the crate,
  so its sweep needs five files, not six.
- **Not claimed.** No Melt crate links the two crates yet. That is `melt-flow-product-worker-host`.

## 10 November 2026: workctl executions stay rows, and the driver is seeded from them (`workctl-loops-on-the-flow-driver`)

- **Question.** Design open question 2: does a `flow_executions` row in flight at the cut-over migrate to an event log,
  or finish on the old loop?
- **Decision.** Neither. The row stays the record. `RowLog`, a `LogStore` over the row, seeds the driver with
  `ExecState::adopt` when the log is empty, so an in-flight execution finishes on the new driver, once, from the step its
  row stands on. No library and no new format. The full reasons are in `technical/store-formats.md`, decision 6.
- **Hard rule met.** The execution is not stranded, because its current step is in flight. It is not advanced twice,
  because one loop advances it and one record holds the result. `one_driver` has the test, and
  `scripts/defeat-one-driver.sh` has the defeat run.
- **Not claimed.** The vendor CLI port and the run executor port do not honour the attempt key. A SIGKILL between the
  effect and the row save still reissues that one step, as step 7 states.

## 31 October 2026: the fastenv wire adapter speaks the frames and adds no library (`ctl-native-ci-wire-adapter`)

- **Question.** Should ctl link fastenv's client (`fastenv::backend::WireBackend`) or melt-runtime to reach the native
  server, or buy a client library?
- **Decision.** Neither. `crates/sandbox/src/native_wire.rs` writes the version 1 line protocol itself, over
  `std::os::unix::net::UnixStream`, with `serde_json` and `ring`, which the crate already depends on. No dependency
  was added.
- **Step 3 and rule 3.** The harness is not linked into products and products are not linked into the harness.
  `scripts/product-deps.toml` allows ctl neither link. ctl speaks the documented protocol, as `melt-flow` speaks
  flowd's.
- **Step 4.** The wire format is a public spec in `crates/fastenv/docs/service-seam.md`: one JSON line each way. A
  client for one JSON line needs no framework.
- **Step 5.** The inert pieces are bought. SHA-256 and ES256 verification come from `ring`. JSON comes from
  `serde_json`. The canonical-JSON body digest is about twenty lines, checked against a hand-computed vector.
- **Receipts.** Authenticating the provider is trust-model code (step 2), so ctl builds the check and imports only the
  signature primitive. The verifier key comes from operator enrollment in `NativeApproval`, never from the provider.
- **Guard.** `ctl_manifests_do_not_link_fastenv_or_melt` keeps the names out of every ctl manifest. The dependency
  lint (`scripts/check-product-deps.py`) needs no new allow row.
