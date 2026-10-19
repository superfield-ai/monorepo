# Phase 2: minimum viable workctl → forgectl → flowd

> **Rationale, not the work list.** The order of work, the release process
> and the current state are in [`../engineering-plan.md`](../engineering-plan.md)
> and `forgectl show-plan`. This page is kept for its code review findings,
> the metrics and the evaluation design. Feature ids it proposes may not exist
> in the plan; `../engineering-plan.md` lists which items still have no feature.

**Status: proposed, rewritten 2026-09-16 after a four-part code review.**
Scope is the three shipped binaries — `flowd`, `forgectl`, `workctl`.
`contextctl` is out of scope: unspecified, mentioned only in README.md.

The dated cross-cutting implementation overlay is [Architecture status after
the Astra review](../architecture-status.md). It is authoritative for the
distinction between specified behavior and behavior proven by the installed
binary.

## Why this rewrite

The first draft was derived from `forgectl show-plan` — "what is still open
in the ledger" (178 features, 170 archived, one linear `flowd v2 transport`
chain left). That is circular: the ledger only holds features someone
already specced. It produced a plan that treated flowd v2 hardening as the
only work left, buried the real MVP acceptance test (this repo running its
own loop unattended), dropped multi-node gaps the architecture doc itself
calls real, and had no evaluation — so the project's central claim would
ship untested.

Worse, the code review below shows the ledger **overstates** what is done:
features archived as merged have stubbed server methods and unenforced
acceptance criteria, and the v1 boundary that flowd exists to provide is
defeatable by any socket client. "Archived" is not "true." This plan is
built top-down from an MVP scenario, then checked against the code, then
diffed against the ledger. Where a step names a feature id, it exists in
the plan store; **new** means `add-feature` + `spec` is needed.

## The MVP scenario

> An operator installs flowd on one Linux node, points `workctl run` at a
> repo with N specced features in a forgectl plan, and walks away. They
> return to a trunk with those features merged in dependency order, every
> merge backed by a green containerised gate that flowd ran and recorded,
> and an audit trail that says which agent did what and why anything that
> did not merge did not merge. There is no human in the loop: a feature the
> loop cannot finish is parked with a named reason (spec defect, policy
> refusal, spin), the operator fixes the cause, and the loop picks it up
> again — never an approval step. Nothing an agent process can set, read,
> or send over a socket gave it the power to merge, push, or reach a
> secret.

**Definition of done**: the scenario runs on this repo, measured by the
Phase 2 harness, with the comparative result recorded — and every "Nothing
an agent can…" clause has a test that goes red when the guard is deleted.

## Phase 0 — name the metrics

Thesis: *agents driving development through ctl spin less on project
management and git than the same agents driving it through GitHub.*

| Metric | How measured |
|---|---|
| Coordination share | tool calls + tokens labelled *coordination* (plan/issue/PR/status/"what's next"/branch juggling/rebase) vs. *engineering* (read/edit/test) |
| Spin events | repeated identical or near-identical actions; re-reading unchanged state; `dag::is_spinning` / `SPIN_THRESHOLD` hits |
| Turns to first commit / to merge | from claim (issue assignment in the baseline) |
| Stale-base failures | merges refused/reverted because the branch was behind trunk |
| Duplicate hand-outs | same feature worked by two agents (the 2026-08-24 triple-claim and the double-dispatch bug in Phase 1 are the fixtures) |
| Parked units | count, reason, and whether the loop auto-readmitted after the cause changed |
| Wall clock to merge | per feature and per corpus |

N≥5 runs per arm with spread. Deliverable: `docs/eval/metrics.md` + the
classifier label taxonomy. **New**: `eval-metrics-taxonomy`.

## Phase 1 — repairs before any completeness claim

These are bugs in shipped, archived work. They come before the harness
because the harness would otherwise measure a system whose guarantees are
fictional. Severity-ranked within each binary; path:line from the review.

### flowd — the boundary is currently defeatable from the socket

1. **Caller-supplied `SandboxConfig.docker_args`/`env`/`workdir` are
   honoured verbatim.** `crates/sandbox/src/lib.rs:613-622` copies
   `docker_args` into argv and honours caller `--user`/`--privileged`/
   `--cap-drop`/`--network` (`:537-575`); `env` names become `-e NAME`,
   forwarding *flowd's own* environment — every `env_var:` secret source —
   ungranted and unscrubbed (`:609-612`, acknowledged at
   `crates/flowd/src/spawn.rs:147-152`). Container uid comes from
   `owner_of(workdir)` with a caller-chosen `workdir` (`server.rs:521`), not
   `SO_PEERCRED` as `daemon.md` §6 says. A `flowd-clients` member can mount
   `/etc/flowd`, run as `flowd`, and read `push-key`/`policy.yaml`/secrets.
   **New**: `flowd-request-shape-lockdown` — flowd resolves image, uid,
   mounts, network, and env from *its own* config keyed by project; the
   request carries intent, never docker argv.
2. **Run ledger proves nothing; `merge-feature` pushes unverified
   content.** `sha`/`workflow_hash`/`commands` are caller-supplied
   (`crates/core/src/bound.rs:229-242`); `has_passing_run`
   (`ledger.rs:91-105`) matches labels the caller wrote; `merge.rs:233-246`
   merges `args.branch` without checking it resolves to `head_sha`; trunk
   name and push URL are read from the caller's repo (`merge.rs:154-174,
   306`). `--no-push` skips the ledger check entirely (`gate.rs:83-108`).
   **New**: `flowd-ledger-binds-object` — ledger rows are written by flowd
   from what it ran, keyed on the object id it checked out; merge verifies
   branch tip == recorded sha; remote comes from flowd's project config.
   (This is the v1 shape of what `flowd-v2-execution-attempts-provenance`
   does properly; do the minimal v1 fix now, don't wait.)
3. **Secret files readable by the caller via host path.** Delivered 0400
   chowned to the caller uid under a 0711 run dir (`secrets.rs:247`,
   `server.rs:591-595`); the only barrier is `run_root` 0770, which
   `RuntimeDirectoryPreserve=no` wipes and `reconcile.rs:69` recreates at
   umask default; self-check never inspects it (`selfcheck.rs:381-490`).
   **New**: `flowd-run-root-mode` — flowd owns the mode on every start,
   self-check refuses to serve otherwise, secret files are bind-mounted
   from a flowd-private path not a caller-reachable one.
4. **Proxy allowlist bypass on CONNECT.** Decision uses peeked SNI
   (`proxy.rs:312-317`) but dials the CONNECT target (`:299,323`); any port;
   gateway-bound listener exposes host services to the egress network.
   **New**: `flowd-proxy-connect-target` — allowlist the CONNECT host
   *and* require SNI == CONNECT host; port allowlist; bind on the egress
   network only.
5. **Second flowd kills the live one's containers.** `reconcile_orphans`
   (`docker rm -f` every `flowd.run` label) runs before the bind race
   (`main.rs:165` vs `:187`). Fix: reconcile after winning the bind.
6. **Idle exit mid-run.** `serve` tracks accept time only and
   `process::exit(0)`s at `idle_timeout_secs` while a run thread is inside
   a long `cargo test` (`server.rs:233-241`); `lazy-spawn.md:78-83` claims
   otherwise. Fix: count in-flight runs.
7. Fail-open on unparseable `now` → expired policies treated as live
   (`server.rs:340`). Fix: fail closed.

Items 5–7 are small; bundle as **new** `flowd-v1-lifecycle-fixes`.

### workctl — the loop can run the same work twice

1. **Double-dispatch inside one `workctl run`.** `run_with_timeout`
   abandons the thread on timeout but cannot stop it
   (`workctl/src/continuous.rs:341-346, 359-392`); defaults let a unit run
   25×300s against a 300s work timeout (`harness.rs:220-233`). The claim is
   not released until `max_stalls=2`, `pick_candidate` re-offers it,
   `try_claim` grants the same owner (`execution_store.rs:287-295`),
   `resumable_exec_id` returns the same exec id → a second agent runs the
   same execution in the same worktree while the first is still going.
   **New**: `workctl-unit-cancellation` — a unit is a cancellable
   process-group/container, not a thread; timeout kills it and confirms
   before the claim is touched.
2. **Zombie agent containers on timeout.** `invoke` kills the `docker run
   --rm` client (`crates/agent/src/lib.rs:224`) with no `--name`/`--label`
   (`workctl/src/sandbox.rs:474-483`), so the container keeps running with
   the worktree mounted. Same feature as above: label every container with
   the exec id, kill by label.
3. **Parking is not durable.** `needs_operator` is an in-memory map printed
   at exit (`continuous.rs:598, 767-773`); a `Permanent` failure releases
   the claim and drops the record (`:752-761, 836-888`), so after every
   restart the loop re-spends a full agent round to hit the same flowd
   refusal. **New**: `durable-parking` — parked state with reason lives in
   the execution store, is excluded from selection, and is re-admitted when
   the reason's input changes (policy file hash, spec version, dependency
   state). This is the no-human-in-the-loop primitive.
4. **Live rewrite mutates a running execution.** `apply_rewrite_if_configured`
   flips Live steps (`harness.rs:1068-1083`) while `flow_current_prompt`
   reads them live (`db.rs:1526-1536`) with no in-flight check. Fix:
   executions pin a flow version at start.
5. A panicking agent thread is dropped by `filter_map(.ok())`
   (`governance.rs:285`) and re-prompted next round. Fix: panic == failed
   step.

### forgectl — workflow bugs an operator hits on day one

1. **`ensure-worktree` can never attach to an existing branch.** Both arms
   of `src/cmd/workflow.rs:143-153` call `git_worktree_create`, hard-wired
   to `git worktree add <path> -b <branch>` (`crates/git/src/lib.rs:438-440`);
   `-b` fails when the branch exists, stderr is discarded, the user sees
   "failed to create worktree". Every `capture` → `ensure-worktree` sequence
   is broken. Fix: branch-exists arm uses `git worktree add <path> <branch>`;
   surface git's stderr.
2. **`cleanup-worktrees` orphans bytes.** 25 dead `../wt-*` dirs, 78 GB,
   no `.git` — `git_worktree_remove` (`workflow.rs:204`) fails on dirty
   trees, the error is swallowed, `prune` unregisters them. Two path
   conventions (`../wt-{id}` vs `~/tmp/superfield-worktrees/ctl/`). Of 11
   registered `adhoc/*` worktrees, 9 are merged and never reaped because
   they match no feature branch. Fix: `--force` with a report; one path
   convention; reap merged adhoc branches.
3. **Lease displacement races live work.** `claim_feature`
   (`src/lib.rs:117-135`) overwrites `claimed_by` on expiry with no check
   that the branch has moved since the lease started; `is_claim_blocking`
   (`dag.rs:594`) is purely time-based. Fix: a displaced claim over a
   branch that advanced since the lease began is refused with the prior
   owner named (matches the existing "reclaim under the prior owner's
   name" practice).

### CI / tests — green gates that would stay green with the guard deleted

1. **Confinement table contradicts code.** `docs/architecture.md:1332`
   says `run:` steps are "never run unconfined"; `crates/ci/src/exec.rs:18-26,
   704-710` runs a `run:` step with no `container:` and no image **on the
   host as the caller's uid**. `ci-exec` refuses; the flow engine does not.
   Fix the code (refuse by name, same as `ci-exec`).
2. **Secrets scrub has no end-to-end test.** Only string-level unit tests
   (`crates/flowd/src/secrets.rs:677-719`); deleting the scrub call in
   `spawn.rs` goes green. Add a container test that prints a granted secret
   and asserts stdout/JSONL are clean.
3. **Docker-dependent tests silently pass without Docker.**
   `skip_without_docker()` → `return` → green (`tests/ci_exec_command.rs:68,
   279,343,467,584,645`; `tests/ci_worker_pull_loop.rs:91,293`). Make them
   `#[ignore]`-with-reason or hard-fail so the report counts them.
4. **`write-test-report.sh` never reads the run's outcome** — `executed =
   collected − ignored` from two `--list` passes; a crashed run reports
   full execution. Fix: derive from the actual test output.
5. **This repo's own gate is `--privileged` with the checkout mounted
   rw** (`crates/sandbox/src/lib.rs:537-539` under `nested_containers`,
   requested for the *whole* `ci.command` in `.forgectl.yaml`) plus
   `--network=bridge -e HTTP_PROXY=` — full egress, no allowlist. Documented
   as "relaxes three defaults" but never as "isolation is void for this
   repo." Either split the docker-in-docker tests into their own granted
   step and confine the rest, or say in the doc that the dogfood gate is
   unconfined.
6. **A `/tmp` `rm -rf` heuristic is compiled into production crates.**
   Commit c284903 generated 93 hash-suffixed copies of
   `sweep_dead_scratch_dirs_<hash>()` (3,672 insertions, 98 files) via the
   repo-root `insert_sweep*.py`; it deletes any temp entry containing
   `forge|workctl|trunk` whose numeric fragments aren't live PIDs — a
   timestamp counts as a dead PID (`src/cmd/system.rs:346-385`,
   `crates/ci/src/slots.rs:166-205`, seven copies in `crates/flowd/src/*`).
   Fix: one test-support helper scoped to a per-run root; delete the 93
   copies and the generator scripts.
7. **Ambient-state tests**: 7 CLI test files spawn `forgectl` without
   `current_dir` (`binary_version_stamp`, `capability_surfaces`,
   `gh_compat`, `git_serve_forced_command`, `import_export`,
   `set_group_field_commands`, `set_problem_command`) and 10 never override
   `HOME`/`XDG_CONFIG_HOME`, so the operator's real
   `~/.config/forgectl/config.yaml` changes their behaviour. Env scrubbing
   is hand-copied into 48 sites. Fix: one `tests/support` helper that sets
   cwd, HOME, and scrubs `FORGECTL_AGENT`/`FLOWD_BIN`.

Bundle 1–5 as **new** `ci-test-honesty`; 6–7 as **new** `test-hygiene`.

**Gate for Phase 1**: for every "Prevented" line in `daemon.md` §2 and every
row in `architecture.md`'s confinement table, a test exists that goes red
when the guard is removed (the "defeat run" this repo already requires for
new features, applied retroactively).

## Phase 2 — the agentic eval harness

Two arms, same agent CLI/model/settings, same frozen repo snapshot and
feature corpus:

- **ctl arm**: workctl + forgectl + flowd on this node.
- **GitHub arm**: `gh` + issues/PRs/Actions + merge queue against a
  throwaway GitHub repo (or Gitea/Forgejo locally — decide once, record).

Build on what exists: workctl spawns vendor CLIs as subprocesses and can
capture transcripts; `superfield-ops:loop-grade` normalises transcripts and
grades against an execution contract; budgets and spin-check live in the
flow engine. **New** features:

1. `eval-corpus` — frozen snapshot + N specs identical in both arms. Include
   at least one non-Rust project (Python or TS): the review found no
   hard-coded Rust assumptions in forgectl/ci but also no non-Rust fixture,
   so it is unproven.
2. `eval-transcript-capture` — per-run archive, both arms, stable schema.
3. `eval-classifier` — coordination / engineering / spin per Phase 0;
   deterministic rules first, LLM judge only for the residue with its
   agreement rate reported.
4. `eval-baseline-github` — the GitHub-arm driver.
5. `eval-report` — per-metric, per-arm, with variance, transcripts linked.

## Phase 3 — unattended dogfood on this repo

`workctl run` has never driven a feature of this repo claim→merge through
flowd unattended — `stopgap-retirement`'s first criterion, which is why it
is `wontfix`. Its dependencies are all merged; only the demonstration is
missing. Note its spec is stale: it names `scripts/sync-plugin-vendors.sh`
and `plugins/common`, both removed in 6d85e54 (the plugin surface is now
the single tree `plugins/forgectl/`, checked by `tests/plugin_command_surface.rs`
and `tests/plugin_packaging.rs`).

1. `forgectl reopen stopgap-retirement`, re-spec against the current plugin
   layout, and satisfy criterion 1 with a Phase 1 or Phase 2 feature as the
   guinea pig — after Phase 1's workctl fixes, or the run will double-dispatch.
2. Delete the loop stopgap surface per its handoff; plugin version bump.
3. Rewrite `docs/architecture.md` ~L62 and ~L91 (still say
   `workctl-resumable-workers` "has not landed" and present `demo-loop` as
   the live loop) and `:1332` (the confinement row Phase 1 fixes).
4. Delete `next_agent.md`, `.claude/RESUME.md`, `dispatcher.rs`,
   `insert_sweep*.py`, `fix_tmp_dirs.py`; remove `docs/plan/phase-flowd.md`,
   superseded by this document (done 2026-10-19).

## Phase 4 — MVP gaps, now settled by the review

| Gap | Verdict | Action |
|---|---|---|
| Vendor/model failover | **Does not exist.** Registry + lookup only (`crates/agent/src/presets.rs:78-156`); one vendor per run (`governance.rs:56-65`, `continuous.rs:548-551`); a vendor error just fails the step (`flow_engine.rs:216`). README's "routing and failover" overstates. | **New** `vendor-failover` — in MVP: architecture.md's own motivation says one bad model must not stall the loop |
| Parked-with-reason | **Not durable** (Phase 1 workctl #3). | `durable-parking`, Phase 1 |
| Operator observability | **None while running.** `workctl supervisor status` = pid liveness (`governance.rs:1634-1700`); events to stdout only (`continuous.rs:960`); `examples/dashboard` is an unwired TS example. | **New** `workctl-status` — a read-only table from the execution store + plan: per worker (unit, step, elapsed, budget), parked units with reason, spinning units. No daemon, no endpoint. |
| Cold-start install | **Aspirational** for the separate-uid profile. `install-flowd.sh --prefix` is untested; `dogfood_selfcheck.rs` proves only same-uid; seeded config has `capability_grants: []`, no `push:`, placeholder `push-key`; docker-group removal is an echoed instruction; `useradd --groups docker` fails without the group. Dev-profile flowd is same-uid with config/policy/keys under `~/.config/flowd/` — every gate test here proves plumbing, not the uid boundary. | **New** `install-path-tested` — a VM/container test that runs the installer, boots the unit as `flowd`, and proves the agent uid cannot read `/etc/flowd` or the socket without group membership |
| Multi-node claims | **Confirmed interim.** `node claim --peer` takes `<node-id>=<path-to-plan-store>` — a filesystem path standing in for ssh, "no discovery yet" (`src/lib.rs:1384-1386`); `peer-status` only announces into the local store (`src/fragments/ci_support.rs:606-627`); `ci-worker` peers are explicit `--peer` paths, `.forgectl.yaml` `peers:` unread. | **Decision needed**: multi-node in MVP? If yes, **new** `roster-driven-peers` and Phase 5's `peer-receipts` moves up. If no, the docs stop calling it a gap. |
| `ci.workflow` DAG fan-out | Confirmed sequential, single slot (`crates/ci/src/workflow.rs:26-70`); the *native* flow parser already handles `needs`, `runs-on` list, `timeout-minutes`, `strategy.matrix` (`crates/flow/src/parse.rs:62,70,619-737,1202`). | **New** `ci-workflow-dag-fanout` — in MVP; a GitHub Actions baseline makes sequential-only visible |
| CI importer parity | Importer refuses what the engine accepts (`workflow_lint.rs:119,133,166,177`). Refuse-not-drop, so not a bug. | **New** `ci-import-parity`, low risk |
| Two drifting CI definitions | `.forgectl.yaml` `ci.command` vs `.github/workflows/ci.yml` (a forgectl flow, not valid GHA; `--locked`, `cargo audit`, plugin check differ). `ci.workflow: []` means `ci.yml` gates nothing. | Fold into `ci-test-honesty`: one definition |
| Agent sandbox unconfigured | `.forgectl.yaml` `sandbox.image: ''` on the dogfood node. | Set it in Phase 3 |

## Phase 5 — flowd v2 transport (hardening, re-ranked)

The chain is unchanged in content and strictly serial:

```
→ flowd-v2-execution-attempts-provenance   [risk 9]  ready now
  flowd-v2-runtime-supervision             [risk 9]
  flowd-v2-peer-receipts-protected-push    [risk 9]
  flowd-v2-client-migration                [risk 6]  ← forgectl/workctl's stake
  flowd-v2-platform-qualification          [risk 5]
  flowd-v2-retire-uid-authority             [risk 7]
  flowd-v2-decisions-recorded              [risk 3]
```

**But the archived v2 features are libraries, not a daemon.** The `flowd`
binary serves only the v1 unix socket (`crates/flowd/src/main.rs:187-351`).
`FlowdService`/`FlowdAdminService`/`DurableStore` are instantiated only by
in-process tonic servers in `crates/flowd-client/tests/*.rs`; `main.rs`
never calls `bootstrap_operator`; no TLS config loading, no
`/var/lib/flowd/operations` wiring. `submit_run` emits five canned
`"output line i"` events and `Succeeded` (`flowd-proto-grpc/src/lib.rs:556-589`);
`perform_gate` returns `{"status":"ok"}` (`:597-627`); `preview_run` is
canned (`:495-514`); `renew_operation_lease` hardcodes 3600 (`:934`). The
proto lacks `BeginExecution`/`GetExecution`/`CancelExecution`/
`RenewExecutionLease` that `client-migration`'s criteria require
(`flowd.proto:337-349`). `flowd-v2-durable-operations`' criterion "caller
cannot nominate an arbitrary host path or git URL" is enforced nowhere.
`crates/flowd-proto-http` is excluded from the workspace, never built.

So before step 1 of the chain: **new** `flowd-v2-served` — the daemon
actually listens on the v2 carrier with real handlers backed by the v1
executor, `proto-http` deleted or re-included, and every archived v2
feature's criteria re-verified against the running binary (reopen what
fails). Then the chain, with each step's `Agent Handoff` read first.

**Ranking**: after Phases 1–4 unless the multi-node decision is "yes," in
which case `flowd-v2-served` → `peer-receipts-protected-push` becomes
MVP-critical. Either way it runs on a second worker; its touchpoints
(`crates/flowd*`, `crates/ci`, `crates/sandbox`) barely overlap Phases 2–4.

## Phase 6 — named leftovers

| Item | Decision |
|---|---|
| Dead `FlowExecutor` (`crates/flow/src/executor.rs`; constructed only in `scheduler.rs` tests) | **In**, trivial |
| DSL phase 6, flows as files under `.forgectl/flows/` (`register_flow` still writes the DB sidecar, `db.rs:1199-1225`) | **In**, **new** `flows-as-files` |
| `crates/supervisor` — retired design, no binary depends on it; `workctl supervisor status/stop` is a pid-file shell | **In**: delete with `workctl-status` |
| Two loop impls: `run_loop` (`governance.rs:970`) and `run_continuous`; 214 lines of retired loop in a `/* */` block (`flow_engine.rs:248-461`); `workctl/src/main.rs` assembled with `include!` | **In**: delete the dead loop and the comment block; modules not `include!` |
| `crates/ctl-compat` 1591 lines for one `recognize()` call; `serde_yaml` kept alive by `workflow_lint.rs` alone | **In**, low priority |
| Committed generated `.opencode/` with an absolute `REPO_ROOT` baked in | **In**: generate at install, don't commit |
| `grouping-vs-scheduling.md` ("nothing here is implemented") | **Out** of MVP |
| Hot files >1500 lines (`config.rs` 1994, `db.rs` 1966, `sidecar.rs` 1964, `bound.rs` 1773, `ci_support.rs` 1679, `dag.rs` 1676, `harness.rs` 1742, `governance.rs` 1738) | **Out** as a project; split opportunistically when touched |

## Sequencing

- **Critical path**: Phase 0 → Phase 1 (flowd boundary + workctl loop
  correctness first, they gate everything) → Phase 2 harness → Phase 3
  dogfood → Phase 4 features.
- **Second worker, in parallel from the start**: `flowd-v2-served`, then
  the Phase 5 chain.
- **Anytime**: Phase 6.
- **Done** = the MVP scenario runs on this repo end to end; the Phase 2
  report exists with both arms and variance; every boundary claim in
  `daemon.md` §2 and the confinement table has a red-when-deleted test;
  `docs/architecture.md` has no "not yet landed" claim about a merged
  feature and no "never unconfined" claim the code contradicts; the
  multi-node decision is written down.

## Ledger corrections to make now

- `flowd-v2-durable-operations`, `flowd-v2-enrollment-sessions`,
  `flowd-v2-transport-prototype`: archived, but unserved (see Phase 5).
  Record the gap on each (`set-handoff`) rather than reopening — the
  library work is real; `flowd-v2-served` owns wiring it.
- `stopgap-retirement`: spec references deleted files; re-spec on reopen.
- `flowd-v1-boundary-repairs`: archived, yet Phase 1's flowd findings are
  exactly v1 boundary repairs. Reopen or supersede with the four new
  features above; don't leave "boundary repairs: done" in the ledger next
  to a socket that accepts `--privileged`.
