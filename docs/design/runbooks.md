# Runbooks: safe upgrades through ci, stage, and prod

Status: design. Pattern source: `~/robotmoney/devops` (read only). Execution: **workctl**, with flowd confining each step.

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

What robotmoney found about the flow DSL, and how melt resolves it:

- robotmoney studied workctl's `Flow` schema and found it has no `check`, `receipt`, `actor`, or `retry`. The parser is `deny_unknown_fields`, so extra keys are a hard error. They forked the shape and did not run runbooks through workctl.
- melt does run runbooks inside workctl. **A melt runbook is a valid workctl flow file, with no extra keys.** workctl schedules it (`needs`), routes each step to a node by label (`runs-on`), and hands each `run` step to flowd for confined execution. Nothing in ctl changes and nothing is sent to it.
- The idempotency, gate, and promotion semantics that workctl lacks are not new keys. They are the `melt runbook` commands each step calls, configured through the step's `env`, which is a valid field. `melt-runbook` is the library behind those commands plus a validator.

## Environments and the promotion chain## Environments and the promotion chain

Three environments, in order. Each has its own preflight set and its own receipts. In workctl each environment is a set of nodes carrying a label (`env:ci`, `env:stage`, `env:prod`). A step's `runs-on` picks the environment.

| Env | Where it runs | Purpose | Blocks the next env until |
|---|---|---|---|
| `ci` | the CI runner, in `melt-runtime` containers | prove the artifact is correct in isolation | every ci preflight has a receipt for this artifact digest |
| `stage` | the stage cluster, a twin of prod | prove the artifact upgrades a copy of real state | every stage preflight has a receipt, and the rehearsal report is attested |
| `prod` | the production cluster, role `cutover` | perform the upgrade | not applicable. Its own steps end with postflight and a report |

The artifact is named by image digest, not tag (DEPLOY-C-016). A receipt binds to `(runbook, step, artifact digest, depends_on hash)`. A new digest invalidates every receipt.

## Steps every upgrade runbook contains

Step ids are `<env>:<name>`, and the prefix must match the step's `env:` label. The catalog is fixed. A runbook may add steps and may never remove one, move one, or change its kind. `melt runbook validate` enforces all of it, and the same list lives in `crates/melt-runbook/src/catalog.rs`.

| Step id | Kind | Runs on | What it proves | Blueprint |
|---|---|---|---|---|
| `ci:code-readiness` | check | ci | a release candidate tag points at HEAD, quality gate and all suites are green on that digest | DEPLOY-C-013, PROCESS-P-009 |
| `ci:image-provenance` | check | ci | the digest is signed and the admission policy accepts it, no shell in the image, no build tools | DEPLOY-P-018, WORKER-C-001, ENV-C-014 |
| `ci:migration-review` | check | ci | every pending migration has all five compatibility boxes checked, is expand-only for this release, and was read in full | DATA-C-036, DEPLOY-C-046, DEPLOY-P-010 |
| `ci:compat-fixtures` | receipt | ci | new code works against the old schema and old code works against the new schema, using recorded fixtures | DEPLOY-P-007, DEPLOY-C-029 |
| `ci:rehearse` | receipt | ci | the upgrade runs on a throwaway Postgres seeded from fixtures, migrations apply, postflight passes | TEST-P-001, ENV-P-005 |
| `stage:baseline` | receipt, 2h | stage | records what stage runs now: digests, schema version, health, row counts | DEPLOY-D-006 |
| `stage:backup-restore-proof` | receipt, 48h | stage | a labeled snapshot restores to a twin and passes checks | DEPLOY-P-017, DEPLOY-C-034, DATA-C-018 |
| `stage:preflight-live` | receipt, 2h | stage | this database is safe to migrate: no long locks, free disk, replica lag, no failed migrations, queue depth | DEPLOY-C-046, DEPLOY-C-032 |
| `stage:rehearse-twin` | receipt, 48h | stage | the digest migrates a restored copy of stage data and postflight passes | DATA-P-011, DEPLOY-P-008 |
| `stage:rehearse-rollback` | receipt, 48h | stage | rolling back to the prior digest works on the twin, with no down-migration | DEPLOY-C-045, DEPLOY-C-037 |
| `stage:report` | gate | stage | a human reviewed the rehearsal and filed the report | PROCESS-D-004 |
| `prod:baseline` | receipt, 2h | prod | same as stage, on prod | DEPLOY-D-006 |
| `prod:backup-snapshot` | check | prod | a fresh labeled snapshot exists and is verified | DEPLOY-P-017 |
| `prod:preflight-live` | receipt, 2h | prod | same probes as stage, on prod | DEPLOY-C-046 |
| `prod:authorize-cutover` | gate | prod, `role:cutover` | a human with the cutover scope approves this digest for prod. CI can never do this | DEPLOY-P-012, DEPLOY-P-021, DEPLOY-C-027 |
| `prod:execute-migrate` | run | prod, `role:cutover` | migration job, waits, aborts on failure | DEPLOY-D-009, DEPLOY-X-009 |
| `prod:execute-rollout` | run | prod, `role:cutover` | rollout in order: migrations, frontend, worker, static web. Each phase health-gated | DEPLOY-P-008, DEPLOY-C-033 |
| `prod:verify-postflight` | check | prod | liveness, readiness, deep health, smoke suite, one trace end to end | DEPLOY-P-015, DEPLOY-C-033 |
| `prod:rollback-eager` | run, `if: failure()` | prod, `role:cutover` | on any health failure after cutover, restore the prior digest at once, then park in `blocked` | DEPLOY-P-016, DEPLOY-X-007 |
| `prod:report` | gate | prod | a human files the rollout report | PROCESS-D-004 |

Ordering the validator enforces: inside each environment the `after` edges in the catalog (for example a migration cannot run before a human authorizes it, and the stage report needs the rollback rehearsal). Across environments, every step of `stage` must come after every `ci` step, and every step of `prod` after every `stage` step, including steps an author adds.

Every step writes an audit record (timestamp, operator, tag, environment, phase, outcome, duration, digest) to `deployments.jsonl` and `episodes` (DEPLOY-D-006, DEPLOY-C-035).

## File format

A runbook is a workctl flow. This fragment illustrates the file format; generate a complete valid flow with `melt runbook emit <name>`:

```yaml
name: app-upgrade-v1.4.x-to-v1.5.x
steps:
  - id: ci:code-readiness
    runs-on: [env:ci]
    run: ["melt runbook step ci:code-readiness"]
    env:
      MELT_STEP_KIND: check
      MELT_CMD: melt check release-candidate-tag
  - id: stage:backup-restore-proof
    runs-on: [env:stage]
    needs: [ci:code-readiness]
    run: ["melt runbook step stage:backup-restore-proof"]
    timeout_minutes: 30
    env:
      MELT_STEP_KIND: receipt
      MELT_CMD: "melt restore-proof"
      MELT_DEPENDS_ON: "repo:crates/db/** repo:crates/melt-cli/src/restore.rs"
      MELT_TTL_HOURS: "48"
      MELT_ARTIFACTS: "/var/lib/melt/backups/preupgrade.dump.enc"
  - id: prod:authorize-cutover
    runs-on: [env:prod, role:cutover]
    needs: [stage:report]
    run: ["melt runbook gate prod:authorize-cutover"]
    secrets: [cutover-token]
    capabilities: [cutover]
```

Fields used: `id`, `run`, `needs`, `runs-on`, `env`, `timeout_minutes`, `capabilities`, `secrets`, `if`. Nothing else. `if` is used once, as `failure()` on `prod:rollback-eager`, which is the form workctl's own flows use. `prompt` is empty on every step. The metadata melt needs rides in `env`:

| Env key | Meaning |
|---|---|
| `MELT_STEP_KIND` | `check`, `receipt`, `run`, or `gate` |
| `MELT_CMD` | the real command, run by `melt runbook step` when the kind needs it |
| `MELT_DEPENDS_ON` | space-separated `repo:glob` list that invalidates a receipt |
| `MELT_TTL_HOURS` | receipt lifetime |
| `MELT_ARTIFACTS` | files that must still exist for a receipt to count |
| `MELT_RETRY` | attempts for a `check` step |

`runs-on` carries the environment and the role. The prod role label is `role:cutover`, never a host name. Step names in `id` follow the fixed catalog, and lane and section text live in the prose docs, tied to ids by the drift test.

### What `melt runbook validate` refuses

It reads the same file workctl reads, with melt's own restricted YAML parser.

- any key outside the list above, so the file stays valid workctl input
- a step with no `env:` label in `runs-on`, or with two
- a `role:cutover` step without a `secrets` entry and a `capabilities: [cutover]` grant
- a `runs-on` label that names a host
- `MELT_STEP_KIND: receipt` without `MELT_DEPENDS_ON` and `MELT_TTL_HOURS`
- `MELT_RETRY` on anything but a `check`
- a step with `env:prod` that does not come after every `env:stage` step in the file, and a step with `env:stage` that does not come after every `env:ci` step, including steps an author added
- a missing catalog step
- a secret value inline in `env`
- a cycle in `needs`

The refusals are what make the promotion chain a rule and not a habit.

## The step commands

workctl calls these. Each is a `melt` subcommand and exits 0 for success and non-zero otherwise.

`melt runbook step <id>` reads its own `MELT_*` env and does this:

1. `check`: run `MELT_CMD` every time. Retry up to `MELT_RETRY`. Passing is the step's success. No receipt.
2. `receipt`: look for a receipt bound to `(runbook, step, artifact digest, depends_on hash)`. If it is valid (within TTL, artifacts present), skip with exit 0. Otherwise run `MELT_CMD` and write the receipt on success.
3. `run`: run `MELT_CMD`. On failure in any `env:prod` step after `prod:execute-migrate`, first run the eager rollback, then exit non-zero.
4. Before any of the above on an `env:stage` or `env:prod` step, check the promotion rule at run time: every step of the earlier environment must hold a valid receipt for this digest. This repeats the parse-time check, because workctl does not know about it.
5. Append events for every outcome: `exec:start`, `step:start`, `step:end`, `gate`, `exec:end`. The same vocabulary anomaly and Control Tower read. Append the audit record to `deployments.jsonl` and `episodes`.

`melt runbook gate <id>` is the operator gate. It exits with code 75 (parked) until an attestation for this digest exists, then exits 0. workctl stops the flow at that step, so nothing downstream runs. Once the attestation is recorded, re-running the flow resumes, because earlier receipts make earlier steps instant.

A flow run is resumable and idempotent. Re-running with the same digest picks up where it stopped.

## Rollback

`prod:rollback-eager` is two things. Every `env:prod` step after `prod:execute-migrate` runs the rollback itself on failure (step command, point 3). The flow also contains a `prod:rollback-eager` step with `if:` set to the failure of `prod:verify-postflight`, as a second net. Rollback restores the prior digest, never runs a down-migration, then parks the flow in a blocked state (DEPLOY-P-016, DEPLOY-C-045).

## Attestation

`melt runbook attest <file> <step-id> --detail "..."` records a human decision for an `actor: operator` step. The record carries the operator's identity from `melt-auth`, the digest, and a timestamp, and is written through the audit-first path. `prod:authorize-cutover` requires the `cutover` scope. An agent token can never attest it (AUTH-P-003, DEPLOY-P-012). Attestation of a step expires with the digest it named.

## Commands

| Command | Does |
|---|---|
| `melt runbook validate <file>` | parse and apply every refusal |
| `melt runbook preview <file> --from X --to Y` | render the plan and mark which steps have valid receipts |
| `melt runbook step <id>` | what a workctl step calls: check, receipt, or run semantics |
| `melt runbook gate <id>` | what a workctl gate step calls: parked until attested |
| `melt runbook attest <file> <step> --detail "..."` | record an operator decision |
| `melt runbook status` | list runs, parked gates, and receipt expiry |
| `melt runbook emit` | record a hand-followed runbook into the same event log |
| `melt new-upgrade <from> <to>` | copy the exemplar and re-derive `depends_on` |

The environment is not a flag. It is the node label workctl matches, so `env:prod` steps only run on prod nodes.

## Where it runs

- **CI** registers a ci node with label `env:ci`. On every release candidate it starts the flow with `workctl`. The three ci receipts are a required check in the ruleset (`bypass_actors: []`).
- **Stage and prod** have their own workctl nodes with `env:stage` and `env:prod,role:cutover`. flowd on each node confines each step and writes its audit line.
- An orchestrating agent may run any step except an operator gate. Prod credentials are minted per operation with a short TTL and minimal scope (DEPLOY-P-020). A static kubeconfig is refused.

## Keeping docs and YAML in sync

`docs/runbooks/*.md` name each step in a fenced block tagged `step`. A test in `melt-test` fails on any step a doc names that no file has, and on any file step no doc names. `melt check` runs it.

## What melt generates

`melt new` writes `runbooks/{initialization,deployment}.yaml`, `runbooks/upgrades/README.md`, and the exemplar `runbooks/upgrades/v0.0.x-to-v0.1.x.yaml` with the fixed catalog. It also writes `docs/runbooks/upgrade.md` with the step blocks and the doc-drift test.

## Out of scope

- Cluster provisioning and host bootstrap (DEPLOY-P-013, DEPLOY-P-019). That is `melt deploy init` and belongs to M9.
- Choosing a single orchestrator for containers. `melt-runtime` and the manifest emitter cover it.
- Any change to ctl. This design needs none, so nothing is sent to it.
- Runtime detection of API and DB version skew. The compatibility rules and fixtures cover it for now.

## Implementation status

`crates/melt-runbook` has the model, the fixed catalog, `validate`, and the exemplar. It uses `serde` and `serde-saphyr` (the YAML parser workctl uses), so the file is parsed by a reviewed library and unknown fields are refused by `deny_unknown_fields`. The `melt runbook step` and `gate` commands, receipts, attestations, and the event log are not built yet.
