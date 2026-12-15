# Operator runbook

This runbook is for the person who runs Platform on a host. It names deploy, rollback, backup, restore, secret rotation, recovery, upgrade, and a hung deploy lock. Each step has its exact command and the evidence that it worked.

No production host is chosen, and by owner decision of 15 November 2026 it is an optional, swappable choice. The host, its DNS name, and its certificate authority are named parameters (see "Parameters"). The runbook fits a development or staging host that runs `melt-runtime`. Its database steps are not for production ("Deploy", step 2). `platform/tests/hosted_host_target.rs` runs these steps on a host target that is not the runner's default loopback address.

Every command in a `sh` block exists in this repository today. `scripts/check-operator-runbook.py` resolves each one to a real binary and subcommand, and fails the fast gate when one does not. A step with no command yet says **Not built** and names the plan feature or the gap. The facts behind each step live in [architecture.md](architecture.md) ("Running Platform on a host", "Repository backup and restore") and in `melt/docs/design/deploy.md`. This file holds the procedure only.

## Parameters

Set these once for the host. Nothing below names a real host.

| Parameter           | Meaning                                                                                                   |
| ------------------- | --------------------------------------------------------------------------------------------------------- |
| `$HOST_NAME`        | The machine that runs `melt-runtime`. A development or staging host with the tier the spec asks for.      |
| `$DNS_NAME`         | The public name of the edge. It makes `PLATFORM_PUBLIC_ORIGIN=https://$DNS_NAME`, with no trailing slash. |
| `$CA_BUNDLE`        | The certificate authority that signed the edge's certificate. Clients trust it through `SF_CA_FILE`.      |
| `$TLS_CERT` / `$TLS_KEY` | The edge's chain and key, from that authority. They become `PLATFORM_TLS_CERT` and `PLATFORM_TLS_KEY`. |
| `$CA_DIR`           | A local authority: a directory with `ca.crt` and `ca.key`. Only for a private authority (see "TLS certificate"). |
| `$SPEC`             | The deploy spec, one YAML file (`melt/docs/design/deploy.md`, "The spec").                                 |
| `$RUNTIME_ROOT`     | `runtime.root` in the spec. The data volume is `$RUNTIME_ROOT/volumes/platform/data`.                      |
| `$BACKUP_DIR`       | An empty directory that receives one Platform backup.                                                     |
| `$BACKUP_KEY`       | The operator's backup key, a P-256 private key in PEM. It is kept outside the backup.                     |
| `$CCSD_SOCKET`      | The socket `ccsd` listens on.                                                                             |
| `$HOLDER_PID`       | The process that holds the deploy lock (see "Clear a hung deploy lock holder").                           |
| `$PATH_PG_ADMIN`    | The vault path of the Postgres administrator's password in CCSD.                                          |
| `$PG_ADDR`          | The Postgres server as `IP:PORT`: the `upstream` of the spec's `pg_rotation:` entry. The CCSD policy's `destinations` list holds the same text. |
| `$PG_DATABASE`      | The `database` of that entry.                                                                             |
| `$PG_ADMIN_ROLE`    | The `role` of that entry's `admin:` block.                                                                |
| `$ADMIN_ENDPOINT`   | The `endpoint` of that `admin:` block, a directory.                                                       |
| `$ADMIN_SOCKET`     | The `socket` of that `admin:` block, a number.                                                            |
| `$CCSD_PID`         | The process ID of `ccsd`.                                                                                 |
| `$KEEP_PID`         | The process ID of your `ccsd-ctl ... session keep` command for the Postgres administrator's broker.       |

## TLS certificate

The edge reads `$TLS_CERT` and `$TLS_KEY` once, when it starts (`listen.rs`). Both are written with mode 0600. The authority is a parameter. The built authority is a local one: a directory `$CA_DIR` that holds `ca.crt` and `ca.key`. An ACME directory URL is **Not built**: `--authority https://...` is refused by name, and the `Authority` trait in `platform/src/tls_cert.rs` is the seam for it. No plan feature covers an ACME client, so an operator of a public authority gets the files from that authority until one is built.

1. Make a local authority once, if you run a private one.

```sh
superfield-platform cert init-authority --dir $CA_DIR
```

Evidence: `authority created in <dir>`. `ca.key` is mode 0600.

2. Issue. The command makes the key, asks the authority to sign a request for `$DNS_NAME`, checks the answer names `$DNS_NAME`, then places the files. A failed run leaves the old files untouched.

```sh
superfield-platform cert issue --name $DNS_NAME --authority file:$CA_DIR --cert $TLS_CERT --key $TLS_KEY --ca-bundle $CA_BUNDLE
```

A host reached by address alone passes that address as `--name` (an IP address becomes an address entry of the certificate, and `platform/tests/stage3_acceptance.rs` does this). Evidence: the last line reads `issued <name>: not_after: <date>`. Check the expiry without Platform:

```sh
openssl x509 -noout -enddate -in $TLS_CERT
openssl verify -CAfile $CA_BUNDLE -verify_hostname $DNS_NAME $TLS_CERT
```

Evidence: the first prints `notAfter=<date>`. The second prints `OK`.

3. Renew. Run it from the host's own timer, daily. It renews only when fewer than `--within-days` (default 30) days remain, and prints `not due` and writes nothing otherwise. A renewal makes a new key. Then put the new files in the edge with `melt deploy $SPEC` (see "Secret rotation", step 2).

```sh
superfield-platform cert renew --name $DNS_NAME --authority file:$CA_DIR --cert $TLS_CERT --key $TLS_KEY --ca-bundle $CA_BUNDLE --within-days 30
```

Evidence: `renewed <name>: not_after: <date>`, and the date is later than before. The expiry check passes for the window, and it fails when the renewal was skipped:

```sh
superfield-platform cert check --cert $TLS_CERT --min-days 7
openssl x509 -noout -checkend 604800 -in $TLS_CERT
```

Evidence: both exit 0 when the certificate lives at least seven more days. `cert check` exits 1 and `openssl` exits 1 when it does not. `platform/tests/tls_cert.rs` proves issue, renew, the expiry check, and the skipped-renewal defeat against a local test authority.

**Limit:** the edge does not reload a certificate in place. A renewed file takes effect when the edge restarts, and `melt deploy` restarts it, which ends open connections. A client reconnects. A reload that keeps connections open is not built and no plan feature covers it. Not proven: a public ACME authority, and a renewal run by a timer on a real host.

## Deploy

1. Build the image on a development or control host, never on a staging or production host. It prints the layout path and the manifest digest. The spec pins that digest.

```sh
melt image build --binary <static-binary> --out <layout-dir>
```

Evidence: the command prints the layout path, the entrypoint, and a `sha256:` digest. The same inputs print the same digest.

Copy the layout directory to the host, and check the copy there against the digest the spec pins: set `TARGET_DIGEST` to that digest and run `melt image verify <layout-dir>`.

Evidence: exit 0, and a line `image verify: <layout-dir> is sha256:<digest>`. A copy that differs exits 1 and names both digests.

2. Prepare the host once, in the order of `melt/docs/design/deploy.md` ("Operator order for a new host"). The password of the database is imported into CCSD and never written to a file.

Start CCSD on the remote operator seal first, as step 1 of the app's `docs/deploy.md` says ("CCSD starts on the remote operator seal" in `melt/docs/design/deploy.md`). `ccsd-seal-service` holds CCSD's key on your control host. A supervised ssh remote forward puts its socket on the serving host. `ccsd` starts with `--seal-service`, `--seal-service-uid` and `--seal-service-key`. A host whose CCSD still keeps its key in its store moves with the guide's "Moving a host to the remote seal".

These steps are the one-account model: one Unix account runs CCSD, its brokers, `melt deploy` and the workloads. A workload that is taken over could ask CCSD for a database password, because CCSD tells callers apart only by Unix account. The owner has accepted that risk for development and staging. The shared account is CCSD's administrator, so a taken-over workload could change the policy, replace stored secrets, bind sessions and get any secret released to that account (read in code, not run). The shared account also owns CCSD's vault. Its key stays in the seal service on the control host, but while the forward is up a process of the shared account can ask that service to unseal (ccsd ADR 0022). The owner's acceptance of 3 December 2026 of the vault and its key file under one account now covers only `melt dev` and test fixtures. Since the owner decision of 15 December 2026 the one-account model is the default for every host: fastenv provides the main isolation between workloads, and separate Unix accounts are an opt-in (`melt/docs/decisions.md`; `melt/docs/design/deploy.md`, "Isolation between workloads", "The one-account model"). Platform's specs name no provider, so they run on the unprivileged tier, which does not keep a workload away from CCSD's socket.

```sh
ccsd-ctl vault import --path /melt/db/postgres --owner-uid <operator-uid> --tier 1 --provider melt-pg
ccsd-ctl policy apply <policy-file>
ccsd-ctl session keep <session-arguments> -- ccsd-pg-broker <broker-arguments>
melt init-host --out <dir> --ccsd-socket <path> --owner-uid <operator-uid> --admin-broker <db>=<endpoint>:<socket>
```

Run one `ccsd-ctl session keep` for each broker you start by hand, each in its own terminal or under your host's process supervisor, and leave it running. It binds the broker's session, runs the broker, and renews the session until you stop it or CCSD refuses, at the latest when its journal is full ("The CCSD journal is bounded"), so a job that connects minutes later still gets in (CCSD ADR 0035). "Redeploy after an upgrade", step 5, gives the whole command and where each value comes from. Every start of the command binds a new session, so stop a supervised one through its supervisor, and keep a denied one out as "Secret rotation", "A denied session", says.

Evidence: each `session keep` prints `renewed session` about 20 seconds after it starts. `melt init-host` exits 0 and writes `kms/master.keys` under its `--out` directory. No file under it holds a password. `ccsd/crates/core/tests/session_keep_process.rs` connects through such a broker 90 seconds after the bind.

3. Check the spec. The command changes nothing.

```sh
melt deploy plan $SPEC
```

Evidence: exit 0, and one line per workload, `<name>: <action> (<why>)`. Exit 2 prints one `refused:` line per refusal and nothing was touched.

4. Roll the release out. The edge gets its certificate from `PLATFORM_TLS_CERT` and `PLATFORM_TLS_KEY`, and its public origin from `PLATFORM_PUBLIC_ORIGIN`, set to the parameters above. The bootstrap token is a spec secret read through `PLATFORM_TOKEN_FILE`.

```sh
melt deploy $SPEC
melt deploy status $SPEC
```

Evidence: exit 0 and the line `release <label> is running`. The `status` line for `platform` reads `healthy` and names the pinned digest as current. `platform/tests/deploy.rs` proves this on a test host.

The seed, which runs as a job in step 4, makes `app_rw` a member of `platform_app`, the role it grants the `episodes` telemetry store to. Nothing else needs running for the collector to store telemetry. A customer app's `POST /v1/telemetry/v1/traces` with its ingest token answers 200, and its tenant reads the span back. `platform/tests/hosted_app_hosting.rs` shows this on the host target, and `platform/tests/seed.rs` shows the membership. A host whose database was seeded before this change needs one more run of the seed job.

## Rollback

A release whose health check fails is rolled back by `melt deploy` itself. It restores the last good release and exits 1. Nothing else needs running.

To go back to an earlier release on purpose, deploy the spec of that release. It names the earlier digest.

```sh
melt deploy $PREVIOUS_SPEC
melt deploy status $PREVIOUS_SPEC
```

Evidence: `status` names the earlier digest as current and the broken one as previous, and `healthy`. The repositories on the volume are unchanged (`platform/tests/deploy.rs`, steps 6 and 7).

Do not downgrade CCSD to a build from before its store format version (feature `ccsd-incident-block-followups`) on a store a newer build has opened: that build cannot read the version, and can only fail closed or apply weaker rules (CCSD ADR 0010, "Store format").

A rollback restores images and configuration. It never undoes what a new image did to the volume or to the database schema. After a failed migration, restore the snapshot label the run printed (see "Restore"), then deploy the release that matches that schema.

## Backup

Platform has two kinds of state: the database and the data volume. Back up both.

1. The database. The command takes a labeled snapshot, checks that it restores into a scratch database, and applies the retention.

```sh
melt deploy backup $SPEC
```

Evidence: exit 0, and a new line with `outcome: taken` in `$RUNTIME_ROOT/deploy/snapshots/backups.jsonl`. Exit 1 means the backup failed and was recorded. Exit 2 means it was refused before anything ran.

2. The data volume: the repositories, source snapshots, and artifacts. The manifest is signed with `$BACKUP_KEY`.

```sh
PLATFORM_DATA_DIR=$RUNTIME_ROOT/volumes/platform/data PLATFORM_BACKUP_KEY=$BACKUP_KEY superfield-platform backup $BACKUP_DIR
```

Evidence: the last line reads `backup complete: ...`, and `$BACKUP_DIR` holds `manifest.json` and `manifest.sig`. A directory with no manifest is not a backup. Check the signature without Platform:

```sh
openssl dgst -sha256 -verify <backup-public-key.pem> -signature $BACKUP_DIR/manifest.sig $BACKUP_DIR/manifest.json
```

Evidence: it prints `Verified OK`.

3. Schedule the data volume backup. Set these on the Platform API server: `PLATFORM_BACKUP_INTERVAL_SECS` (1 to 31536000, unset means off), `PLATFORM_BACKUP_DIR` (the directory that receives the backups), `PLATFORM_BACKUP_KEY` (the key of step 2, which the server reads) and `PLATFORM_BACKUP_KEEP` (1 to 1000, default 7). A missing or bad setting stops the server at startup. Each interval the server takes one signed backup into `$PLATFORM_BACKUP_DIR/backup-<epoch ms>`, built in a `.tmp-` directory and renamed only when it has a manifest. It then removes the complete backups past the newest `PLATFORM_BACKUP_KEEP`. Every run, taken or failed, appends one line to `$PLATFORM_BACKUP_DIR/backups.jsonl` and writes one audit row (`resource_type` `platform_backup`, action `backup.scheduled` or `backup.scheduled.failed`, the outcome in the detail) when the server has a database. A failed run leaves the kept backups alone and never stops the server. Restore any of them with the command in "Restore", step 2.

Evidence: `backups.jsonl` gains a line with `"outcome":"taken"`, and the directory holds `manifest.json` and `manifest.sig`. `platform/tests/scheduled_backup.rs` proves the sweep, the audit row, the retention, the restore of a swept backup (`restore complete: ...` and the pushed ref back), a failed run, and the defeat run (no interval, so no backup appears).

4. Schedule the database backup (`melt.db_backup`). Set these on the Platform API server, which needs `MELT_DB_*` too: `PLATFORM_DB_BACKUP_SCHEDULE` (`every <n>s` or `daily HH:MM`, UTC, unset means off), `PLATFORM_DB_BACKUP_API_ADDR` (the address the worker API binds, such as `127.0.0.1:7443`), `PLATFORM_DB_BACKUP_API_CERT`, `PLATFORM_DB_BACKUP_API_KEY` and `PLATFORM_DB_BACKUP_API_CA` (PEM files of the API's identity and the authority that signs the worker's), `PLATFORM_DB_BACKUP_WORKER_FINGERPRINT` (the SHA-256 of the backup worker's leaf certificate, 64 hex digits) and `PLATFORM_DB_BACKUP_OPERATOR` (the person the schedule row and every task it fires carry as `created_by`). Optional: `PLATFORM_DB_BACKUP_AGENT_TYPE` (default `melt_ops`), `PLATFORM_DB_BACKUP_TENANT` (`platform`), `PLATFORM_DB_BACKUP_WORKER_ID` (`backup-1`), `PLATFORM_DB_BACKUP_INCARNATION` (`inc-1`) and `PLATFORM_DB_BACKUP_SWEEP_SECS` (1 to 3600, default 30). A missing or bad setting stops the server at startup. At startup the server writes the `cron_schedules` row once, binds melt-queue's worker API server over mutual TLS with that one worker enrolled, and runs the schedule sweep on the wall clock. Each window the sweep fires enqueues one `melt.db_backup` task for the agent type and writes one audit row (`resource_type` `db_backup_schedule`, action `db_backup.scheduled`, the task id as `resource_id`, the window in the detail). Then run `melt deploy backup-worker $SPEC` as that worker, with `MELT_AGENT_TYPE`, `MELT_WORKER_ID`, `MELT_INCARNATION_ID` and the `MELT_WORKER_*` connection settings of `melt/docs/design/deploy.md` ("Scheduled backup") pointing at `PLATFORM_DB_BACKUP_API_ADDR`. The worker takes the backup and restores it into a scratch database to check it. Restore it with `melt deploy restore $SPEC <label>`.

Evidence: `platform/tests/db_backup_sweep.rs` runs the real Platform binary over real Postgres. It proves the schedule row, two fired tasks that carry the operator, one audit row per fired task, one schedule row after a restart, a claim of a fired task by the worker's agent type, the startup refusals, and the defeat run (no schedule setting, so no row, task or audit row appears). `platform/tests/db_backup_sweep_restores.rs` then runs the real `melt deploy backup-worker` process against Platform's worker API server: a task Platform's sweep fired is claimed and completes, the backup is labeled `kind: backup` and restored into a scratch database that is dropped again, a `taken` line lands in `backups.jsonl`, and `melt deploy restore $SPEC <label>` returns the application database to the backed-up rows (exit 0, rows and tables as they were). Its defeat runs: a worker whose certificate is not enrolled takes no backup and the tasks stay unclaimed, a dump that does not restore makes the task go `dead` with no label kept, and a backup damaged on disk is refused by `melt deploy restore` (exit 2) with the database untouched. Evidence tier: advisory.

**Not proven:** a run on a real host under a real timer or service manager, the sweep against a volume of production size, and a real native provider. That test serves the provider as the fixture (`melt_runtime::native_job_fixture`) and an operator thread runs each `pg_dump`, `pg_restore` and `psql` tool job as a plain process of the pinned Postgres image against a test cluster, so no container, fastenv server or host was involved. `melt deploy backup $SPEC` from a host timer still works.

5. Copy a backup off the host. The destination is a parameter. `dir:<path>` is built: a directory on another disk, or a mount of another host. The command copies the backup directory under its own name, reads every file back from the destination, and compares its SHA-256 with the source. Only then does it write the record `offhost.json`, last. A mismatch deletes what it copied and exits 1. A label that already has a copy is refused.

```sh
superfield-platform backup-copy $BACKUP_DIR dir:/mnt/offsite/backups
```

Evidence: the last line reads `off-host copy complete: ...`, and `/mnt/offsite/backups/<label>/offhost.json` lists every file with its SHA-256 and size. To copy each scheduled backup, set `PLATFORM_BACKUP_OFFHOST=dir:<path>` on the Platform API server with the settings of step 3. A bad destination stops the server at startup. Each run then copies the backup it just took, and every other complete backup in `PLATFORM_BACKUP_DIR` that has no complete copy at the destination (the record `offhost.json` is the test), newest first, at most 5 per run. A label with a complete copy is skipped and never overwritten. A backup that retention removed before its turn is not an error. A failed copy leaves the local backup kept, writes `"offhost":{"outcome":"failed",...}` in the `backups.jsonl` line, writes the audit row with action `backup.offhost.failed`, and the server logs `scheduled backup failed: ...`. The error names every label still uncopied. A later run retries them once the destination is reachable, and its `backups.jsonl` line and audit row list each retry under `offhost_retried` with the label and the outcome (`verified` or `failed`). A destination that stays down fails every run the same way and the local backups are kept. Retention at the destination is off unless `PLATFORM_BACKUP_OFFHOST_KEEP` is set (a whole number from 1 to 1000, checked at startup, and refused when `PLATFORM_BACKUP_OFFHOST` is not set). With it set, a run that verified a copy and had no failed copy removes the oldest complete copies past the newest N: it deletes the record `offhost.json` first, then the files. It never runs after a failed copy, never removes a copy verified in the same run, never counts or removes a directory with no record (a partial copy) or a name that is not `backup-<digits>`, and always leaves at least one copy. Only the newest N local backups are copied, so a copy that retention removed is not copied again. Each removal is listed under `offhost_pruned` in the `backups.jsonl` line and the audit row with outcome `removed` or `failed` and `"kind":"volume"`. A removal that fails is logged as `scheduled backup: off-host retention could not remove ...` and does not fail the backup. A copy whose record was deleted but whose file deletion failed leaves orphan files that no later run removes: delete that directory by hand. `platform/tests/offhost_backup.rs` proves the copy to a second directory, the fetch, and a restore whose refs match a restore of the local backup, and the defeat run (one corrupted byte in the copy: the fetch is refused and places nothing). Unit tests in `platform/src/offhost_copy.rs` and `platform/src/scheduled_backup.rs` prove an in-memory fixture remote, a copy damaged in transit, an unreachable remote, and the failed-copy record, the retry of a failed copy by a later run (fixture remote and `dir:` destination), the skip of a label that has a copy, the redo of a partial copy with no record, a backup pruned before its copy, and the bound on tries per run, and the destination retention (newest N kept and each fetches, partial copies and foreign directories untouched, no removal after a failed copy, a removal failure not failing the backup, a bad keep count stopping startup) for the `dir:` destination and the fixture remote. The audit row carries the same detail as the line, but no test reads the retry back from a real audit log.

**Not built:** an object store or remote host destination. A spec such as `s3://...` is refused by name, and an adapter is one more implementation of the `Destination` trait in `platform/src/offhost_copy.rs`. No plan feature covers one. Not proven: a copy to a real second host. Destination retention covers both kinds of copy: the volume backup copies named `backup-<digits>` (step 3 sweep) and the database snapshot copies (the database sweep, below). One setting, `PLATFORM_BACKUP_OFFHOST_KEEP`, applies to each kind separately.

The database snapshot copy is built and proven. `melt deploy backup $SPEC` writes `$RUNTIME_ROOT/deploy/snapshots/<label>/` (or the snapshot volume's directory on the native provider) holding `dump`, `snapshot.json` and `toc.txt`. Copy that directory with the same command: `superfield-platform backup-copy <that directory> dir:/mnt/offsite/backups`. After a host loss, fetch it back to where restore reads it, `superfield-platform backup-fetch dir:/mnt/offsite/backups <label> <snapshots directory>/<label>`, then run `melt deploy restore $SPEC <label>`. `platform/tests/db_backup_sweep_restores.rs` (the tests with `snapshot` in their names) takes a real `melt deploy backup` of a database with 3000 rows against real Postgres, copies it to a second directory, loses the local snapshot, fetches the copy and restores it (exit 0, `database ... is back at snapshot <label>`, every row back, a table made after the backup gone). Its defeat runs: one flipped byte of the copied dump is refused by the fetch (exit 1, `Nothing was placed`), `melt deploy restore` is then never reached and the database is untouched, the same flip made to a dump placed by hand is refused by `melt deploy restore` itself (exit 2), and a snapshot directory with a link in it is refused by the copy with nothing left at the destination. Unit tests in `platform/src/offhost_copy.rs` prove the same layout against the in-memory fixture remote. Evidence tier: advisory. The restore appends `outcome: restored` with the label and `tier: native` to `deployments.jsonl`, for a local snapshot or a fetched one, and the test reads that line. The second directory is on the same host, so a copy to a real second host and a restore on one stay unproven. The volume sweep of step 3 (`PLATFORM_BACKUP_OFFHOST` with `PLATFORM_BACKUP_DIR`) copies the data volume backups only. The snapshots of step 4 are copied by the database sweep, below.

To copy each snapshot the step 4 schedule takes, set `PLATFORM_DB_SNAPSHOTS_DIR` (the directory `melt deploy backup` writes the labeled snapshots to, such as `$RUNTIME_ROOT/deploy/snapshots`) next to `PLATFORM_BACKUP_OFFHOST` and the step 4 settings. A missing directory, a missing or bad `PLATFORM_BACKUP_OFFHOST`, or no `PLATFORM_DB_BACKUP_SCHEDULE` stops the server at startup, naming the variable. Every `PLATFORM_DB_BACKUP_SWEEP_SECS` the server copies each complete `kind: backup` snapshot (a real directory whose `snapshot.json` says `"kind": "backup"`) that has no complete copy at the destination, newest first, at most 5 per pass, verified by SHA-256 as in `backup-copy`. Pre-migration snapshots, directories with no `snapshot.json` (a snapshot being taken), and hidden names are never copied. Database copies and volume copies share one destination without colliding: each is stored under its own directory name, a snapshot is `<release>-backup-<UTC time>` and a volume backup is `backup-<epoch ms>`, and a snapshot directory named `backup-<digits>` is never copied. A copy that fails is retried by the next pass, leaves the local snapshot kept, and is recorded once per distinct failure as a line `{"outcome":"offhost_failed","label":...,"error":...}` in `<snapshots>/backups.jsonl` and an audit row (`resource_type` `db_backup_snapshot`, action `backup.offhost.failed`, the label as `resource_id`). A verified copy is a line `offhost_verified` and the action `backup.offhost.copied`. Fetch a copy back with `backup-fetch` as above and restore it with `melt deploy restore $SPEC <label>`. `platform/tests/db_backup_sweep_restores.rs` (tests with `sched-copy` in their host names) runs Platform's real API server and the real `melt deploy backup-worker` over real Postgres on the native fixture: the sweep copies the worker's snapshots to a `dir:` destination, the log line and the audit row appear once, the local snapshot is lost, the fetched copy restores every row (exit 0). Its defeat run makes the destination read-only: the snapshots stay local, the failure is in `backups.jsonl` and the audit row with the label, nothing is at the destination, and after the destination is writable again a later pass copies them and the copy restores. `platform/tests/db_backup_sweep.rs` proves the startup refusals and unit tests in `platform/src/db_backup_sweep.rs` prove the selection rule, the label rule, the bound and the fixture remote. Evidence tier: advisory. Not proven: a run under a real timer or service manager, a destination on a real second host, an object store (not built), and a snapshot taken by a real native provider. A destination that stays down is retried every pass, and only the first distinct failure is recorded until it changes. Retention of the snapshot copies is off unless `PLATFORM_BACKUP_OFFHOST_KEEP` is set (the same variable and rules as step 5). With it set, a pass that verified a copy and had no failed copy removes the oldest complete snapshot copies past the newest N, deleting the record `offhost.json` first, then the files. N counts snapshot copies only and the volume backup copies count separately against the same N, so neither kind evicts the other. A snapshot copy is recognized by its record, not by its name: a label `<release>-backup-<UTC time>` (`-2`, `-3` for a second one in a second) whose record lists `snapshot.json` and `dump`. Age is the time in the label. A directory with no record, a copy of another kind, a pre-migration snapshot name, a `backup-<digits>` name and any foreign name are never counted or removed. It never runs after a failed copy in the pass, never removes a copy verified in the pass, and always leaves at least one copy. Only the newest N local snapshots are copied, so a copy that retention removed is not copied again. Each removal is a line `{"outcome":"offhost_pruned","kind":"snapshot","label":...,"result":"removed"}` in `<snapshots>/backups.jsonl` (`"result":"failed"` with the error when the removal failed) and an audit row (`resource_type` `db_backup_snapshot`, action `backup.offhost.pruned`, the label as `resource_id`). A removal that fails is logged as `db backup copy: off-host retention could not remove ...` and does not fail the backup. `platform/tests/db_backup_sweep_restores.rs` (`the_sweep_keeps_only_the_newest_snapshot_copy_and_the_kept_copy_restores`) runs the real worker and Platform's real API server over real Postgres with `PLATFORM_BACKUP_OFFHOST_KEEP=1`: only the newest snapshot copy remains at the destination, each removal is a line and an audit row with its kind, and the kept copy restores every row. Unit tests in `platform/src/offhost_copy.rs` and `platform/src/db_backup_sweep.rs` prove, on the `dir:` destination and the fixture remote, that the newest N of each kind remain and each fetches, that a record-less directory, a foreign name, a pre-migration name and a copy of another kind are untouched, that keep 1 leaves the copy just made, and the defeat run (a failed copy in the pass removes none). Not proven: a destination on a real second host, an object store (not built), and one run that mixes both kinds in one server with real Postgres (the two kinds are proven separately by that test and the unit tests). A copy whose record was deleted but whose file deletion failed leaves orphan files that no later run removes: delete that directory by hand.

## Restore

1. The database, to a labeled snapshot or backup. List the labels under `$RUNTIME_ROOT/deploy/snapshots/`. The database service must be running and healthy.

```sh
melt deploy restore $SPEC <label>
```

Evidence: exit 0, which means the database is back at the snapshot. `deployments.jsonl` gains `outcome: restored` with the label. Exit 1 means the restore failed and the database is the one it found. Exit 2 means it was refused before the database was touched.

2. The data volume, into an empty data directory. Restore refuses a changed manifest, a bad bundle, and any target that already exists. It places nothing on a failure.

```sh
PLATFORM_DATA_DIR=$RUNTIME_ROOT/volumes/platform/data PLATFORM_BACKUP_KEY=$BACKUP_KEY superfield-platform restore $BACKUP_DIR
```

If the host is lost, bring the copy back first. The fetch checks every digest again and places nothing on a failure. Restore the fetched directory with the command above.

```sh
superfield-platform backup-fetch dir:/mnt/offsite/backups <label> $BACKUP_DIR
```

Evidence: the last line reads `restore complete: ...`. The restored refs match the manifest. `platform/tests/stage3_acceptance.rs` (`criterion_3_a_restore_from_backup_serves_the_refs_on_the_host_target`) proves it on a second edge of the host target.

3. Start the edge on the restored volume.

```sh
melt deploy $SPEC
```

Evidence: as in "Deploy", step 4.

If every agent key of an organization is lost, the owner restores access with the organization's recovery key. That is the product's own flow, not a host step:

```sh
sf agent restore <pairing-url> --key <RECOVERY-KEY-PATH> --tenant <tenant-id>
```

Evidence: the response names `retired_agents` and `revoked_addresses` (`onboarding.md`, "Recovery after losing every agent key").

## Secret rotation

A secret that rotates changes the service's fingerprint, so `melt deploy` redeploys it (`melt/docs/design/deploy.md`, "Limits").

1. The bootstrap token (`PLATFORM_TOKEN_FILE`). Write the new token to the host file the spec names under `secrets`, mode 0400, then deploy.

```sh
melt deploy $SPEC
```

Evidence: the run prints that the `platform` service is replaced because its configuration changed, and `melt deploy status $SPEC` shows it `healthy`. The old token is refused and the new one is accepted.

2. The edge's certificate and key (`PLATFORM_TLS_CERT`, `PLATFORM_TLS_KEY`). Renew them (see "TLS certificate"), put the files in the spec's secret paths, then run the same `melt deploy $SPEC`.

Evidence: a client that trusts `$CA_BUNDLE` through `SF_CA_FILE` connects to `https://$DNS_NAME` and `sf whoami` succeeds.

3. An organization's recovery key. The active key signs its own replacement.

```sh
sf recovery-key rotate --current-key <PATH> --new-key <PATH>
sf recovery-key status
```

Evidence: `status` names the new key as the active one. The old key restores nothing (`onboarding.md`, "Recovery after losing every agent key", item 7).

4. The backup key. Make a new P-256 key. Back up with it from then on. Keep the old key for as long as a backup signed with it must restore, because restore checks the signature with the key it is given.

```sh
openssl ecparam -name prime256v1 -genkey -noout -out <new-backup-key.pem>
```

Evidence: the next `superfield-platform backup` signs a manifest that the new public half verifies.

5. The database password, through CCSD. Feature `platform-database-password-rotation-through-ccsd`. Platform holds no database password (`architecture.md`, "The database password comes from CCSD"). CCSD holds it, and the CCSD Postgres broker logs in with it. A Postgres role has one password, so CCSD rotates a blue and green pair of login roles that share one group role (CCSD ADR 0014). Rotation changes which login is active and its password, and retires the other. Platform's connection settings do not change.

`melt deploy` sets this up (feature `melt-deploy-starts-pg-broker-in-rotation-mode`, `melt/docs/design/deploy.md`, "Rotating a database password"). It is the one-account model of "Deploy", step 2, with its risks. Before the first deploy, the operator does what only the operator can do:

- Starts `ccsd` with the deploying UID as `--admin`, `--pg-broker UID=PROVIDER` and `--rotation-provider PROVIDER`.
- Applies a policy with a `rotate` rule for the workload's UID on `$PATH_DB`, and an `authorize` rule for `/platform/**` (the login's path, the administrator's path and the Postgres administrator's own path).
- Imports the Postgres administrator's password into CCSD on standard input, and starts that administrator's broker on the application database with `ccsd-ctl session keep` ("Redeploy after an upgrade", step 5), which keeps its session alive. `melt init-host` reaches Postgres the same way.

```sh
ccsd-ctl --socket $CCSD_SOCKET vault import --path $PATH_PG_ADMIN --owner-uid $UID --tier 1 --provider $PROVIDER
```

Then declare the rotation in the deploy spec, next to the `database` entry Platform names. `role` is the logical name Platform puts in its startup, not a Postgres role.

```yaml
pg_rotation:
  - role: platform
    database: superfield_app
    broker: { endpoint: /var/lib/ccsd/platform/pg, socket: 5432 } # the endpoint of Platform's database entry
    admin: { role: postgres, endpoint: /var/lib/ccsd/platform/pg-admin, socket: 5432 }
    ccsd_socket: /run/ccsd/core.sock
    upstream: '127.0.0.1:5432'
    path: /platform/db # the active login, `<login>:<password>`
    admin_path: /platform/db-admin
    member_of: [platform_app] # the group holds every privilege Platform needs. The pair holds none of its own.
    grant_tables: { except_tables: [audit_log], except_sequences: [audit_log_id_seq] }
```

```sh
melt deploy $SPEC
```

The first deploy makes the rotation administrator (`CREATEROLE`, never a superuser), the group role and the blue and green logins in one transaction, as the Postgres administrator through its broker. It generates the active login's password and the administrator's, puts each in CCSD's vault, and gives Postgres only a SCRAM verifier. It then binds a CCSD session and starts `ccsd-pg-broker` with the rotation flags (`--rotation-admin-path`, `--rotation-admin-role`, `--rotation-admin-owner-uid`, `--rotation-group`, `--rotation-blue`, `--rotation-green`) on the declared endpoint. A later deploy finds the four roles and a listening broker, so it provisions nothing and resets no password. A part of the role set with the rest missing is refused by the name of the missing role. `melt deploy stop` ends the broker.

Evidence: `melt deploy` prints `pg_rotation <role>: provisioned` and `started ccsd-pg-broker in rotation mode`. A second deploy prints `so nothing was provisioned` and `a broker already listens`.

To rotate, run each step and wait for it. `rotation show` prints the job's `state`, `in_flight` and `provider_status`.

```sh
ccsd-ctl --socket $CCSD_SOCKET rotation start $PATH_DB --deadline-secs 600 --overlap-secs 3600
ccsd-ctl --socket $CCSD_SOCKET rotation advance $JOB stage
ccsd-ctl --socket $CCSD_SOCKET rotation show $JOB
ccsd-ctl --socket $CCSD_SOCKET rotation advance $JOB canary
ccsd-ctl --socket $CCSD_SOCKET rotation show $JOB
ccsd-ctl --socket $CCSD_SOCKET rotation advance $JOB activate
ccsd-ctl --socket $CCSD_SOCKET rotation advance $JOB retire
ccsd-ctl --socket $CCSD_SOCKET rotation show $JOB
```

Evidence: after `stage`, `show` says `staged` with `in_flight none`. After `canary`, it says `canary_passed`. After `retire`, it ends `complete` with `provider_status confirmed` and `cleanup_unconfirmed false`. Postgres refuses the old password, the old login has `rolcanlogin` false, and Platform serves through the broker as the other login (`select current_user` through the broker names it). No step puts a password in an argument, an environment variable, a file or a log line: the new password goes only to CCSD's vault, and Postgres gets a SCRAM verifier.

`retire` also ends every session open on the old login (CCSD ADR 0014, section 6). A request running on one at that moment fails, and the caller retries it. Platform drops an idle connection the server ended and opens a new one. If a session stays open, the job stays `retiring` with `provider_status residual` and never says `complete`. A lost connection or a refused statement can instead show `pending` or `failed`, with the job still `retiring`. Run `retire` again.

One limit: a session that is still logging in when `retire` counts is not counted. It can stay open after a job that says `complete`. Check `pg_stat_activity` for the old login if that matters.

A job allows five `retire` attempts. A sixth is refused (code 95). The job then stays `retiring` and never says `complete`. A new rotation of the same path is refused (code 81), and no `ccsd-ctl` command ends the job. The old login stays unable to log in, unless the last attempt failed before Postgres applied that. Check `rolcanlogin`, and end any session left on the old login by hand in Postgres. Ending those sessions does not complete the job.

A rotation that fails leaves the old password active. A refused stage (the administrator cannot alter the pair) ends `failed` with no candidate. A failed canary ends `failed`, and the broker retires the candidate. A connection cut during stage ends `outcome_unknown`, so run `ccsd-ctl --socket $CCSD_SOCKET rotation reconcile $JOB`, which asks Postgres and never repeats the stage. In each case the credential CCSD issues still logs in, and Platform keeps serving. To stop a job before `activate`, run `ccsd-ctl --socket $CCSD_SOCKET rotation abort $JOB`.

`melt/crates/melt-cli/tests/deploy_pg_rotation.rs` runs the deploy of this step with a real Postgres, the real `ccsd`, `ccsd-pg-broker` and `ccsd-ctl`, and one rotation, with the app serving before and after. Its defeat run drops the role pair and shows the rotation fail with the old login still issued. `platform/tests/db_password_rotation.rs` runs the rotation commands below with Platform's real API server and seed, a real Postgres, and the real `ccsd`, `ccsd-pg-broker` and `ccsd-ctl`. It shows the rotation, a second rotation back to the first login, a stage failure and a canary failure that each leave the old password active with Platform serving and a repository created through the API, and a scan that finds none of the old, administrator or new password in CCSD's store, its socket directory, Platform's data directory and log, the argv and environment of `ccsd`, the broker and Platform, or any `ccsd-ctl` output (with a positive control). Its defeat run skips `retire` and shows the old password still logs in. Evidence tier: advisory.

**Not proven:** one host UID is administrator, broker, workload and test. One Postgres version, and a plaintext loopback upstream (the TLS upstream is not run). A request Platform is running on the old login at the moment of a retire is not proven.

**Session renewal:** `melt deploy` starts a session supervisor beside the broker. It renews the broker's 60 second CCSD session every 20 seconds. It rebinds and restarts the broker when core says the session is over, as after a crash restart. It asks again when core cannot be reached or does not decide, and ends the broker and records the failure once the session's time is over. `melt deploy status` prints one `pg_rotation` line that says `broker serving`, `DEGRADED` or `FAILED` with the reason (CCSD ADR 0035). `ccsd-ctl session keep` does the same for a broker you start by hand. Neither serves without limit: each renewal fills CCSD's journal ("The CCSD journal is bounded").

**A denied session:** when a responder denies a broker's session, or the principal or the store, the supervisor ends the broker and binds nothing. The status line says `FAILED` and `CCSD denies the session, so the broker is stopped and no new session is bound`. `melt deploy resume` gets the same answer. Check the denial first. Run `melt deploy $SPEC` only when the broker may serve again, because it binds a new session. A `session keep` command prints `CCSD denies session`, stops its broker and waits for you to stop it. A denial of one session covers that session only. Any later start of `session keep` binds a new session, whether you, your process supervisor or a start-up script runs it. To keep a UID out, the responder denies the principal.

**After a host restart or a power loss:** follow "Recover after a host restart or a power loss" below.

**Not built:** two gaps remain. First, `melt deploy` writes no rotation schedule. The CCSD daemon can run a scheduled rotation, so the operator passes `--rotation-schedule`, `--rotation-adapter` and `--rotation-tick-ms` to `ccsd`. Second, the broker has no UID of its own. It runs as the deploying UID.

## Recover, upgrade, and unlock

These three procedures are for a host that runs the `pg_rotation:` deploy of "Secret rotation", step 5. `ccsd` and the Postgres administrator's broker, under its `ccsd-ctl session keep` command, are processes you start. `melt deploy stop` never ends them.

### The CCSD journal is bounded

No session is served without limit. Every renewal is a record in CCSD's journal, `<store>/journal.log`. The journal holds at most 64 MiB (67,108,864 bytes) and 1,048,576 records, and nothing compacts it (CCSD architecture, "Single-writer journal").

How long that lasts is an estimate. Measured on 30 November 2026 on a development host, with a debug build: one renewal adds 270 bytes. Arithmetic: a session renewed each 20 seconds writes 4,320 times a day, 1,166,400 bytes. So the 64 MiB last about 57 days with one renewal loop, 28 with two and 19 with three. A loop is one `session keep` command or one `pg_rotation` supervisor. Binds, database connections and other calls add records too, so plan for less. A host with the administrator's `session keep` and two `pg_rotation` entries is the three-loop case.

What you see when the journal is full (read in the code, run by no test): CCSD refuses every call as `JournalFault` (refusal 25). `ccsd-ctl` prints it. `session keep` prints `refusal 25` and stops its broker once the session's time is over. `melt deploy status` says `DEGRADED` and then `FAILED` with the same refusal. A restart of `ccsd` can then fail with `--store: cannot open` and `Unavailable`. A responder's denial still takes effect.

What you can do today: watch the size with `stat -c %s <store>/journal.log`, compare it with 67108864, and act before it is full.

**Not built:** no command compacts, rotates or empties the journal, a gap that no plan feature covers. The one way on that the code gives is a new store (`ccsd --create-store`), which holds none of the old secrets, policy or denials. Every secret has to be imported again. The passwords `melt deploy` made for a `pg_rotation:` entry exist only in the old store, so they must be set again in Postgres by hand.

### Recover after a host restart or a power loss

A restart ends the session supervisor and the broker. Recover CCSD first, then Melt, in this order.

1. Start `ccsd` again with the flags it had. A power loss or a crash leaves its store unclean, so it opens in `ReconcileRequired` (CCSD ADR 0010) and grants nothing. It then needs `--responder <responder-uid>`, and that UID must also be an `--allow-uid`. Without a responder it exits with status 2 and names `--responder`. It does not bind over an old socket file, so remove `$CCSD_SOCKET` first if the file is still there and no `ccsd` runs. After a clean stop `ccsd` normally needs neither `--responder` nor step 2.

Evidence: `ccsd` prints `a responder must run ccsd-ctl reconcile confirm` and the reasons: `unclean shutdown`, `latch newer`, `latch unreadable`.

2. Check why the restart was unclean before you confirm. Read those reasons and the host's own log. An unclean shutdown that no restart or power loss explains is an incident. `latch unreadable: true` cannot be confirmed: the command is refused `Unavailable`. Stop here in that case.

**Not built:** no command repairs an unreadable denial latch, and no plan feature covers this gap. Keep the store as it is and treat it as an incident.

3. As the responder UID, confirm the reconcile.

```sh
ccsd-ctl --socket $CCSD_SOCKET reconcile confirm
```

Evidence: it exits 0 and prints `reconcile confirmed. No session was revived and no denial was lifted.` With no reconcile pending it exits 1 and says `State(Normal): no reconcile is pending, so nothing was confirmed`. A UID that is not a responder is refused by name, with the `--responder` flag that admits it. The audit holds a `ReconcileConfirm` record (action 7) for the confirm, with the responder's UID, and one with a denied outcome for each refusal of a caller `ccsd` accepted. `ccsd/crates/core/tests/reconcile_confirm_process.rs` runs this against the real `ccsd` and `ccsd-ctl`.

4. Run Melt's startup path, with the same spec, as the UID that deployed.

```sh
melt deploy resume $SPEC
```

It reads the deploy state under the runtime root and starts the supervisor again. The supervisor binds a new session and starts the broker. It provisions nothing, deploys nothing, and does not need the Postgres administrator's broker. It starts nothing when a supervisor already runs, or after `melt deploy stop`. `melt deploy`, `melt deploy stop` and `melt deploy resume` take one lock per runtime root before they change the rotation broker's state, so each waits for the other there. The lock does not cover the spec's workloads.

Evidence: it prints `pg_rotation <role>: started the session supervisor`, and `melt deploy status $SPEC` then prints `broker serving`. While the restart is in progress the status says `DEGRADED: restart in progress`. A supervisor that cannot start makes the command exit 1, and the status says `FAILED: the session supervisor restart failed` with the reason. A supervisor with no serving broker after 60 seconds, for example while `ccsd` is down, makes the status say `FAILED: the restart failed` with the reason. It keeps trying, so the broker serves once `ccsd` answers.

`resume` restores the broker only. It starts no workload of the spec. Melt installs no boot unit, so you or the host's own start-up script must run the command after each restart (CCSD ADR 0035). A restart of the host also ends your `session keep` command for the Postgres administrator's broker. `resume` does not need it. Start it again ("Redeploy after an upgrade", step 5) before the next deploy. A restart of `ccsd` alone does not end it: it binds a new session by itself once `ccsd` grants again.

`melt/crates/melt-cli/tests/deploy_pg_rotation.rs` simulates the restart by killing the deploy's processes and `ccsd`. No real host was rebooted. Evidence tier: advisory.

### Redeploy after an upgrade

Use this to put a newer `melt` or CCSD on the host. Build it on a development or control host, never on a staging or production host, and copy it to this host by digest. A plain `melt deploy` is not enough. It keeps a broker that already listens, so the old broker program keeps running. It also leaves an unchanged workload alone. This procedure stops the platform, so plan the downtime.

1. Stop your own process supervisor of `melt deploy scheduler` and `melt deploy backup-worker`, if the spec uses them. Then stop the deployment, before you replace any program.

```sh
melt deploy stop $SPEC
```

Evidence: exit 0. For each `pg_rotation` entry it prints that it stopped the session supervisor and the broker. Exit 1 names each process it could not stop: fix the cause and run it again (`melt/docs/design/deploy.md`, "Stopping a deployment").

2. Stop the Postgres administrator's broker by ending its `session keep` command: `kill $KEEP_PID`. The broker ends with it. A command that runs under a process supervisor is stopped through that supervisor instead. Then stop `ccsd` with `SIGTERM`: `kill -TERM $CCSD_PID`.

Evidence: nothing answers on the administrator's broker socket. `ccsd` exits 0. Exit status 1 means the clean stop was refused, so the next start needs a reconcile.

3. Install the copied `melt`, `ccsd`, `ccsd-ctl` and `ccsd-pg-broker` together, after each copy's SHA-256 matches the one from the build host. Do not downgrade CCSD past its store format version (see "Rollback").

4. Start `ccsd` with the flags it had. If it asks for a reconcile, follow steps 2 and 3 of "Recover after a host restart or a power loss". Do not run `melt deploy resume`: `stop` removed the session record.

5. Start the Postgres administrator's broker again. A deploy reaches Postgres through it. Do not import its password again. Run this command as the UID that deploys, in its own terminal or under your host's process supervisor, and leave it running:

```sh
ccsd-ctl --socket $CCSD_SOCKET session keep --workload pg-admin --uid "$(id -u)" \
  --path $PATH_PG_ADMIN --destination $PG_ADDR \
  --digest "sha256:$(sha256sum "$(command -v ccsd-pg-broker)" | cut -d' ' -f1)" --scope connect -- \
  ccsd-pg-broker --core-socket $CCSD_SOCKET --broker-uid "$(id -u)" \
  --socket-dir $ADMIN_ENDPOINT --socket-number $ADMIN_SOCKET --upstream $PG_ADDR \
  --path $PATH_PG_ADMIN --database $PG_DATABASE --role $PG_ADMIN_ROLE --scope connect
```

The four values that name the session:

- `--workload`: a name you choose for this broker, from the letters, digits, `-`, `_` and `.`. `pg-admin` serves.
- `--uid`: your own UID, which `id -u` prints. Only a session's owner may renew it, so `session keep` refuses any other UID.
- `--destination`: `$PG_ADDR`, the `upstream` of the `pg_rotation:` entry in `$SPEC`. `grep upstream $SPEC` shows it.
- `--digest`: `sha256:` and 64 hex digits that name the workload. CCSD takes your statement and compares it at each renewal. The command above uses the SHA-256 of the broker program.

`session keep` binds the session, starts the broker with the two flags that name it, and renews the session until you stop the command or CCSD refuses, at the latest when its journal is full ("The CCSD journal is bounded"). When `ccsd` restarts, it binds a new session by itself. When a responder denies the session, it stops the broker and binds nothing, and it waits for you to stop it ("Secret rotation", "A denied session"). Any restart of the command binds a new session again, so a denial that must hold names the principal. Stop a command that runs under a process supervisor through that supervisor, or the supervisor starts it again.

Evidence: the command prints `bound a 60-second session`, then `listening on` and the socket of the `admin:` entry, and about 20 seconds later `renewed session`.

6. If `$SPEC` runs the database itself, `stop` ended it, and a deploy of `$SPEC` is refused until it runs. Deploy the database alone first. `$DATABASE_SPEC` is a copy of `$SPEC` that keeps every host setting (`runtime:`, and on the native provider `provider`, `tier` and `fastenv`), the database service and its setup jobs, and has no `pg_rotation:` (`melt/docs/design/deploy.md`, "Redeploy after stop"). It keeps `release:` too. A broker you start by hand for that service, such as one its `pg` health check uses, needs a live session before the command: run it under `ccsd-ctl session keep`, as in step 5. Skip this step when the database runs outside the spec.

```sh
melt deploy $DATABASE_SPEC
```

Evidence: exit 0, and the database service is running. The `session keep` command of step 5 keeps the administrator's session meanwhile.

7. Deploy, check, and start your scheduler and backup worker supervisor again.

```sh
melt deploy $SPEC
melt deploy status $SPEC
```

Evidence: `melt deploy` prints `so nothing was provisioned`, `started ccsd-pg-broker in rotation mode` and `release <label> is running`. `status` prints `broker serving`.

`melt/crates/melt-cli/tests/deploy_pg_rotation.rs` (`the_runbook_upgrade_and_hung_lock_steps_run_as_written`) reads this section, "Recover after a host restart or a power loss" and "Clear a hung deploy lock holder" from this file and runs their commands against a real `ccsd`, broker, Postgres and `melt`. It runs this sequence twice: with a clean stop of `ccsd`, and with the branch of step 4, where `ccsd` is ended with `SIGKILL` and the reconcile is confirmed. Of the recovery section it runs the command of step 3 only, and reads what `ccsd` prints for step 1. Its step 3 copies one build over itself.

**Not proven:** no test runs this sequence with two builds, or with a clean stop that `ccsd` refuses. No test runs these steps on a spec with `provider: fastenv`, runs steps 1, 2 and 4 of the recovery section as written, or stops a command through a process supervisor (step 2). No test compares the SHA-256 of upgrade step 3 with a build host's. The test's database runs outside the spec, so it skips step 6, and no test runs step 6 as written. `a_full_redeploy_after_stop_names_the_database_alone_step_and_that_order_succeeds` runs that order with its own specs and `session bind`. Not run by any test: stopping and starting your supervisor of `melt deploy scheduler` and `melt deploy backup-worker` (steps 1 and 7). Those steps apply only if the spec uses them. They name your own process supervisor and give no command, and the test's spec cannot use either: both run on the native provider alone, and the test checks that they say so. The rule that a redeploy starts stopped workloads again is proven against a fixture provider (`melt/docs/design/deploy.md`, "Stopping a deployment"). Evidence tier: advisory.

### Clear a hung deploy lock holder

`melt deploy`, `melt deploy stop`, `melt deploy resume` and the session supervisor take `$RUNTIME_ROOT/pg-rotation.lock`. A command waits for the holder with no time limit and prints nothing while it waits. `melt deploy status` takes no lock, so it still answers.

The commands in steps 1 to 3 are the host's own tools, not commands of this tree, so they are not in `sh` blocks.

1. As the UID that deployed, find who holds the lock and who waits: `lslocks --notruncate -o PID,COMMAND,MODE,PATH | grep pg-rotation.lock`

Evidence: the row whose `MODE` is `WRITE` is the holder. A row marked `WRITE*` is waiting. No row means nothing holds the lock. Check the `PATH` is under this `$RUNTIME_ROOT`.

2. Look at the holder: `ps -o pid,stat,etime,args -p $HOLDER_PID`

Evidence: the arguments say which command it is. `pg-supervise` is the session supervisor. A holder is normally done within a few minutes, because it holds the lock while it provisions, binds a session and waits for a broker. Treat it as hung when the same PID still holds the lock after five minutes, or its `stat` starts with `T` (stopped). A deploy of several `pg_rotation` entries can need longer. Check first that `ccsd` and the administrator's broker answer, because a holder can be waiting on either.

3. End the holder: `kill $HOLDER_PID`. If step 1 still shows it after 15 seconds, run `kill -KILL $HOLDER_PID`. A stopped process ends only with the second.

Never delete `pg-rotation.lock`. The kernel frees the lock when the holder ends. A deleted file lets a second command lock a new file while the old holder still runs.

4. Finish what the holder was doing. Run step 1 again: a waiting command may now hold the lock and go on. If you ended `melt deploy` or `melt deploy stop`, run that command again. If you ended `pg-supervise` or `melt deploy resume`, run `resume`.

```sh
melt deploy resume $SPEC
melt deploy status $SPEC
```

Evidence: `status` prints `broker serving`. The session supervisor reads the session record again once it holds the lock. It keeps a newer broker that runs, and it ends if `melt deploy stop` removed the record. The test named in "Redeploy after an upgrade" runs these commands on a `melt deploy resume`, a `melt deploy` and a `melt deploy stop`, each stopped with `SIGSTOP` while it holds the lock, and runs the last two again. A hung session supervisor is not run. Evidence tier: advisory.

## Probe the edge from outside

Run these from a machine that is not the host, with the name and the authority of the parameters above. They are the evidence that the deploy serves. Each needs the edge's name to resolve to the host, by DNS or by `--resolve`.

```sh
openssl s_client -connect $DNS_NAME:443 -servername $DNS_NAME -CAfile $CA_BUNDLE -verify_return_error
git -c http.sslCAInfo=$CA_BUNDLE clone https://$DNS_NAME/git/<owner>/<repo>.git
```

Evidence: the TLS handshake verifies against `$CA_BUNDLE`, `GET /health` over `https://$DNS_NAME` answers 200, and the clone completes. With the edge stopped, the same probe fails with a connection error that names the address. `platform/tests/hosted_host_target.rs` records both results with the host target named (a `HOST-TARGET-RECORD` line).

## Values that change when the production host is chosen

The host values below change. This runbook is not yet an order for production. Its database steps use the one-account model on the unprivileged tier, which does not keep a workload away from CCSD's socket ("Deploy", step 2). fastenv gives that isolation, and separate Unix accounts are an opt-in (`melt/docs/design/deploy.md`, "Isolation between workloads").

| Value                                            | Where it is set                                              |
| ------------------------------------------------ | ------------------------------------------------------------ |
| `$HOST_NAME`, the address of the host            | The machine `melt deploy` runs on, and the `PLATFORM_BIND` address if the edge is not to bind every address. |
| `$DNS_NAME`                                      | The DNS record, and `PLATFORM_PUBLIC_ORIGIN` in the spec.    |
| `$CA_BUNDLE`, `$TLS_CERT`, `$TLS_KEY`            | The authority's files, the spec's `tls-cert` and `tls-key` secrets, and each client's `SF_CA_FILE`. |
| `$BACKUP_DIR` and the host timer                 | The host's own paths and scheduler.                          |

When the owner chooses the host, record it with its date in `architecture.md`, "Running Platform on a host".
