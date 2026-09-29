# Runbooks: safe upgrades through ci, stage, and prod

Status: design. Pattern source: `~/robotmoney/devops` (read only). Execution: flowd.

## Rule

Every upgrade of a melt app goes through one runbook, and the runbook forces the same ordered preflight on three environments: **ci**, then **stage**, then **prod**. A later environment cannot start until the earlier one holds a valid receipt for the same artifact. No upgrade reaches prod by any other path.

## What robotmoney taught us

`robotmoney/devops` already runs this pattern for one product. What carries over:

- A runbook is one YAML file. It is the plan a dashboard renders, the program an interpreter runs, and the source of step names in the event log. There is no second table to keep in sync.
- Three fixed runbook kinds: `initialization`, `deployment`, `upgrade`. Only an `upgrade` may touch production.
- One file per version transition, `upgrades/<from>-to-<to>.yaml`. Both versions are required to select it. There is no "newest wins".
- Production is a role (`cutover`), never a literal host name. A file with a prod step must say `allow_production: true` or it fails to parse.
- Two idempotency modes. `check:` is a cheap live probe re-run every time. `receipt:` is for steps too costly or risky to redo. A receipt lists `depends_on` globs, a `ttl_hours`, and `artifacts`. A commit that touches none of the globs does not invalidate it.
- Human gates. A step with `actor: operator` parks the run until someone records a decision with `attest`.
- Prose docs and YAML cannot drift. A test fails when a doc names a step no file has, and the reverse.

What robotmoney found about flowd, and how melt resolves it:

- robotmoney concluded that `flowd` is a narrow per-node daemon. It answers two requests, "run this step confined" and "perform this gate action". It has no plan, no DAG, no `check`, no `receipt`, no `actor`. So they forked the step shape and did not run runbooks through `workctl`.
- melt agrees with the analysis and still uses flowd. **flowd executes each step. `melt-runbook` decides which step runs next.** The interpreter owns the DAG, receipts, gates, and attestation. For every step that runs, it sends one confined-run request to flowd and reads back the result. That is the job flowd was built for, and it gives every step capability grants and an audit line for free.
- A melt runbook is therefore not valid input to `workctl flow register`. That is deliberate. The step vocabulary (`id`, `run`, `needs`, `runs-on`, `env`, `timeout_minutes`) stays recognizable.

## Environments and the promotion chain

Three environments, in order. Each has its own preflight set and its own receipts.

| Env | Where it runs | Purpose | Blocks the next env until |
|---|---|---|---|
| `ci` | the CI runner, in `melt-runtime` containers | prove the artifact is correct in isolation | every ci preflight has a receipt for this artifact digest |
| `stage` | the stage cluster, a twin of prod | prove the artifact upgrades a copy of real state | every stage preflight has a receipt, and the rehearsal report is attested |
| `prod` | the production cluster, role `cutover` | perform the upgrade | not applicable. Its own steps end with postflight and a report |

The artifact is named by image digest, not tag (DEPLOY-C-016). A receipt binds to `(runbook, step, artifact digest, depends_on hash)`. A new digest invalidates every receipt.

## Steps every upgrade runbook contains

Step ids are fixed. Lanes and section numbers do not change between releases. This is the exemplar. A runbook may add steps and may never remove one.

| Env | Step id | Kind | What it proves | Blueprint |
|---|---|---|---|---|
| ci | `gate:code-readiness` | check | a release candidate tag points at HEAD, quality gate and all suites are green on that digest | DEPLOY-C-013, PROCESS-P-009 |
| ci | `gate:image-provenance` | check | the digest is signed and the admission policy accepts it, no shell in the image, no build tools | DEPLOY-P-018, WORKER-C-001, ENV-C-014 |
| ci | `gate:migration-review` | check | every pending migration has all five compatibility boxes checked, is expand-only for this release, and was read in full | DATA-C-036, DEPLOY-C-046, DEPLOY-P-010 |
| ci | `gate:compat-fixtures` | receipt | new code works against the old schema and old code works against the new schema, using recorded fixtures | DEPLOY-P-007, DEPLOY-C-029 |
| ci | `rehearse:ephemeral` | receipt | the upgrade runs on a throwaway Postgres seeded from fixtures, migrations apply, postflight passes | TEST-P-001, ENV-P-005 |
| stage | `baseline:pre-upgrade` | receipt, ttl 2h | records what stage runs now: digests, schema version, health, row counts | DEPLOY-D-006 |
| stage | `backup:restore-proof` | receipt, ttl 48h | a labeled snapshot restores to a twin and passes checks | DEPLOY-P-017, DEPLOY-C-034, DATA-C-018 |
| stage | `preflight:live` | receipt, ttl 2h | this database is safe to migrate: no long locks, free disk, replica lag, no failed migrations, pending queue depth | DEPLOY-C-046, DEPLOY-C-032 |
| stage | `rehearse:twin` | receipt, ttl 48h | the digest migrates a restored copy of stage data and postflight passes | DATA-P-011, DEPLOY-P-008 |
| stage | `rehearse:rollback` | receipt, ttl 48h | rolling back to the prior digest works on the twin, with no down-migration | DEPLOY-C-045, DEPLOY-C-037 |
| stage | `report:stage-rehearsal` | operator gate | a human reviewed the rehearsal and filed the report | PROCESS-D-004 |
| prod | `baseline:pre-upgrade` | receipt, ttl 2h | same as stage, on prod | DEPLOY-D-006 |
| prod | `backup:snapshot` | check | a fresh labeled snapshot exists and is verified | DEPLOY-P-017 |
| prod | `preflight:live` | receipt, ttl 2h | same probes as stage, on prod | DEPLOY-C-046 |
| prod | `authorize:cutover` | operator gate | a human with the cutover scope approves this digest for prod. CI can never do this | DEPLOY-P-012, DEPLOY-P-021, DEPLOY-C-027 |
| prod | `execute:migrate` | run | migration job, waits, aborts on failure | DEPLOY-D-009, DEPLOY-X-009 |
| prod | `execute:rollout` | run | rollout in order: migrations, frontend, worker, static web. Each phase health-gated | DEPLOY-P-008, DEPLOY-C-033 |
| prod | `verify:postflight` | check | liveness, readiness, deep health, smoke suite, one trace end to end | DEPLOY-P-015, DEPLOY-C-033 |
| prod | `rollback:eager` | always-on guard | on any health failure after cutover, restore the prior digest at once, then park in `blocked` | DEPLOY-P-016, DEPLOY-X-007 |
| prod | `report:production-rollout` | operator gate | a human files the rollout report | PROCESS-D-004 |

Every step writes an audit record (timestamp, operator, tag, environment, phase, outcome, duration, digest) to `deployments.jsonl` and `episodes` (DEPLOY-D-006, DEPLOY-C-035).

## File format

```yaml
name: app-upgrade-v1.4.x-to-v1.5.x
runbook: upgrade            # initialization | deployment | upgrade
allow_production: true      # required for any step with runs-on: cutover
defaults:
  env: stage                # ci | stage | prod
  lane: staging
steps:
  - id: gate:code-readiness
    env: ci
    label: "the candidate is allowed to proceed"
    check: "test -n \"$(git tag --points-at HEAD -l \"$TARGET_TAG\")\""
  - id: backup:restore-proof
    env: stage
    needs: [gate:code-readiness]
    receipt:
      depends_on: ["repo:crates/db/**", "repo:crates/melt-cli/src/restore.rs"]
      ttl_hours: 48
      artifacts: ["$BACKUP_DIR/preupgrade-<STAMP>.dump.enc"]
    run: ["melt runbook step restore-proof"]
  - id: authorize:cutover
    env: prod
    runs-on: cutover
    actor: operator
    needs: [report:stage-rehearsal]
```

Fields: `id`, `label`, `env`, `lane`, `needs`, `runs-on`, `run`, `check`, `receipt`, `retry` (only with `check`), `always`, `actor`, `secret_files`, `timeout_minutes`, `planned_minutes`, `env_vars`, `working_directory`. Unknown fields are a parse error.

Parse-time refusals:

- a `cutover` step without `allow_production: true`
- a `runs-on` that names a literal host instead of a role
- a step with both `check` and `receipt`, or `retry` without `check`
- an `env: prod` step whose `needs` chain does not pass through every `env: stage` step of the fixed catalog
- an `env: stage` step whose `needs` chain does not pass through every `env: ci` step of the catalog
- a missing step from the fixed catalog
- a secret value inline. Secrets are `secret_files` paths only

The refusals are what make the chain a rule and not a habit.

## The interpreter

`melt-runbook` reads a file, validates it, and runs it. Its job:

1. Parse the restricted YAML subset. Refuse anchors, tags, merge keys, and flow style.
2. Resolve `needs` into a DAG. Refuse cycles.
3. For each step in order, decide: skip on a valid receipt, run a `check` probe, park on an operator gate, or run.
4. To run, send a confined-run request to flowd with the step's declared capability grant. Read the exit status and captured output.
5. Write a receipt when a `receipt` step succeeds. Bind it to the artifact digest and the `depends_on` hash.
6. Append events: `exec:start`, `step:start`, `step:end`, `gate`, `exec:end`. The same vocabulary anomaly and Control Tower read.
7. On any failure after `execute:migrate`, run `rollback:eager` before anything else.

A run is resumable. Re-running the same file with the same `--from`, `--to`, and digest picks up where it stopped, because receipts and attestations persist.

## Attestation

`melt runbook attest <file> <step-id> --detail "..."` records a human decision for an `actor: operator` step. The record carries the operator's identity from `melt-auth`, the digest, and a timestamp, and is written through the audit-first path. `authorize:cutover` requires the `cutover` scope. An agent token can never attest it (AUTH-P-003, DEPLOY-P-012). Attestation of a step expires with the digest it named.

## Commands

| Command | Does |
|---|---|
| `melt runbook validate <file>` | parse and apply every refusal |
| `melt runbook preview <file> --from X --to Y` | render the plan and mark which steps have valid receipts |
| `melt runbook run <file> --from X --to Y --digest D --env ci\|stage\|prod` | run one environment's steps |
| `melt runbook attest <file> <step> --detail "..."` | record an operator decision |
| `melt runbook status` | list runs, parked gates, and receipt expiry |
| `melt runbook emit` | record a hand-followed runbook into the same event log |
| `melt new-upgrade <from> <to>` | copy the exemplar and re-derive `depends_on` |

`run --env prod` refuses unless stage receipts and the stage attestation exist for the same digest.

## Where it runs

- CI runs `melt runbook run --env ci` on every release candidate. The three ci receipts are a required check in the ruleset (`bypass_actors: []`).
- Stage and prod are run by an operator or by an orchestrating agent through workctl, driving `melt-flow`. The agent may run everything except an operator gate.
- Prod credentials are minted per operation with a short TTL and minimal scope (DEPLOY-P-020). A static kubeconfig is refused.

## Keeping docs and YAML in sync

`docs/runbooks/*.md` name each step in a fenced block tagged `step`. A test in `melt-test` fails on any step a doc names that no file has, and on any file step no doc names. `melt check` runs it.

## What melt generates

`melt new` writes `runbooks/{initialization,deployment}.yaml`, `runbooks/upgrades/README.md`, and the exemplar `runbooks/upgrades/v0.0.x-to-v0.1.x.yaml` with the fixed catalog. It also writes `docs/runbooks/upgrade.md` with the step blocks and the doc-drift test.

## Out of scope

- Cluster provisioning and host bootstrap (DEPLOY-P-013, DEPLOY-P-019). That is `melt deploy init` and belongs to M9.
- Choosing a single orchestrator for containers. `melt-runtime` and the manifest emitter cover it.
- Runtime detection of API and DB version skew. The compatibility rules and fixtures cover it for now.
