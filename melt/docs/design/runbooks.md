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

## Environments and the promotion chain

Four environments, in order: **dev**, **ci**, **stage**, **prod**. Each has its own preflight set and its own receipts. In workctl each environment is a set of nodes carrying a label (`env:dev`, `env:ci`, `env:stage`, `env:prod`). A step's `runs-on` picks the environment.

| Env | Where it runs | Purpose | Blocks the next env until |
|---|---|---|---|
| `dev` | one developer or dev host, often a rootless single-host `melt deploy` | run the app where people build it | every dev step in the same runbook has passed for this digest |
| `ci` | the CI runner, in `melt-runtime` containers | prove the artifact is correct in isolation | every ci preflight has a receipt for this artifact digest |
| `stage` | the stage cluster, a twin of prod | prove the artifact upgrades a copy of real state | every stage preflight has a receipt, and the rehearsal report is attested |
| `prod` | a runner node for the production host, role `cutover`. It reaches the host only over ssh | perform the upgrade | not applicable. Its own steps end with postflight and a report |

The `env:` label names the environment a step targets, not the machine the runbook runs on. See "Runbooks run remotely" below.

`dev` comes before `ci` in promotion order. An upgrade has no required dev step. A step an author adds to an upgrade with `env:dev` must come before every ci step, by the same rule that puts ci before stage. The kinds below that run in one environment use `dev` most.

### What a target host holds

Two rules hold for the target host of every environment: dev, ci, stage, and prod. A target host is any host a step reaches with `MELT_TARGET: host`. The development host where people build (ENV-P-003) is not a target host. The rules bind a host that a runbook deploys to.

- **The host holds no source code** (ENV-P-007). It has no repository clone and no checkout. It has no deploy key and no access to the source host. The build happens off the host (DEPLOY-P-005).
- **The host's configuration is immutable** (ENV-P-008). Every file a deploy reads is a release artifact built off the host: the deploy spec, the policies, the service units, the seed, and the fixtures. The control host copies each file to the host by a scripted step. A step on the host checks its digest before use, and a mismatch fails the step. Nobody edits a file in place on the host. A change is a new release with new digests. DEPLOY-C-047 verifies that the digests on the host equal the released ones.

A host step runs only artifacts an earlier step copied there by digest. It never reads a moving checkout, a branch, or a mutable path. `melt runbook validate` refuses a host step whose `MELT_CMD` runs `git clone`, `git fetch`, `git pull`, or `git checkout`. It reads `MELT_CMD` only. A host script that clones inside itself is out of its reach and is covered by this rule.

The artifact is named by image digest, not tag (DEPLOY-C-016). A receipt binds to `(runbook, step, artifact digest, depends_on hash)`. A new digest invalidates every receipt.

## Runbook kinds

Seven kinds. The three the pattern source names, `initialization`, `deployment`, and `upgrade`, plus `rebuild`, `backup-restore`, `recovery`, and `operation`. Each kind has a fixed catalog of required steps. A runbook may add steps to its kind's catalog. It may never remove one, move it to another environment, or change its kind. `melt runbook validate` enforces it, and the catalogs live in `crates/melt-runbook/src/catalog.rs` (`CATALOG` for an upgrade, and the tables `kind_steps` returns for the rest).

**How a file declares its kind** (decided 4 November 2026). A runbook stays a workctl flow with no extra keys, so the kind cannot be a new field. The `name` declares it: the name is the kind, or the kind followed by a dash and more (`deployment`, `deployment-dev-host`, `backup-restore-nightly`). Any other name is an `upgrade`, the one shape every runbook had before kinds existed, so existing upgrade runbooks keep validating. This matches the file layout `melt new` targets, `runbooks/<kind>.yaml`.

**Only an upgrade or an operation may touch production** (decided 4 November 2026, amended 5 November 2026). The other six kinds run in one environment. Every step of such a runbook carries the same `env:` label, and its required step ids are `<env>:<name>` in that environment. `initialization`, `deployment`, `rebuild`, `backup-restore`, and `recovery` run on `dev`, `ci`, or `stage`, and a step with `env:prod` in one of them is refused. An `operation` may also target `prod`. This takes the place of the pattern source's `allow_production` flag, which would be a key workctl does not know: the kind is the permission.

The 4 November rule said only an upgrade may touch production. The owner's 5 November decision (next paragraph) reconciles with it this way. "Touch production" means a step targets the prod environment. No runbook runs on a production host. An upgrade stays the only kind that changes what runs in prod: a new digest, a migration, a rollout. An `operation` is a routine operator action on one environment, such as adding, disabling, or enabling an app user with the app's own admin command. It may target prod because a person approves it at its gate first, and every prod step of it that reaches the host comes after that gate.

**Runbooks run remotely** (owner decision, 5 November 2026: "runbooks shouldn't execute in production. They execute remotely, and can ssh commands on the host machine."). Read with the rules above, it means three things:

- The `env:` label names the target environment. A step with `env:prod` targets the production host. It does not run there.
- The runbook process always runs remotely: on a workctl runner node that carries the environment's label, never on the target host. `melt runbook step`, `gate`, and `attest` run on that node.
- A step reaches the host only over ssh. A step with `MELT_TARGET: host` runs its `MELT_CMD` on the target host through `ssh`. The node's own configuration names the host and the identity: `MELT_RUNBOOK_SSH_HOST` (`host` or `user@host`) and `MELT_RUNBOOK_SSH_IDENTITY` (an absolute path to the private key) are required, and `MELT_RUNBOOK_SSH_PORT` and `MELT_RUNBOOK_SSH_KNOWN_HOSTS` (strict host key checking against that file) are optional. A runbook never names a host or a key: validate refuses those keys in a step's `env`, and refuses a `MELT_CMD` that calls `ssh`, `scp`, or `sftp` itself. Without `MELT_TARGET`, or with `MELT_TARGET: runner`, a step runs its command on the runner.

An upgrade is the ci, stage, prod chain in "Steps every upgrade runbook contains" below. The other kinds, with the steps validate requires, in the order it requires them:

| Kind | Does | Required steps, in order |
|---|---|---|
| `initialization` | bring a new host up | `host-readiness` (check: runtime, rootless user, disk, ports), `init-secrets` (receipt: `melt init-host` derives the database passwords and the KMS key), `seed-database` (receipt: the master seed is applied), `verify-health` (check) |
| `deployment` | put one digest on an initialized host | `image-provenance` (check: the digest is signed and accepted), `preflight` (check: host up, database reachable, no failed migrations), `deploy` (run: `melt deploy`, migrations then rollout), `verify-postflight` (check: liveness, readiness, smoke) |
| `rebuild` | recreate the services from the deploy spec, keeping the data | `baseline` (receipt, 2h), `backup-snapshot` (check: a fresh labeled snapshot exists), `teardown` (run: stop and remove the services, never the data), `deploy` (run), `verify-postflight` (check) |
| `backup-restore` | restore a labeled snapshot over the data | `baseline` (receipt, 2h), `backup-snapshot` (check: the data about to be overwritten is itself saved), `authorize-restore` (gate: a person approves overwriting), `restore` (run: `melt deploy restore <spec.yaml> <label>`, which restores every database the label covers), `verify-postflight` (check) |
| `recovery` | bring a broken environment back to its last known-good digest and data | `baseline` (receipt, 2h: what is there now, even when broken), `authorize-recovery` (gate), `restore-known-good` (run: redeploy the last digest with a valid record, and restore the newest verified snapshot if data is lost), `verify-postflight` (check), `report` (gate: a person files the incident report, PROCESS-D-004) |
| `operation` | a routine operator action on one environment, prod included, such as adding, disabling, or enabling an app user | `authorize-operation` (gate: a person approves the action), then the app's own run steps, then `verify-operation` (check) |

An operation's run steps are the app's own, named by the app. Validate requires at least one. Each must come after `authorize-operation`, and `verify-operation` must come after every one. On `prod` every step that reaches the host (`MELT_TARGET: host`) must come after `authorize-operation` too, so no step touches a production host before a person approves. On `prod` the gate runs on `role:cutover`, so attesting it needs the cutover scope, and every run step runs on `role:cutover`, the same as every production run step. The exemplar has one run step, `<env>:operate`, with `MELT_TARGET: host`.

Each approval runs its run steps. A person approves an operation each time, so an operation does not resume by record the way the other kinds do. Every attestation of `authorize-operation` carries a fresh random approval id, and the completion record of an operation's run or check step carries the id it ran under. A completion counts only under the approval in force at the gate. A rerun under the same approval is a resume and skips the run steps that finished. A later approval runs every run step again, even when the same runbook ran the same action before. So disabling, enabling, and disabling one user again under three approvals leaves the user disabled. An upgrade and the other kinds keep their resume by record unchanged.

An operation has no per-run variables. `MELT_CMD` is split into words and run with no shell (WORKER-X-006), so nothing fills in an argument at run time. Before each run the operator writes the action's arguments into the runbook itself, such as the user in `app-admin user disable alice`, and a person approves that text at the gate.

**A deployment on `dev` brings a native app up through `melt dev`** (feature `melt-new-deployment-runbook`). `melt new` writes it as `runbooks/deployment-dev.yaml` (`crate::runbook::emit_deployment_dev` in `melt-cli`). It has the catalog's four steps on `env:dev`, each run from the app root. A dev run makes a private fastenv server with no database, so the four commands are (`<host dir>` is in `docs/design/new.md`, "The host dir"):

| Step | `MELT_CMD` |
|---|---|
| `dev:image-provenance` | `melt image verify <host dir>/dev/layouts/server` |
| `dev:preflight` | `melt dev check deploy/dev.yaml --relay deploy/dev.relay.json` |
| `dev:deploy` | `melt dev up deploy/dev.yaml --root <host dir>/dev/run --relay deploy/dev.relay.json` |
| `dev:verify-postflight` | `melt dev status <host dir>/dev/run` |

The dev form of `image-provenance` is `melt image verify <layout-dir>`. A dev build is not signed, so the check is that the digest of the layout's manifest is `TARGET_DIGEST`, which the engine sets from `MELT_DIGEST`. `melt image verify` reads only the layout. By plan owner decision, 30 November 2026, the next steps hold the spec to the same digest: with `TARGET_DIGEST` set, `melt dev check` refuses a spec no service of which pins it, and `melt dev status` exits 1 for a run whose rendered spec pins it in no service. So `dev:preflight` fails when `deploy/dev.yaml` pins another digest, and `dev:verify-postflight` fails when the running spec does. Any service of the spec satisfies this digest rule, a scaled one too, while `melt dev status` asks about the readiness of unscaled services only.

`MELT_STATE_DIR` is `<host dir>/dev/runbook-state`, outside the run root, so `melt dev stop` removes no record. A bring-up that fails by itself leaves no run root, because `melt dev up` tears down, and a rerun runs the two checks again and then the deploy. A `dev:deploy` refused because the root holds an earlier run leaves that run. A passed `dev:deploy` is a `run` step with a record, so it does not run again for the same digest, even after a stop. `dev:verify-postflight` is a check, which runs every time, and passes only while a ready run holds that digest.

The step choices follow the upgrade catalog where they overlap: the same `baseline`, `backup-snapshot`, `image-provenance`, and `verify-postflight` probes, and the same 2-hour baseline life. A kind that overwrites data, `backup-restore` and `recovery`, waits for a person at a gate before it does. `melt runbook emit <name>` prints the exemplar of the kind its name declares. A kind other than an upgrade comes out on `env:dev`.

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

`melt deploy` takes the labeled snapshot that `prod:backup-snapshot` and `stage:backup-restore-proof` name when its spec has a `snapshot` section, and `melt deploy restore <spec.yaml> <label>` restores it (`docs/design/deploy.md`, "Snapshot before a migration"). A snapshot whose spec names `snapshot: databases:` covers every database it lists under one label, and its restore replaces all of them. No step of the catalog reads that snapshot yet: the checks still take their evidence from the runbook's own records.

Ordering the validator enforces: inside each environment the `after` edges in the catalog (for example a migration cannot run before a human authorizes it, and the stage report needs the rollback rehearsal). Across environments, every step of `stage` must come after every `ci` step, and every step of `prod` after every `stage` step, including steps an author adds.

Every step writes an audit record (timestamp, operator, tag, environment, phase, outcome, duration, digest) to the `runbook_events` table and to `episodes` (DEPLOY-D-006, DEPLOY-C-035). "Where runbook state lives" below says how.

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
| `MELT_TARGET` | `host` runs `MELT_CMD` on the target host over ssh. `runner`, the default, runs it on the runner node. A gate has none |

`runs-on` carries the environment and the role. The prod role label is `role:cutover`, never a host name. Step names in `id` follow the fixed catalog, and lane and section text live in the prose docs, tied to ids by the drift test.

### What `melt runbook validate` refuses

It reads the same file workctl reads, with melt's own restricted YAML parser.

- any key outside the list above, so the file stays valid workctl input
- a missing step of the catalog of the runbook's kind, a catalog step in the wrong environment, of the wrong kind, or out of order
- a step with `env:prod` in any kind but an upgrade or an operation, and a kind other than an upgrade whose steps name two environments
- a step with no `env:` label in `runs-on`, or with two
- a `role:cutover` step without a `secrets` entry and a `capabilities: [cutover]` grant
- a `runs-on` label that names a host
- `MELT_STEP_KIND: receipt` without `MELT_DEPENDS_ON` and `MELT_TTL_HOURS`
- `MELT_RETRY` on anything but a `check`
- `MELT_TARGET` other than `runner` or `host`, `MELT_TARGET` on a gate, and a `MELT_CMD` that calls `ssh`, `scp`, or `sftp` itself
- a step with `MELT_TARGET: host` whose `MELT_CMD` runs `git clone`, `git fetch`, `git pull`, or `git checkout`, naming the step
- an operation with no run step, a run step before `authorize-operation`, a `verify-operation` that does not come after every run step, and on `prod` a host step before `authorize-operation`
- a step with `env:prod` that does not come after every `env:stage` step in the file, a step with `env:stage` that does not come after every `env:ci` step, and a step with `env:ci` that does not come after every `env:dev` step, including steps an author added
- a secret value inline in `env`
- a cycle in `needs`

The refusals are what make the promotion chain a rule and not a habit.

## The step commands

workctl calls these. Each is a `melt` subcommand and exits 0 for success and non-zero otherwise.

`melt runbook step <id>` reads its own `MELT_*` env and does this:

1. `check`: run `MELT_CMD` every time. Retry up to `MELT_RETRY`. Passing is the step's success. No receipt.
2. `receipt`: look for a receipt bound to `(runbook, step, artifact digest, depends_on hash)`. If it is valid (within TTL, artifacts present), skip with exit 0. Otherwise run `MELT_CMD` and write the receipt on success.
3. `run`: run `MELT_CMD`. On failure in any `env:prod` step after `prod:execute-migrate`, first run the eager rollback, then exit non-zero.
Where `MELT_TARGET: host`, "run `MELT_CMD`" means run it on the target host over ssh, as "Runbooks run remotely" says. `ssh` runs with `BatchMode=yes` and only the configured identity. The remote command is the step's words, each quoted for the remote shell, after `env` with the step's variables and `TARGET_DIGEST`. A declared secret must still be present on the runner. It is not sent to the host, because ssh would put it on a command line. A host step on a node without the ssh configuration fails before anything runs.

4. Before any of the above on an `env:stage` or `env:prod` step, check the promotion rule at run time: every step of the earlier environment must hold a valid receipt for this digest. This repeats the parse-time check, because workctl does not know about it.
5. Append events for every outcome: `exec:start`, `step:start`, `step:end`, `gate`, `exec:end`. The same vocabulary anomaly and Control Tower read. Append the audit record to `runbook_events` and `episodes`.

`melt runbook gate <id>` is the operator gate. It exits with code 75 (parked) until an attestation for this digest exists, then exits 0. workctl stops the flow at that step, so nothing downstream runs. Once the attestation is recorded, re-running the flow resumes, because earlier receipts make earlier steps instant.

A flow run is resumable and idempotent. Re-running with the same digest picks up where it stopped. An operation resumes this way only under the approval it ran under, as "Runbook kinds" says.

## Where runbook state lives

State lives in the brain. The buy-versus-build procedure decides it at step 1 (`docs/engineering-strategy.md` section 3). Receipts, attestations, and events go to Postgres through `melt-pg`, in one database that every node of the runbook reaches.

- `runbook_records` holds receipts and attestations. There is one row per kind, runbook, digest, and step. The `sealed` column is the record sealed with the KMS, bound to that key. It is the only column the engine trusts. A row that is edited or moved to another key does not open, and the step is refused. The other columns copy the record so a person can query it.
- `runbook_events` holds every event exactly as the engine wrote it. It is the audit record. It replaces `deployments.jsonl`.
- `episodes.logs` gets the same events through `melt-telemetry`, so they join app spans and logs in one query. Each row's attributes are the event. Its body reads like `runbook step:end ci:rehearse passed`. Failures and refusals are `ERROR`, and a rollback start is `WARN`. Every event of one upgrade shares one trace id, made from a hash of the runbook name and the digest. So every node of ci, stage, and prod writes into one trace. These rows are scrubbed telemetry and age out with retention. `runbook_events` keeps the exact record.

The two runbook tables are framework tables in Melt's master seed (`melt_data::schema::APP_DDL`). Every melt app upgrades through a runbook, so every seeded database has them. There is no numbered migration. The `episodes` schema comes from `melt_telemetry::store::apply`. The runbook command never creates a table. It refuses a database that lacks any of the three and says to run the seed.

The engine writes each event to `runbook_events` first and then to `episodes`. If either write of a start event fails, the step does not start. The two writes are separate transactions. So a refused start can leave its start event in `runbook_events` alone, followed by the refusal.

`melt runbook` uses Postgres when `MELT_RUNBOOK_DB_HOST` is set. Then `MELT_RUNBOOK_DB_PORT`, `MELT_RUNBOOK_DB_USER`, `MELT_RUNBOOK_DB_PASSWORD`, and `MELT_RUNBOOK_DB_NAME` must be set too. Setting any of them without the rest is an error, never a fall back to files. A database on another host needs `MELT_RUNBOOK_DB_CA`, the certificate authority to verify it with TLS. Every node of one runbook points at the same database, because a stage node reads the receipts a ci node wrote. The role needs read and write on the two runbook tables and the `episodes` grants.

Without a database, the file store keeps working for offline use. `MELT_STATE_DIR` names a directory every node can reach. Records go to `records/` sealed the same way, and events go to `events.jsonl`. Each event is one whole line there, written under an exclusive lock on the file, so parallel steps and processes never mix lines. Nothing goes to `episodes`.

## Rollback

`prod:rollback-eager` is two things. Every `env:prod` step after `prod:execute-migrate` runs the rollback itself on failure (step command, point 3). The flow also contains a `prod:rollback-eager` step with `if:` set to the failure of `prod:verify-postflight`, as a second net. Rollback restores the prior digest, never runs a down-migration, then parks the flow in a blocked state (DEPLOY-P-016, DEPLOY-C-045).

## Attestation

`melt runbook attest <step-id> --note "..." --proof <proof>` records a human decision for a gate step. It takes the proof from `--proof` or `MELT_OPERATOR_PROOF`. The record carries the approver name signed into that proof, the digest, and a timestamp, and is written through the audit-first path. The proof is bound to one runbook, digest, step, and environment, and each approval id works once. `prod:authorize-cutover` requires the `cutover` scope. A proof that `melt runbook proof` makes has no scope, so it never passes that gate. Attestation of a step expires with the digest it named.

`MELT_RUNBOOK_DEFEAT_INSECURE_AUTH=1` skips the proof. It is test only, for the tests that show what the proof guards against. A release build refuses it by name: `attest` exits 3 in every environment, even with a valid proof. `prod` always refuses it, in a test build too. A refusal records no attestation and logs one `refused` event.

### Making a proof: `melt runbook proof <step-id> --as <name>`

The command reads the same settings as `attest`, `MELT_KEYFILE` included. It writes the target to standard error: runbook name, digest, step id, environment, approver name, and expiry. The person then types the step id. On a match it writes one proof line to standard output and nothing else there. The proof is a user-kind token with no scopes, bound to that target, with a fresh approval id, valid for at most 10 minutes.

It refuses, writes nothing to standard output, and exits non-zero when any of these holds: standard input is not a terminal, the typed text differs from the step id, the step is not a gate of the runbook, `MELT_ENV` is `prod`, the gate's environment is `prod` or differs from `MELT_ENV`, the gate runs on `role:cutover`, or `--as` is missing, blank, has a control character, or is longer than 256 bytes (the limit `melt-auth` puts on a subject).

What this proves, and what it does not:

- The authority is possession of the runner's key file, which already derives the signing key that `attest` verifies with. The key file is the authority.
- The name given by `--as` is declared. The name is not verified.
- The terminal check and the typed step id guard against accidents. They prove no identity, and a process that allocates a pseudo-terminal passes the check. Anyone who can read the key file and drive a terminal, an agent included, can make a user-kind proof. So "the operator's identity" is whatever name that person declared, and "an agent token can never attest" holds for tokens an agent is issued, not for an agent that holds the key file.
- `prod` is refused. No proof for the `prod` environment is made, and none carries the `cutover` or `passkey:enroll` scope. Production needs another issuer, a passkey or web flow for approvals, and this command does not build one (AUTH-P-003, DEPLOY-P-012 stay the production rule).

## Commands

| Command | Does |
|---|---|
| `melt runbook validate <file>` | parse and apply every refusal |
| `melt runbook emit <name>` | print a complete valid exemplar runbook for `<name>`, of the kind its name declares, to start from |
| `melt runbook todo <step-id>` | what an unedited placeholder step runs: it says to set `MELT_CMD`, and exits 1 |
| `melt runbook step <id>` | what a workctl step calls: check, receipt, or run semantics |
| `melt runbook gate <id>` | what a workctl gate step calls: parked until attested |
| `melt runbook proof <id> --as <name>` | after the typed step id on a terminal, print the signed proof `attest` needs for one non-prod gate; `prod` is refused |
| `melt runbook attest <id> --note "..." [--proof <proof>]` | record an operator decision |
| `melt runbook status` | one line per step: passed, attested, expired, or waiting |
| `melt new-upgrade <name>` | write `runbooks/<name>.yaml` from the exemplar |

Not built: `melt runbook preview`, a command that records a hand-followed runbook into the event log, dotted command names, and `melt new` writing a runbook file for each kind.

## Implementation status

`crates/melt-runbook` has the model, the fixed catalog (with the design's receipt lifetimes, 2 or 48 hours), `validate`, the exemplar, the sealed record stores, and the engine behind `melt runbook step`, `gate`, and `attest`. The stores sit behind one trait: `pg::PgStore` in Postgres and `store::FileStore` in a directory. `pg::PgEventSink` and `pg::EpisodesSink` write events to `runbook_events` and `episodes`, and `engine::Tee` writes to both. `melt runbook status` and `validate` are in `melt-cli`. The engine writes an event for every start, end, refusal, rollback, and attestation, each with the operator and an outcome. A step's declared `secrets` reach its command as environment variables named in upper case with dashes as underscores. It uses `serde` and `serde-saphyr` (the YAML parser workctl uses), so the file is parsed by a reviewed library and unknown fields are refused by `deny_unknown_fields`.

Built: the `dev` environment, ordered before `ci`, and the seven runbook kinds of "Runbook kinds", each with the required steps `validate` checks. The kind replaces `allow_production`: only an upgrade or an operation may have a prod step. `melt runbook emit` prints any kind's exemplar. A step with `MELT_TARGET: host` runs over ssh with the host and identity from the node's configuration (`engine::SshTarget`). `crates/melt-runbook/tests/operation.rs` checks the operation rules and runs a host step against an `ssh` stub on `PATH`, never a real host. It also runs disable, enable, and disable under three approvals and a resume after a failed step under one. `tests/engine.rs` checks that an upgrade still resumes by record after a new cutover approval.

Not built, though the pattern source above describes it: the doc-drift test. `melt runbook preview` and the hand-followed recorder are not built either. `melt new` writes `runbooks/upgrade.yaml` and `runbooks/deployment-dev.yaml` ("Runbook kinds"), not one file per kind. `melt-cli` `tests/new_app.rs` runs the four steps of the scaffolded `deployment-dev` runbook through `melt runbook step` with a `melt` stub on `PATH`. That test starts no server.
