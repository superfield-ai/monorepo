# Deploy: `melt deploy`

Status: built by `melt-manifests-deploy`. Database passwords through CCSD built by `melt-deploy-db-password-via-lease` ("Database passwords"), one broker per role by `melt-deploy-multiple-database-brokers`. Step ordering (`after`) built by `melt-deploy-job-ordering`. The snapshot before a migration and `melt deploy restore` built by `melt-deploy-snapshot-before-migration` ("Snapshot before a migration"). Code: `crates/melt-cli/src/deploy.rs` and `crates/melt-cli/src/deploy/snapshot.rs`. Tests: `crates/melt-cli/tests/deploy.rs` (the hello-service, on the unprivileged tier as an ordinary user), `crates/melt-cli/tests/deploy_postgres.rs` (the pinned Postgres image as a workload, "Postgres as a workload"), and `platform/tests/deploy.rs` (Platform and Postgres, with a real Git round trip).

`melt deploy` runs one release on one host. It starts each workload as a digest-pinned OCI image on `melt-runtime` (`docs/design/runtime.md`). It needs no Kubernetes and no Docker daemon. The owner decided on 9 October 2026 that Melt targets neither (`docs/decisions.md`).

## Commands

- `melt deploy <spec.yaml>` rolls the release out and exits. The containers keep running, so the next command adopts them.
- `melt deploy plan <spec.yaml>` parses the spec and runs the checks the deploy runs before its first change, for the spec's provider, then prints one line per workload, `<name>: <action> (<why>)`, a job's prefixed with `job `. The action is `create`, `replace`, `keep` or `remove`. It writes nothing: it opens no runtime, takes no lock, fetches no image, copies no secret and writes no record, so the runtime root is byte-identical before and after. It exits 0 when the spec would deploy, and 2 with one `refused:` line for each refusal when it would not. On the legacy launcher it checks the spec, the bridge refusal on the tier the runtime would choose, the record of the last release and each secret, and decides from the record alone: a `keep` there means the configuration is the recorded one, and `melt deploy` still restarts a service that does not run healthy on its digest. On the native provider it runs the `Deployer`'s preflight, which asks the provider for its capabilities and a snapshot of each workload and sends no mutation. It admits each scaled service's replica template against the same capabilities ("Worker scaling"). A job runs only when some service changes, so its line is `keep` otherwise. A service the spec no longer names keeps running ("Limits"), so its line is `keep`, and `remove` does not occur today. Code: `crates/melt-cli/src/deploy/plan.rs` and `native_deploy::plan`.
- `melt deploy status <spec.yaml>` prints the recorded release, and each service's health, process, current digest, and previous digest.
- `melt deploy stop <spec.yaml>` stops every service the spec names. Volumes, secrets, and records stay.
- `melt deploy restore <spec.yaml> <label>` returns the spec's database to a labeled snapshot ("Snapshot before a migration"). It touches the database alone.
- `melt deploy backup <spec.yaml>` takes one backup of the spec's database now, checks that it restores, and applies the retention ("Scheduled backup"). It runs on the legacy launcher and on the native provider. It exits 0 when the backup was taken, 1 when it failed (recorded), and 2 when it was refused before anything ran.
- `melt deploy backup-worker <spec.yaml>` is the worker process that hosts the backup handler for a native spec ("Scheduled backup"). It runs until the API server closes its claim gate or `melt deploy stop` writes the stop request.
- `melt deploy scheduler <spec.yaml>` is the scheduler process of a native spec's scaled services ("Worker scaling"). It runs one scheduler loop per scaled service until `melt deploy stop` writes the stop request. It exits 0 when it stopped on that request, 1 when a loop could not be wired, and 2 when the spec was refused before any loop started.
- `melt deploy import-compose <compose.yaml>` and `melt deploy export-compose <spec.yaml>` convert between Compose and a spec, and print a mapping report ("Compose ramp, as implemented"). They touch no host.

Exit codes: 0 when the release runs or nothing needed to change, 1 when the release failed and the last good release was restored, 2 when the spec or the host was refused before anything changed. `melt deploy restore` exits 0 when the database is back at the snapshot, 1 when the restore started and failed (the database is the one it found), and 2 when it was refused before the database was touched, such as for a label that names no snapshot.

## The spec

One YAML file. Unknown fields are refused at every level.

<!-- SCOUT(melt-protocol-dead-surface-removal) DOC: document the new top-level `version` field here and in the example below (the one supported value, whether it may be absent, and that an unknown version is refused). -->

```yaml
release: platform-1 # a label for people and for deployments.jsonl
runtime:
  root: /var/lib/melt # absolute, on ext4, xfs, or tmpfs (never overlayfs)
  cgroup: /sys/fs/cgroup/melt
jobs: # one-shot workloads, run in order before any service changes, unless `after` moves one
  - name: seed
    image: registry.example/platform:1@sha256:<64 hex>
    layout: /srv/images/platform # optional: import from an OCI layout instead of pulling
    args: [seed]
    user: "10001:10001"
    network: host # private (the default), host, or bridge (root tier only)
    timeout_secs: 120
    database: { role: postgres, name: superfield_app, endpoint: /var/lib/ccsd/app/pg/seed, socket: 5432 }
services: # rolled out in order
  - name: platform
    image: registry.example/platform:1@sha256:<64 hex>
    user: "10001:10001"
    network: host
    env: { PLATFORM_TOKEN_FILE: /run/secrets/token }
    secrets: { token: /etc/melt/platform.token }
    database: { role: app_rw, name: superfield_app, endpoint: /var/lib/ccsd/app/pg/server, socket: 5432 }
    volumes: { data: /data }
    limits: { memory_mb: 512, pids: 256, cpu_millis: 1000 }
    read_only_root: true # the default
    stop_grace_secs: 10
    health: { kind: http, port: 8080, path: /health, deadline_secs: 60 }
```

- An image is named `name@sha256:<digest>`. A tag alone is refused. The tag is a label for people. A pull never sends it.
- A service needs a health check, `http` (a 2xx answer), `tcp` (a connect), or `pg` (a real Postgres login). A `pg` check names `user`, `database`, and either `broker: {endpoint, socket}`, the admin role's CCSD Postgres broker that listens at `<endpoint>/.s.PGSQL.<socket>` and logs in for it with no password, or `password_secret`, which must name a mounted secret (never both; "Database passwords" below); a server that still answers `57P03` "starting up" or rejects the credential is not healthy. A job has none. It succeeds by exiting 0 within `timeout_secs` (600 by default).
- A secret is a host file. An unscaled service keeps this file-mount model. A scaled worker replica holds no secret file: its queue API credential and each secret its service names reach it through its own melt-cred lease socket, each secret under its own scope ("Replica credentials"). The service sees it as `/run/secrets/<name>`, on a read-only mount of its own directory. Other services never see it. `melt deploy` copies each secret to `<root>/secrets/<service>/`, mode 0400 and owned by the service's numeric user, and mounts that directory. A service that owns secrets or volumes needs a numeric `user` (`uid` or `uid:gid`), so the host files can be given to it.
- A variable whose name ends in `PASSWORD`, `PASSWD`, `TOKEN`, `SECRET`, `PRIVATE_KEY`, `API_KEY`, or `MASTER_KEY` is refused in `env`. A secret never travels in an environment variable. A `_FILE` variable names the path of a mounted secret, and the program reads it. Platform reads `PLATFORM_TOKEN_FILE`. Postgres reads `POSTGRES_PASSWORD_FILE`. A database password is never a file: `MELT_DB_PASSWORD_FILE` is refused by name, and a workload names its database in a `database` block instead ("Database passwords").
- A volume is a host directory at `<root>/volumes/<service>/<name>`, read-write, mode 0700, owned by the service's user. It survives every release.
- `entrypoint: [program, ..]` replaces the image's entrypoint, as `docker run --entrypoint` does. The image's own command is then dropped unless `args` is given, because it was written for the image's entrypoint. On the unprivileged tier the program runs with the image's own loader and libraries, like every program of the image (`docs/design/runtime-unprivileged.md`). A changed `entrypoint` changes the fingerprint. A workload without one keeps the fingerprint it had before the field existed.
- `network: bridge` puts the workload on the runtime root's bridge (`docs/design/runtime.md`, "Bridge network"). `peers: [<name>, ..]` names the other jobs and services of the same spec it may reach. A link is both ways, so a database that names nobody is still reached by the api that names it, and a workload that neither names nor is named by the database cannot reach it, by name or by address. The host has no route into the bridge. `peers` is refused on any other network, and a peer that is not a job or service of the spec, the workload's own name, or a name listed twice is refused by name. The root tier alone makes a bridge: on any other tier a spec that names `network: bridge` fails the run before an image is fetched, a job runs, or a service is stopped, with `network: bridge needs the root tier` and the names of the bridged workloads. A workload that names neither field keeps the fingerprint it had before they existed. Naming either one changes it.
- Jobs only: `volumes_of: <service>` puts the job's volumes in that service's volume directory (`<root>/volumes/<service>/<name>`), so a setup job writes where the service reads. `skip_if_exists: <path>` names a path at or under one of the job's volume targets. The job is skipped when that file exists on the host, and the run prints `job <name>: skipped, <host path> exists`. Every run that changes a service runs the jobs again, so this is what makes a one-shot setup such as `initdb` run once. On the native provider, `run_once: true` does this from the deployment record ("Native replacements").

## Ordering: `after`

A job or a service may carry `after: <name>` or `after: [<name>, ..]`. Each name is a job or a service of the same spec.

```yaml
jobs:
  - name: seed
    after: postgres # starts once postgres is healthy
    ...
services:
  - name: postgres
    ...
  - name: platform
    after: [seed] # a service may follow a job too
    ...
```

- After a job means the job ran to exit 0, or was skipped by `skip_if_exists`.
- After a service means the service is started and healthy by its own health check. `melt deploy` returns from starting a service only when that check passes, so the next step starts at that moment. A service that fails to become healthy fails the run before any step that follows it.
- The order of a run is one list. The next step is always the first one in listed order (jobs, then services) whose `after` names are all done. A spec with no `after` anywhere therefore runs every job in listed order and then every service in listed order, as before. A step with `after` waits only as long as it must, and every other step keeps its place.
- Redeploy: a service whose fingerprint is unchanged and that runs healthy is not touched. A step that follows it still counts it as done, because it is healthy now. Jobs still run only when some service changed (see "One run"), and then each job runs at its place in the order. `after` is ordering only: it is not in a service's fingerprint, so adding or changing it never redeploys a service.
- A job that fails stops the run. If no service has been started or replaced yet, no service changed. If one was, the run rolls back as for an unhealthy service (step 5 of "One run") and exits 1.
- The spec is refused (exit 2, before the host is touched) for a name that is not in the spec, a step that names itself, a name repeated in one `after`, and a cycle. A cycle error lists the path, such as `seed -> postgres -> seed`, where each name runs after the next.

## Snapshot before a migration

Built by `melt-deploy-snapshot-before-migration` (4 November 2026), for Blueprint DEPLOY-P-017 and DEPLOY-C-034. Code: `crates/melt-cli/src/deploy/snapshot.rs`. Tests: `crates/melt-cli/tests/deploy_postgres.rs` (`snapshot_then_failing_migration_then_restore`, `snapshot_failure_blocks_the_job`, and the defeat run `defeat_snapshot_restore_fails_without_the_snapshot_step`, on real Postgres), and the `deploy::tests` unit tests. `crates/melt-cli/tests/deploy_snapshot_root.rs` covers the root tier, where the tool containers run as the service's numeric user. It is built by the `root-tier` feature, listed in `ci/not-run-in-ci.tsv`, and runs as root on a host that opts in: `sudo -E cargo test -p melt-cli --features root-tier --test deploy_snapshot_root`.

```yaml
snapshot:
  service: postgres # the database service
  before: seed # or [seed, ..]: the jobs it guards
  pg_bin: /usr/lib/postgresql/16/bin # pg_dump, pg_restore and psql in the service's image
  timeout_secs: 600 # each tool container, 600 by default
  keep_backups: 7 # scheduled backups the retention keeps, 1 to 1000, 7 by default ("Scheduled backup")
  brokers: # required when the pg health check names broker, refused otherwise
    dump: { endpoint: /var/lib/ccsd/pg/dump, socket: 5432 } # the tools' own broker on the database; required when the service names a user
    maintenance: { endpoint: /var/lib/ccsd/pg/template1, socket: 5432 } # the admin role's broker on template1
    staging: { endpoint: /var/lib/ccsd/pg/restore, socket: 5432 } # on melt_restore
    scratch: { endpoint: /var/lib/ccsd/pg/verify, socket: 5432 } # on melt_verify; only a backup's check needs it
```

- The database service has a `pg` health check. The snapshot connects as the user, to the database, that check names, so that role must read every table and create databases: the admin role the seed job uses.
- **Through brokers, the default** (feature `melt-snapshot-through-ccsd-broker`, `docs/decisions.md` 2026-11-06, ccsd ADR 0013 step 11). When the health check names `broker`, every tool reaches Postgres through the admin role's CCSD brokers and holds no password. A broker serves one role on one database, so each database the tools touch has its own: the health check's broker for the dump, `maintenance` on `template1` and `staging` on `melt_restore` for a restore, and `scratch` on `melt_verify` for a backup's check. A tool picks the broker by the database it needs, and a database no broker serves is refused by name, so no broker is asked for another database. The tool container gets the endpoint directories read-only at their own paths, a private network and no TCP port, and no password file, `.pgpass` or `PGPASSFILE` is written. The database may be on any network. Refused by name: brokers with a `password_secret` health check, a brokered health check without brokers, a missing `maintenance` or `staging`, two brokers on one socket (the health check's included), and brokers on the native provider. Before any change, `melt deploy` refuses a snapshot broker with no socket listening on it. Proven by `crates/melt-cli/tests/deploy_snapshot_broker.rs` (a snapshot, a failed migration and `melt deploy restore` through brokers, with no password or `.pgpass` file; a `melt deploy backup` whose check restores into `melt_verify` through `scratch` and drops it again, and the same backup refused by name without `scratch`; defeat run: the `.pgpass` file written again fails the same scan).
- **`password_secret` is refused by name** (feature `melt-snapshot-password-secret-refused-and-grant-run`, `docs/decisions.md` 2026-11-07). A snapshot of a database whose `pg` health check names `password_secret` is refused when the spec loads, with brokers or without them, on any network, and the snapshot code refuses it again before a tool runs. No snapshot tool reads a password, and no `.pgpass` file or `PGPASSFILE` is written by any path. The same database with no `snapshot:` section still deploys. Proven by `deploy::tests::a_legacy_snapshot_whose_health_check_names_password_secret_is_refused_by_name`, `deploy::snapshot::tests::a_legacy_snapshot_of_a_password_secret_health_check_is_refused_by_name`, and `crates/melt-cli/tests/deploy_postgres.rs` (its three snapshot tests run through brokers against real Postgres and the real broker; defeat run: the same guarded deploy with a `password_secret` health check exits 2 by name before anything starts).
- **A service user gets a dump broker of its own** (ccsd ADR 0013, step 13, `docs/decisions.md` 2026-11-07). A broker admits only its session's principal UID. When the database service names a `user`, the tools run as that user while the deployer runs the health check, so `brokers: dump: {endpoint, socket}` names the admin role's broker on the snapshot's database whose session is bound to the service user, and the dump goes through it, never through the health check's. The tool container is given the dump broker's endpoint, not the health check's. The other brokers the tools use are bound to the service user too. Refused by name: a service `user` with no `dump`, a `dump` that is the health check's broker, and a `dump` that shares a socket with another broker; before any change a deploy refuses a `dump` broker with nothing listening. Proven by `deploy::tests::a_service_user_needs_its_own_dump_broker_never_the_health_checks` and `deploy::snapshot::tests::with_a_dump_broker_the_dump_never_reaches_the_health_checks_broker`. `crates/melt-cli/tests/deploy_snapshot_root.rs` runs it on the root tier and needs root, so it has not run yet.
- Each guarded job waits for the database by `after`, directly or through another step, so the database is healthy when the snapshot is taken.
- The spec is refused (exit 2, before the host is touched) for an unknown field, a service that is not in the spec, a service without a `pg` health check, a `pg` health check that names `password_secret`, a `before` name that is not a job, a guarded job that does not wait for the database, and a relative `pg_bin`. On `provider: fastenv` the section takes native fields instead of the `pg` health check ("Native replacements"). The native fields without `provider: fastenv` are refused. The tool container is named `<service>-snapshot`, and a job or service of that name is refused.
- A spec without `snapshot` runs, logs and fingerprints as before. The section is in no service's fingerprint, so adding it redeploys nothing.

What a run does. Right before the first guarded job of the run, `melt deploy` runs `pg_dump -Fc` from the database service's image, as the service's user, with no network, into `<root>/deploy/snapshots/<label>/dump`. It reaches Postgres through the brokers' sockets alone, with no password and no `PGPASSFILE`. It then reads the dump back with `pg_restore --list` and checks its header. Only then does it write `snapshot.json` (label, release, service, database, image, guarded job, start and verified times in milliseconds, dump size and sha256). A label with a `snapshot.json` is a whole, verified snapshot. The label is `<release>-<UTC time as YYYYMMDDTHHMMSSZ>`, with `-2`, `-3` added if a label is taken. The run prints `snapshot <label>: taken before job <job>` and the restore command, and the line in `deployments.jsonl` for the run carries `"snapshot": "<label>"`. A run that took none writes the line it always did.

A snapshot that cannot be taken or checked stops the run as a failed job does: the job does not run, and the run exits 1. When no service has been started or replaced yet, no service changed. The partial directory is removed, so no label without a record is left. A guarded job that fails after the snapshot is reported with the label to restore.

`melt deploy restore <spec.yaml> <label>`:

1. Refuses, exit 2, a spec without `snapshot`, a label that names no snapshot (`no snapshot labeled <label>`), a snapshot of another service or database, and a dump whose size or sha256 differs from its record. The database service must be running and healthy.
2. Builds the snapshot in a new database, `melt_restore`, created from `template0` with the owner, encoding and locale of the current one, and runs `pg_restore --single-transaction --exit-on-error` into it.
3. Only once that has finished, drops the current database `WITH (FORCE)`, which ends its connections, and renames `melt_restore` to its name. A restore that fails before this step leaves the database as it found it, and exits 1.
4. Appends `outcome: restored` (or `restore-failed`) with the label to `deployments.jsonl`.

A restore returns the database alone. Images and configuration are what `melt deploy` of a release restores. The operator order after a failed migration is: restore the label the run printed, then `melt deploy` the release that matches that schema.

## Postgres as a workload

Built by `melt-deploy-postgres-workload` (19 October 2026), for Platform, which runs with Postgres beside it (`platform/docs/architecture.md`, "Running Platform on a host"). Test: `crates/melt-cli/tests/deploy_postgres.rs`, on the unprivileged tier as an ordinary user, with the image `testpg` pins.

The image's entry is `docker-entrypoint.sh`. It is written for a container that starts as root: it changes the owner of the data directory and switches to the `postgres` user with `gosu`. The unprivileged tier never starts as root and never switches users (owner decisions, 18 October 2026), and the image's `postgres` user is uid 999, which the invoking user is not. So the spec names the image's own programs and does the entrypoint's work in two steps:

1. A job runs `initdb` (an `entrypoint` override) into the service's volume (`volumes_of`), once (`skip_if_exists`). The superuser password comes from a mounted secret through `--pwfile`. `initdb` starts `postgres` through the image's `/bin/sh`, with the image's loader, as every program of the image does on this tier.
2. The service runs `postgres` (an `entrypoint` override) on that volume, on 127.0.0.1.

The service runs as the invoking user, which owns the volume. The image's `/etc/passwd`, which the path supervisor gives the service, names only the image's users, and `initdb` and `postgres` stop with "could not look up effective user ID" without an entry. The unprivileged launcher then supplies one with the image's `libnss_wrapper.so` (`plain::Image::service_identity`, the code `testpg` uses). No host file is read.

```yaml
release: db-1
runtime: { root: /home/me/melt, cgroup: /sys/fs/cgroup/melt }
jobs:
  - name: initdb
    image: registry-1.docker.io/library/postgres:16@sha256:<64 hex>
    entrypoint: [/usr/lib/postgresql/16/bin/initdb]
    args:
      [
        -D,
        /var/lib/postgresql/data,
        -U,
        postgres,
        --auth=scram-sha-256,
        -E,
        UTF8,
        --locale=C,
        --pwfile=/run/secrets/pgpass,
      ]
    network: host
    volumes_of: postgres
    volumes: { data: /var/lib/postgresql/data }
    skip_if_exists: /var/lib/postgresql/data/PG_VERSION
    secrets: { pgpass: /home/me/melt-secrets/pgpass }
services:
  - name: postgres
    image: registry-1.docker.io/library/postgres:16@sha256:<64 hex>
    entrypoint: [/usr/lib/postgresql/16/bin/postgres]
    args:
      [
        -D,
        /var/lib/postgresql/data,
        -c,
        listen_addresses=127.0.0.1,
        -p,
        "5432",
        -c,
        unix_socket_directories=,
        -c,
        dynamic_shared_memory_type=mmap,
      ]
    network: host
    volumes: { data: /var/lib/postgresql/data }
    health: { kind: tcp, port: 5432, deadline_secs: 120 }
```

- `unix_socket_directories=` turns the Unix socket off. A socket path is not translated on this tier ("What still escapes" in `runtime-unprivileged.md`), and Landlock does not limit Unix sockets.
- `dynamic_shared_memory_type=mmap` keeps dynamic shared memory in the data directory. `/dev/shm` is not open to the service.
- A `tcp` health check passes once the port accepts, a moment before the server accepts queries (`57P03`, "starting up"). A `pg` health check waits for a real login.
- Platform's own deploy test (`platform/tests/deploy.rs`) still runs Postgres through `testpg`, beside the deployed edge.

## Database passwords

Feature `melt-deploy-db-password-via-lease`. Code: `DatabaseSpec`, `DbCredentials` and `refuse_database_credentials` in `crates/melt-cli/src/deploy.rs`, `crates/melt-cli/src/init_host.rs`, and the vault calls of `crates/melt-cred/src/ccsd.rs`. The opt-in's delivery on the native provider: feature `melt-deploy-accepts-env-opt-in`, `EnvOptIn` in `crates/melt-cli/src/native_deploy.rs`. Decision: the owner decisions of 6 November 2026, "passwords always come from credential managers. ccsd is our inhouse one." and "ideally we always use brokers. CCSD users have the option of having an environment variable be set up in the container, but that is a lower security option." (`docs/decisions.md`).

A database password never reaches a workload through a file, a mount or an environment variable the spec sets. CCSD holds it. A workload names its database in a `database` block, and `melt deploy` sets the `MELT_DB_*` settings `melt-pg` reads (`docs/design/pg.md`, "Connection settings"). None of them is a password.

```yaml
jobs:
  - name: seed
    database: { role: postgres, name: superfield_app, endpoint: /var/lib/ccsd/app/pg/seed, socket: 5432 }
services:
  - name: server
    database: { role: app_rw, name: superfield_app, endpoint: /var/lib/ccsd/app/pg/server, socket: 5432 }
  - name: reports # the lower-security opt-in, named in the spec
    database: { role: analytics_w, name: superfield_analytics, credentials: ccsd-env-lower-security, host: 127.0.0.1, port: 5432, ccsd_socket: /run/ccsd/core.sock }
```

**The broker, the default** (`credentials: ccsd-broker`, or no `credentials`). `endpoint` is the directory of the workload's own CCSD Postgres broker socket, `<endpoint>/.s.PGSQL.<socket>` (ccsd ADR 0013). `socket` is the number in that name, and it is required. It opens no TCP port. `melt deploy`:

- sets `MELT_DB_CREDENTIALS=ccsd-broker`, `MELT_DB_HOST=<endpoint>`, `MELT_DB_PORT=<socket>`, `MELT_DB_USER=<role>` and `MELT_DB_NAME=<name>`;
- mounts that one endpoint directory, read-only, at its own path. The unprivileged tier does not translate a socket path, so the workload dials the host path on every tier. Connecting to a socket on a read-only mount works;
- refuses, before any change, a broker endpoint with no socket listening on it (`no CCSD Postgres broker listens at <path>`). `melt deploy plan` refuses it too.

**On the native provider** (feature `melt-deploy-native-provider-broker-database-entry`, 12 November 2026). The provider mounts provider volumes, never a host directory. So a broker entry names `volume`, the provider volume the operator registered over the entry's `endpoint` directory, as the snapshot's `broker_volume` does ("Native replacements"):

```yaml
services:
  - name: api
    databases:
      - { role: app_rw, name: superfield_app, endpoint: /var/lib/ccsd/app/pg/api, socket: 5432, volume: pg-api }
      - { role: audit_w, name: superfield_audit, endpoint: /var/lib/ccsd/app/pg/api-audit, socket: 5432, volume: pg-api-audit, env_prefix: AUDIT_ }
```

- The workload mounts each entry's volume read-only at `endpoint`, so its `MELT_DB_*` settings are the ones the legacy launcher sets, `MELT_DB_HOST=<endpoint>` included. Two entries whose sockets share a directory get one mount. Its `credentials.mode` stays `none`: the broker reads the workload's kernel UID and logs in for it. The workload holds no password.
- The mapped spec carries only volume names, paths and the settings, so neither the provider's journal nor the deployment record (`<root>/native/<deployment>.json`) holds a credential.
- Before any change, `melt deploy` and `melt deploy plan` refuse an endpoint directory that holds anything but sockets, and an entry whose socket has no broker listening. `melt deploy plan` prints each mapping as `<workload>: database <name> as role <role> through its CCSD broker: volume <volume> mounted read-only at <endpoint>, socket <n>, no password`, and changes nothing.
- Refused by name: a native broker entry with no `volume` (by the field `database.volume`), an endpoint inside one of the workload's own `volumes` paths (`database.endpoint`), one directory named with two volumes, one volume named over two directories, a broker volume that a workload also mounts writable in `volumes`, a broker volume that is the snapshot's `volume` or `broker_volume`, and `volume` on the legacy launcher, which mounts the directory itself. A scaled service with any `database` entry is refused by name, because a scaled replica reaches data through the queue API and holds no database credential ("Worker scaling").

The workload connects with no password. The broker reads the workload's kernel UID, asks CCSD core for every connection, and authenticates to Postgres itself. The role password stays in CCSD and the broker.

**Each workload its own endpoint.** Two workloads that name the same endpoint are refused at parse time. A workload's environment names only its own endpoint, and only that directory is mounted into it. The broker serves exactly one role and one database and refuses a startup that names another. CCSD core refuses the password when its policy does not allow that workload's UID the broker's path. On the unprivileged tier a workload can still dial another endpoint's socket by its host path, because Landlock does not confine Unix sockets. Core's check of the kernel UID is then the boundary, and on a host where every workload runs as one UID nothing separates them.

**One broker per role** (feature `melt-deploy-multiple-database-brokers`, 7 November 2026). A broker serves one role on one database (ccsd ADR 0013). A workload that writes as two roles names a `databases` list instead of a `database` block, one entry per role. A `database` block is the one-entry case of `databases`: the same settings, mounts and fingerprint, so a spec that moves from one to the other does not redeploy. Each entry takes the fields of a `database` block and an optional `env_prefix`.

```yaml
services:
  - name: server # writes the app database as app_rw and the audit log as audit_w (melt-data's AuditLog)
    databases:
      - { role: app_rw, name: superfield_app, endpoint: /var/lib/ccsd/app/pg/server, socket: 5432 }
      - { role: audit_w, name: superfield_audit, endpoint: /var/lib/ccsd/app/pg/server-audit, socket: 5432, env_prefix: AUDIT_ }
```

- Each entry sets its own five settings with `env_prefix` put before each key: here `MELT_DB_HOST` and the rest for app_rw, and `AUDIT_MELT_DB_HOST`, `AUDIT_MELT_DB_PORT`, `AUDIT_MELT_DB_USER`, `AUDIT_MELT_DB_NAME` and `AUDIT_MELT_DB_CREDENTIALS` for audit_w. None is a password. An entry with no `env_prefix` sets the plain keys, and at most one entry may. An `env_prefix` is 1 to 32 of `A-Z`, `0-9` and `_`, starts with a letter and ends with `_`.
- The workload reads each role's keys with the prefix taken off, so `melt_pg::ConnectOptions::from_config` reads them unchanged: it builds a `melt_core::Config` from the keys of `melt_pg::CONFIG_KEYS` under the prefix, such as `Config::from_pairs(CONFIG_KEYS.iter().filter_map(|k| std::env::var(format!("AUDIT_{k}")).ok().map(|v| (*k, v))))`, and hands the audit pool those options. melt-pg reads no prefix itself: one reader of the keys stays the rule (`docs/design/pg.md`, "Connection settings").
- Each entry's endpoint is mounted read-only at its own path. Two entries whose sockets share a directory get one mount. Each is checked for a listener before any change, by `melt deploy` and `melt deploy plan`, and the refusal names the workload, the socket and the role.
- Refused by name at parse time: `database` and `databases` in one workload, an empty `databases` or one that is not a list, two entries with no `env_prefix`, one `env_prefix` twice, one endpoint socket twice in a workload (a broker serves one role on one database), a key an entry sets named in `env`, and any endpoint socket another workload names, as for a single block. The native provider maps a broker entry in a `databases` list as it maps a broker `database` block ("On the native provider" below), and refuses more than one opt-in entry in one workload.
- The operator starts one `ccsd-pg-broker` per entry, each for its own role and database, and CCSD's policy allows the workload's UID each broker's path.

Decided from canon with no owner question (the owner delegates technical calls), each the most conservative option: a prefix put before the existing keys rather than new key names, so melt-pg and every existing reader stay unchanged; an optional prefix with at most one plain entry, so the single block keeps its keys; one endpoint per entry, never shared inside a workload or across workloads, because a broker serves one role on one database; the lower-security opt-in in an entry treated as in a single block.

**The lower-security opt-in** (`credentials: ccsd-env-lower-security`, with `host`, `port` and `ccsd_socket`). Brokers stay the default: a spec that names no `credentials` gets the broker, and the opt-in is never chosen for it. The opt-in is lower security, because the workload holds the password and local denial cannot recall a copy. It is development-only: ccsd ADR 0008 is not amended (owner rule, 7 November 2026). CCSD sets `MELT_DB_PASSWORD` in the workload's environment at activation (ccsd ADR 0012, "Environment delivery"), and `melt deploy` sets the other four settings with `MELT_DB_CREDENTIALS=ccsd-env-lower-security`. The mode is named in the spec and in its settings, and it counts in the fingerprint. Only the native provider delivers it (feature `melt-deploy-accepts-env-opt-in`, 7 November 2026):

1. The workload maps to a version 1 spec with `credentials.mode: ccsd-proxy`, so fastenv holds it at its barrier until a CCSD receipt. Its `env` holds the four settings, never the password.
2. After `prepare` and before `activate`, `melt deploy` reads the prepared record with fastenv's `attest`. The deploy token's grant names the op `attest`. It prepares a CCSD session for that exact incarnation as its own UID (`SessionPrepare`, `Authorize` on `/melt/db-env/<role>` at Tier 0). It sends `WatcherSessionBindEnv` (ccsd wire type 72) for `MELT_DB_PASSWORD` from the static secret `/melt/db-env/<role>`, where `melt init-host --ccsd-env-lower-security` stores it. CCSD releases a static secret only to its owner, the session's principal, so `--owner-uid` names the UID that runs `melt deploy`. `ccsd_socket` names the CCSD daemon it sends both to.
3. CCSD's watcher reads the prepared record from fastenv itself and checks the intent against it. It releases the value under its typed policy and presents the receipt and the variable to fastenv as one `ActivationReceiptEnv` (type 71). CCSD answers `ControlOk`. The value never reaches `melt deploy`.
4. `activate` releases the barrier with the variable. The workload sees it only then.

The operator's CCSD policy has two rules for each opted-in role. One allows `Authorize` on `/melt/db-env/<role>` at Tier 0 for the deploy's UID: the activation session. The other allows `Release` on the same path at Tier 0 with the `Environment` delivery mode named: the opt-in. The profile rule is CCSD's own. CCSD refuses a release unless its applied policy is a Development profile (`DevelopmentOnly`). `melt deploy` reports that refusal by name, stops the exact prepared incarnation, which ran no code, and fails the run. Melt reads no profile of its own: CCSD owns the policy (runtime chapter 7), and no wire message reports its profile. So the refusal comes after the prepare and before any activate. Refused by name on the native provider, before any change: an opt-in with no `ccsd_socket`, an opt-in on a workload whose `credentials.mode` is not `ccsd-proxy`, an opt-in on a scaled service, whose replicas the scheduler loop starts without a CCSD bind, and two opt-in entries in one workload's `databases`. An opt-in entry with an `env_prefix` gets its variable under that prefix, such as `AUDIT_MELT_DB_PASSWORD`. The legacy launcher refuses the opt-in by name, in `melt deploy` and `melt deploy plan`, before any change: it has no activation barrier.

**Refused by name.** `MELT_DB_PASSWORD_FILE` in any workload's `env`. Any of `MELT_DB_CREDENTIALS`, `MELT_DB_HOST`, `MELT_DB_PORT`, `MELT_DB_USER` and `MELT_DB_NAME` in the `env` of a workload with a `database` block, because `melt deploy` sets them. A `credentials` value other than the two modes. An endpoint that is relative, under `/run/secrets`, or whose socket path is longer than 107 bytes. A relative `ccsd_socket`. A broker entry on the native provider with no `volume`, and the other native refusals under "On the native provider". A scaled service with a `database` entry. The opt-in on the legacy launcher. The `databases` refusals are listed under "One broker per role".

**Storing the passwords.** `melt init-host --ccsd-socket PATH --owner-uid UID --admin-broker DB=ENDPOINT:SOCKET...` stores every application role password in CCSD for the workload UID `UID`, as a CCSD administrator. By default each is a Tier 1 vault entry at `/melt/db/<role>` for the broker of provider `melt-pg` (`--provider` names another). With `--ccsd-env-lower-security` each is a static secret at `/melt/db-env/<role>` (ccsd ADR 0012). The vault is created when it does not exist. The only file it writes is the KMS key file. Each role is proven before anything is stored, and an unreachable or refusing CCSD stores nothing more and writes no file.

**How init-host reaches Postgres** (feature `melt-init-host-through-admin-brokers`, `docs/decisions.md` 2026-11-07, ccsd ADR 0013 step 11). Only as the admin role, through that role's CCSD brokers, one per database it touches: one `--admin-broker <database>=<endpoint>:<socket>` for the admin's own database (`--database`, `postgres` by default) and one for each role's database (`superfield_app`, `superfield_analytics`, `superfield_audit`). The socket number follows the last `:`. It takes no server address, and `--host` and `--port` are refused by name. It never reads the admin password and never imports it into CCSD: standard input holds the recovery phrase alone, or nothing with `--generate`, and anything more is refused unread. A role's password reaches Postgres only as its SCRAM-SHA-256 verifier, and the proof runs through the admin's own broker: `pg_authid` holds exactly that verifier, the role may log in, and it may connect to its own database. Refused by name before any change: a database with no broker, a broker for a database init-host does not touch, a relative endpoint, socket number 0, a socket path over 107 bytes, two databases on one socket, and a broker with nothing listening. Code: `AdminBrokers` in `crates/melt-cli/src/init_host.rs`, and `run_through` in `crates/melt-data/src/init.rs`.

**What the operator still does by hand.** The operator applies the CCSD policy with `ccsd-ctl policy apply` and binds a session for each workload with `ccsd-ctl session bind`, as CCSD's administrator (feature `ccsd-operator-cli`, ccsd architecture, "The operator's command"). CCSD's daemon does not start or supervise a broker (ccsd ADR 0013, "Not implemented"), so the operator starts `ccsd-pg-broker` on each endpoint with the flags `session bind` printed, before `melt deploy`. A bound session lasts at most 60 seconds unless renewed, and nothing renews it until CCSD's lifecycle watcher does. So a broker serves a long-running service for that long only, today.

**The one password file left.** The Postgres server's own admin password, which the `initdb` job reads with `--pwfile` and a `pg` health check reads through `password_secret`. It belongs to the database server, not to an app workload. Decided 6 November 2026 (`docs/decisions.md`, feature `melt-postgres-admin-password-via-ccsd`): it goes too. CCSD releases only a SCRAM-SHA-256 verifier of the admin password to `initdb` (ccsd ADR 0013, step 10, wire types 68 and 69), and the health check and snapshot connect through the admin role's CCSD brokers. Built: a job's `scram_verifier: {ccsd_socket, path}` makes `melt deploy` ask CCSD, as its own UID, for a verifier of the vault entry `path` when the job runs (a skipped `initdb` never asks). The verifier goes into the job's environment as `MELT_PG_ADMIN_VERIFIER` and nowhere else: not the spec, not a record, not a file. The job's shell drops the variable and pipes the verifier to `initdb --pwfile=/dev/stdin`. A spec cannot set that variable, and a service cannot name `scram_verifier`, on either provider. On the native provider (feature `melt-deploy-native-provider-scram-verifier`, 13 November 2026) the verifier is delivered at activation, never in the job's spec: fastenv writes a wire spec, environment included, to its `specs/` directory, and melt's native release record keeps it, so the verifier cannot ride there. A `scram_verifier` job maps to `ccsd-proxy`, so fastenv holds it at its barrier until CCSD's receipt; another credential mode is refused by field, and so is a job that also names `ccsd-env-lower-security`, because one incarnation gets one bind. Between the job's prepare and its activate, `melt deploy` reads the prepared record with fastenv's `attest`, prepares a CCSD session for that exact incarnation as its own UID on `path` at Tier 1, and sends `WatcherSessionBindScramVerifier` (ccsd wire type 75, ADR 0013 step 10, "At activation") for `MELT_PG_ADMIN_VERIFIER`. CCSD's watcher presents the receipt and the verifier to fastenv as one type 71, and fastenv sets the variable only in that incarnation's barrier release. `melt deploy` gets `ControlOk`, never the verifier, so no wire spec, release record, file or report line holds it. It asks only when the job is prepared, so a `run_once` job the deployment record shows ran never reaches CCSD. The CCSD policy needs two rules for the deploying UID, `path` and Tier 1: an `Allow` for `Authorize` with `ccsd-proxy` and a local lifetime bound (the session prepare), and an `Allow` for `Release` naming `scram-verifier`. A refusal names the step and CCSD's reason, and the held job never runs. A `pg` health check with `broker: {endpoint, socket}` logs in through the admin role's broker, so it reads no file. Before any change, a deploy refuses by name a `scram_verifier` whose CCSD socket is not there and a health `broker` that nothing serves. The administrator imports the admin password into CCSD before the first deploy with the shipped `ccsd-ctl vault import` (feature `ccsd-ctl-imports-admin-password`, ccsd architecture, "The operator's command"): a Tier 1 entry of `melt-pg` at `/melt/db/postgres`, owned by the UID that runs `melt deploy`, read once from a prompt or standard input and never an argument, a file or an environment variable. The administrator then starts the admin role's broker. `melt new`'s specs use both, so the scaffold mounts no password file (`docs/design/new.md`, "The deploy spec"). Proven by `melt/crates/melt-cli/tests/deploy_admin_verifier.rs`. The snapshot through brokers is built on the legacy launcher, one admin broker per database ("Snapshot before a migration", feature `melt-snapshot-through-ccsd-broker`). The native provider's snapshot goes through brokers at fixture level, and `password_secret` is refused by name for every snapshot, legacy and native (feature `melt-snapshot-password-secret-refused-and-grant-run`); a `pg` health check with no snapshot may still name it. `melt init-host` reaches the server through the admin role's brokers, one per database, and reads no admin password (feature `melt-init-host-through-admin-brokers`, "How init-host reaches Postgres" above). Platform reads its database settings through melt-pg and reaches Postgres through its broker, and its deploy test harness keeps no password file (feature `platform-db-password-via-ccsd-broker`, `platform/docs/architecture.md`, "Running Platform on a host").

| Request | Outcome | Evidence |
| --- | --- | --- |
| `melt init-host` stores every role password in CCSD and writes no password file; a defeat run shows the file scan finds a written password | Built, advisory, with a defeat run | `a_phrase_creates_working_roles_through_admin_brokers_and_stores_every_role_password_in_ccsd_never_in_a_file`, `defeat_run_a_password_written_to_a_file_is_found_by_the_scan`, `the_lower_security_opt_in_stores_static_secrets_at_their_own_paths` (`init_host.rs`), against core behind its daemon socket |
| `melt init-host` reaches Postgres only through the admin role's brokers, one per database, with no admin password on standard input; only the admin database's broker is refused by name before any role is made | Built, advisory, unprivileged tier, one UID, with a defeat run | `the_command_line_initialises_through_admin_brokers_and_shows_a_generated_phrase_once_only_on_success`, `wrong_admin_broker_settings_are_refused_by_name_before_any_change`, `defeat_run_only_the_admin_database_broker_is_refused_by_name_before_any_role_is_created` (`init_host.rs`), against real Postgres and the real broker |
| Parse, settings, mount and refusals of `database` | Built | `a_database_block_gives_the_workload_its_broker_endpoint_and_no_password`, `a_password_file_and_the_settings_deploy_owns_are_refused_by_name`, `two_workloads_never_share_a_broker_endpoint_and_the_native_provider_mounts_each` (`deploy.rs`) |
| The native provider mounts each broker entry's provider volume read-only at its endpoint, with the legacy settings and no password; `melt deploy plan` shows the mapping and changes nothing; the refusals by name | Built | `a_native_api_with_two_broker_entries_mounts_each_endpoint_read_only_with_the_broker_settings_and_no_password`, `a_native_plan_shows_the_broker_mapping_and_changes_nothing`, `a_broker_entry_the_native_provider_cannot_mount_is_refused_by_name` (`native_deploy/broker_entry_tests.rs`) |
| A native workload deployed against the provider double connects through its real CCSD broker and runs one query; neither the provider's spec nor any file holds the password | Built, advisory: the provider double (`FixtureProvider`) plays the mount, the test plays the workload, one UID | `a_native_workload_connects_through_its_broker_volume_and_runs_one_query` (`native_deploy/broker_entry_tests.rs`, with `melt_test::ccsd::BrokeredPg`) |
| Defeat run: the broker mount dropped from the mapping | The same mapping check fails | `defeat_run_dropping_the_broker_mount_fails_the_mapping_check` |
| The opt-in named, and refused by name on the legacy launcher before any change | Built | `the_lower_security_opt_in_is_named_in_the_spec_and_refused_before_any_change_with_the_reason` |
| The native provider maps the opt-in as `ccsd-proxy` with its settings and no password, and refuses by field an opt-in it cannot bind | Built | `the_native_provider_maps_the_opt_in_as_ccsd_proxy_with_its_settings_and_no_password`, `an_opt_in_the_native_provider_cannot_bind_is_refused_by_field` (`native_deploy/env_opt_in_tests.rs`) |
| An opted-in workload in a Development profile gets its variable through `WatcherSessionBindEnv` between prepare and activate, and sees it only after activation; no report, record, store or state file holds it | Built, advisory: fixture cgroup host, the installed fastenv-ns, one UID | `an_opted_in_workload_in_a_development_profile_sees_its_variable_only_after_activation` |
| A non-development profile refused by name; the held job never runs | Built, advisory. CCSD core cannot apply `Team` without quorum today, so the daemon's watcher answers the fault core gives under it, `Runtime(DevelopmentOnly)`; the daemon, its reply and `melt deploy` are real | `a_production_profile_is_refused_by_name_and_the_held_job_never_runs` |
| Defeat run: the release sent before prepare, with the spec at create | The same before-activation check fails: fastenv's state holds the value before activation | `defeat_run_a_release_sent_before_prepare_fails_the_before_activation_check` |
| A native `scram_verifier` job maps to `ccsd-proxy` with no verifier in its spec; another credential mode, the opt-in on the same job, the variable in `env` and `scram_verifier` on a service are refused by name; a missing CCSD socket is refused before any change by `melt deploy` and `melt deploy plan` | Built | `a_native_job_with_scram_verifier_maps_as_ccsd_proxy_and_its_spec_holds_no_verifier`, `a_native_scram_verifier_job_the_provider_cannot_bind_is_refused_by_field`, `a_native_scram_verifier_job_whose_ccsd_socket_is_missing_is_refused_before_any_change` (`native_deploy/scram_verifier_tests.rs`) |
| A native `initdb` gets the verifier through `WatcherSessionBindScramVerifier` between prepare and activate and sees it only after activation; no report, release record, fastenv state or CCSD store file holds a verifier or the password; a redeploy skips the `run_once` job and never reaches CCSD | Built, advisory: fixture cgroup host, the installed fastenv-ns, the domain watchdog on a thread of the test process, one UID; the skipped run's CCSD is a counting listener | `a_native_initdb_sees_the_verifier_only_after_activation_and_no_record_file_or_line_holds_it` |
| Defeat run: the verifier asked for over the socket and put in the wire spec | The same scan names melt's release record | `defeat_run_a_verifier_put_in_the_wire_spec_fails_the_no_copy_scan` |
| A broker endpoint with no listener refused | Built | `a_broker_endpoint_that_nothing_serves_is_refused_and_a_listening_one_passes` |
| A deployed job connects as its role through its own broker; no env, mount or file holds a password | Built, advisory, unprivileged tier, one UID | `a_workload_connects_through_its_ccsd_broker_and_no_env_mount_or_file_holds_a_password` (`tests/deploy_db_broker.rs`) |
| A workload whose CCSD policy names another role is refused | Built, advisory | `a_workload_whose_policy_names_another_role_is_refused` |
| Defeat run: the password file mounted again | The same no-secret scan fails | `defeat_run_mounting_the_password_file_again_fails_the_no_secret_scan` |
| One workload, two roles, two brokers: a `databases` list mounts and listener-checks each endpoint and sets each entry's keys under its `env_prefix`; the single block is the one-entry case | Built | `a_databases_list_gives_each_role_its_own_broker_endpoint_and_its_own_prefixed_keys`, `a_databases_list_that_is_ambiguous_or_shares_a_broker_is_refused_by_name` (`deploy.rs`) |
| A deployed job writes as app_rw and audit_w through two brokers; `ConnectOptions::from_config` reads each prefix's keys; no env, mount or file holds either password | Built, advisory, unprivileged tier, one UID | `a_workload_reaches_two_databases_as_two_roles_through_two_brokers_with_no_password_anywhere` (`tests/deploy_db_broker.rs`, with `melt_test::ccsd::BrokeredPg`) |
| Defeat runs: a second workload naming the same endpoint; a missing listener on the second endpoint | Refused by name before any change | `defeat_run_a_second_workload_naming_the_same_endpoint_is_refused_by_name`, `defeat_run_a_missing_listener_on_the_second_endpoint_is_refused_before_any_change` (`tests/deploy_db_broker.rs` and `deploy.rs`), `defeat_run_a_second_workload_naming_another_workloads_second_endpoint_is_refused_by_name` (`deploy.rs`) |
| The scaffold names no password file | Built | `the_deploy_spec_gives_each_database_workload_its_own_broker_endpoint_and_no_password_file` (`new.rs`) |
| A long-running service through a broker past 60 seconds; core, broker and workload as separate UIDs; the opt-in on a protected grant runner or on a scaled service | Not built | See "What the operator still does by hand" and the opt-in above |

Tier observed: advisory, the developer host. In `tests/deploy_db_broker.rs` the test process stands in for what nothing does yet: it binds the CCSD session and runs the broker in its own process, and it is administrator, broker and workload principal at once.

## One run

1. Parse and check the spec. Open the runtime. Make sure every image is in its store, verified by digest: imported from its `layout`, or pulled from its registry over TLS that trusts the host's CA bundle (`SSL_CERT_FILE` or the usual paths).
2. Copy the secrets and make the volumes. Work out each service's fingerprint: a hash of its whole configuration and of each secret's contents. A service changed when its fingerprint is not the one recorded for the last release, or when it does not run healthy on its digest. If nothing changed, the run ends here with "nothing to change". It starts no job, writes no record, and touches no container. This is how the same release twice changes nothing, and how a service that died is repaired by running its release again.
3. Run each job to the end. With `snapshot`, the first guarded job is preceded by a labeled snapshot of the database, and a snapshot that cannot be taken stops the run like a failed job ("Snapshot before a migration"). A job that fails or runs too long stops the run. With no `after`, every job runs before any service changes, so a failed job changes no service.
4. Roll out the changed services in order (the order of "Ordering: `after`"). A service on a private network or on the bridge starts beside the old one, and the old one keeps serving until the new one is healthy. On the bridge the peers keep resolving the service's name to the old container while the new one starts. Once the new one is healthy, the name moves to it, the old one keeps its links for half a second so a request already resolved can connect, and then it gets `SIGTERM`. A bad release never gets the name, so its rollback drops no request either. A service on the host network stops first, because the new container would fight the old one for its ports. On the unprivileged tier every service is on the host network, because the tier has no network namespace, so every replaced service stops first there.
5. Check every service again. If one failed to become healthy, or is unhealthy after the rollout, the run rolls back: each service it replaced is deployed again from the configuration recorded for the last release, and a service that was new in this release is stopped. The exit code is 1.
6. On success, write `<root>/deploy/current.json` (the release, and each service's fingerprint and spec entry) by atomic replace, and append a line to `<root>/deploy/deployments.jsonl`. Leave the containers running.

Neither file holds a secret.

## Building an image: `melt image build`

`melt image build --binary <static-binary> --out <layout-dir> [--assets <dir>] [--user <uid[:gid]>] [--env KEY=VALUE]...` packs one static ELF binary and a directory of web assets into a distroless OCI image layout, with no Docker, buildah, or root. It prints the layout path, the entrypoint, and the manifest digest. The deploy spec pins that digest and names the layout (`image: name@<digest>`, `layout: <layout-dir>`).

- One layer holds `/app/<binary>`, the assets under `/app/web`, and a two-line `/etc/passwd` and `/etc/group`. There is no shell, libc, or package database. A dynamically linked binary (one with an interpreter) or a file that is not an ELF binary is refused.
- The config names a numeric user, `65532:65532` by default. Root (`0`, `root`, or a zero group) is refused before anything is written. A symbolic link among the assets is refused.
- The output is reproducible. Entries are sorted, owners are 0:0, times are 0, the gzip header has no time, and the config has no `created` field. The same binary, assets, user, and environment give the same digest. `crates/melt-cli/tests/image.rs` builds twice a second apart and compares.
- The image deploys on the unprivileged tier. That tier runs the service as the invoking user, so the image user is a label there and the usual weak-isolation warning applies (`docs/design/runtime-unprivileged.md`).
- The layer codec is `flate2` and `tar`, both inert, spec-bound imports (buy versus build, step 5). The layout writer is melt's own code over the layout `melt-runtime` reads.

## Operator order for a new host

`melt new` writes this order as `deploy/database.yaml`, `deploy/deploy.yaml` and `docs/deploy.md` (`docs/design/new.md`, "The deploy spec").

Every step is a shipped command (feature `ccsd-ctl-imports-admin-password`). No password is a file at any step.

1. Start CCSD with a store, the operator as its administrator and the broker's UID as the Postgres broker of provider `melt-pg`.
2. Import the Postgres admin password with `ccsd-ctl vault import --path /melt/db/postgres --owner-uid <operator UID> --tier 1 --provider melt-pg`. The value is read once, from a prompt with echo off or from standard input, so a generator can pipe it in and nobody sees it.
3. Apply the CCSD policy with `ccsd-ctl policy apply`: the workloads' UID may reach `/melt/db/postgres` and `/melt/db/app_rw` through a broker, the operator may reach `/melt/db/postgres` through a broker, and the operator may have a SCRAM verifier of `/melt/db/postgres` (delivery mode `scram-verifier`).
4. Bind a session for the operator with `ccsd-ctl session bind` and start the admin role's `ccsd-pg-broker` on the `postgres` database, for the health check.
5. `melt deploy` a spec with the database alone. `initdb` gets CCSD's verifier of the admin password through `scram_verifier`, and the `pg` health check logs in through the broker of step 4.
6. Start one admin broker per database `melt init-host` touches, then run `melt init-host --ccsd-socket PATH --owner-uid UID --admin-broker DB=ENDPOINT:SOCKET...` against that database. It creates the application roles through those brokers, stores every role password in CCSD, and writes the key file (`kms/master.keys`). It reads no admin password.
7. Bind a CCSD session for each workload with a `database` block with `ccsd-ctl session bind`, and start `ccsd-pg-broker` on its endpoint ("Database passwords", "What the operator still does by hand").
8. `melt deploy` the full spec. A job with `after: <database>` seeds the schema as the admin role through its own broker, once the database is healthy in the same run. Each service reaches Postgres through its own broker endpoint. The database is unchanged, so it is left alone.

## Scheduled backup

Built by `melt-scheduled-db-backup-task` (5 November 2026). Hosted end to end, and run on the native provider, by `melt-scheduled-backup-hosting-and-native` (5 November 2026). Code: `crates/melt-cli/src/deploy/backup.rs`, `snapshot::take_kind` in `crates/melt-cli/src/deploy/snapshot.rs`, `native_deploy::backup` and `native_deploy::backup_worker` in `crates/melt-cli/src/native_deploy.rs`, `DB_BACKUP_JOB_TYPE` and `run_sweep_loop_with_clock` in `crates/melt-queue/src/schedules.rs`, and `WorkerApiServer::bind_with_schedule_sweep` in `crates/melt-queue/src/api.rs`. Tests: the `deploy::backup::tests` unit tests in `melt-cli`, on real Postgres, and `the_hosted_sweep_fires_a_window_once_its_clock_passes_it` in `crates/melt-queue/tests/schedules.rs`.

The task. A backup is a task of job type `melt.db_backup` (`melt_queue::schedules::DB_BACKUP_JOB_TYPE`). A `cron_schedules` row with that job type fires one per window ("Recurring schedules" in `docs/design/scheduler.md`). The row is data a person writes through the schedule API, so `melt deploy` still creates no schedule. Its payload template is `{}`: the spec names the database. The worker that claims the task runs `BackupHandler`, which runs the backup for the spec it was given, with the native provider's tool runner. A task of another job type is refused as terminal.

Who runs it. Two processes of a deployed app, with no test code in the path:

- The API server fires the row. An API server that binds with `WorkerApiServer::bind_with_schedule_sweep(addr, identity, trust, handler, interval, clock)` runs the schedule sweep for as long as it lives, one tick every `interval`, and stops it when it is dropped. Every real caller passes `melt_queue::schedules::wall_clock`. A zero interval, or one above an hour, is refused and nothing is bound.
- The worker process runs the backup. `backup::host` is the worker loop: the real `melt_worker::Worker` claims through the API server and hands each task to `backup::Handlers`, which route `melt.db_backup` to `BackupHandler`. A task whose job type no handler serves fails as terminal with `no handler for job type <type> is hosted by this worker`, so it goes `dead` and is alerted on. `melt deploy backup-worker <spec.yaml>` runs this loop for a native spec, with provider jobs as the tools. It reads its worker settings with `WorkerConfig::from_config` (`MELT_AGENT_TYPE`, `MELT_WORKER_ID`, `MELT_INCARNATION_ID` and the rest, and it refuses any database setting) and reaches the API server over mutual-TLS QUIC with `MELT_WORKER_API_ADDR`, `MELT_WORKER_TENANT`, `MELT_WORKER_CERT_PATH`, `MELT_WORKER_KEY_PATH` and `MELT_WORKER_CA_PATH`, and `MELT_WORKER_API_NAME` (`localhost` by default). The API server must enroll the worker's certificate for that tenant, agent type, worker ID and incarnation. The legacy launcher has no backup worker: a legacy spec is refused by name.

How an app configures it.

1. The spec's `snapshot` section names the database, and `keep_backups` sets the retention (1 to 1000, 7 by default). On the native provider the section carries the native fields ("Native replacements").
2. The app runs `melt deploy backup-worker <spec.yaml>` as a worker process of an agent type, say `melt_ops`, with the settings above.
3. The app's API server binds with `bind_with_schedule_sweep`.
4. A person with the right to write schedules creates the row through the app's schedule endpoint, which calls `Queue::create_schedule` with job type `melt.db_backup`, the worker's agent type, payload `{}`, a `cron_expr` such as `daily 03:00` or `every 21600s`, and a `timezone` such as `UTC`. The row carries that person as `created_by`, and so does every backup task it fires.

`melt deploy backup <spec.yaml>` takes one backup now with the same code. On the native provider it first asks the provider whether the database service runs and is healthy, and refuses with `backup needs <service> running and healthy. Deploy the spec first` when it is not.

What a backup does. It takes a labeled snapshot with the code of the snapshot before a migration: the same `pg_dump -Fc`, the same read-back with `pg_restore --list` and header check, the same brokers with no password, and the same directory under the snapshots directory. Before it writes `snapshot.json`, it restores the dump into the scratch database `melt_verify` through the `scratch` broker, created from `template0`, with `pg_restore --single-transaction --exit-on-error`, and drops that database again whether the restore worked or not. The label is `<release>-backup-<UTC time as YYYYMMDDTHHMMSSZ>`. The record carries `kind: backup` and `restored_into`, the scratch database's name. The snapshot before a migration now writes `kind: pre-migration`. A backup restores with `melt deploy restore`, as any labeled snapshot does.

Retention. After a backup is taken, the snapshots whose record says `kind: backup` are sorted newest first by start time, and every one past `keep_backups` is removed. A snapshot of any other kind, a record with no `kind` (written before backups existed), and a directory without a record are never counted or removed. So a snapshot before a migration stays until an operator removes it.

A failed backup. The partial directory is removed, as for the snapshot before a migration, and the retention does not run, so the backups already kept stay. Every run, taken or failed, appends one line to `<snapshots directory>/backups.jsonl` (`at_ms`, `outcome` `taken` or `failed`, the label and removed labels, or the error). The handler fails the task as terminal, so it goes `dead` with the error as `last_error`, and the `task_queue_dead_total` alert counts it (TQ-C-003). Nothing waits on a backup: a deploy never runs one, other tasks of the agent type are claimed as before, and the next window fires a new task. This follows the rule "A failed backup never interrupts work" (`docs/engineering-strategy.md`, "Rules that keep the loop honest"), applied to the database.

| Claim | Test |
| --- | --- |
| A cron row fires the task, and a verified labeled snapshot appears | `a_cron_row_fires_the_backup_task_and_a_verified_labeled_snapshot_appears` |
| The API server's sweep and the real worker loop take a verified backup once a fixed clock passes one period, with no test code in the path | `a_hosted_worker_and_the_api_server_sweep_take_a_scheduled_verified_backup`, defeat run `defeat_a_worker_without_the_backup_handler_takes_no_backup` |
| The hosted sweep reads its clock: nothing before the window, one task after it | `the_hosted_sweep_fires_a_window_once_its_clock_passes_it` (melt-queue) |
| `melt deploy backup` on a native spec takes a verified backup with provider jobs as its tools | `melt_deploy_backup_on_a_native_spec_takes_a_verified_backup`, defeat run `defeat_without_the_native_branch_a_native_spec_is_refused_and_no_backup_appears` |
| A dump that does not restore fails the backup, which is recorded, goes dead, and blocks no other task or the next window | `a_corrupt_dump_fails_the_backup_which_is_recorded_alerts_and_blocks_nothing`, defeat run `defeat_a_backup_without_the_restore_check_keeps_a_corrupt_dump` |
| After N+2 runs exactly N backups remain, and the snapshot before a migration survives | `retention_keeps_the_newest_n_backups_and_never_a_pre_migration_snapshot`, defeat run `defeat_a_retention_that_ignores_the_kind_removes_the_pre_migration_snapshot` |
| `keep_backups` defaults to 7 and is bounded | `keep_backups_defaults_to_seven_and_is_bounded` |

The tier each path was observed at. All evidence is advisory. One path ran native jobs on a real fastenv server: the typical app profile, on the developer host on 6 November 2026, at commit `ecd01508`, tier `RealAdvisory` ("The typical app profile on the native provider"). This host's AppArmor grant covers the installed `/usr/local/libexec/fastenv/fastenv-ns`, and the throwaway server starts with it. Every other path below is advisory against a fixture provider or a double.

| Path | Tier observed | What was real, and what was not |
| --- | --- | --- |
| The API server's sweep firing the row | Developer host, rootless Postgres | The `cron_schedules` row, the sweep thread `bind_with_schedule_sweep` starts and the `task_queue` row are real, on the real queue schema. The clock is a fixed clock the test advances, so no wall-clock window passed. |
| The worker loop hosting `BackupHandler` | Developer host, rootless Postgres, in one test process | The `WorkerApiServer` on mutual-TLS QUIC, the worker's registration and claim, and `melt_worker::Worker` are real. The worker loop runs on a thread of the test process, not as a deployed process. The tool runner plays the native provider: it runs the pinned Postgres image's own `pg_dump`, `pg_restore` and `psql` as plain processes, so the dump, check and restore are real. The worker certificate is issued and enrolled by the test. |
| `melt deploy backup` on a native spec | Fixture provider (`native_job_fixture`) on a unix socket, rootless Postgres | The command line, the provider wire protocol, the deploy before it, the health check and one provider job per tool are real. The fixture's operator thread runs each tool job's command as a real Postgres program against the test cluster, so the snapshot is really verified. No container, image or fastenv server ran. |
| `melt deploy backup-worker` as a process, with its environment and certificate files | Not observed | No test starts the command. Its loop and handlers are the ones the end-to-end test runs. Its environment parsing and QUIC connection from files are not run by a test. |

Not run, and why. No API server process in this tree binds with `bind_with_schedule_sweep` yet: it is the call an app's API server makes. The off-host copy is out of scope.

## Limits

- `network: bridge` and `peers` are built for the root tier only. The unprivileged tier, which every ordinary user gets, refuses them, so there the services that talk to each other (the API edge and Postgres) still run on the host network, the database listens on 127.0.0.1 only, and a replaced service stops before its successor starts. A rootless bridge (`passt`, `slirp4netns`) is not built. The root-tier proof (`crates/melt-cli/tests/deploy_bridge.rs`) has not run on a root host yet, so DEPLOY-C-030, ENV-C-007, and WORKER-C-006 stay pending in the ledger. ENV-C-021 needs separate hosts as well (the single-host bullet below).
- Platform's Git worker is a child of the API edge, one image and one container. A separate worker workload needs a Platform change.
- A rollback restores images and configuration. It cannot undo what a new image did to a volume or to the database schema. A schema change goes through the seed job and the migration policy (`docs/engineering-plan.md`, M2). With `snapshot`, the operator returns the database to the snapshot taken before the seed job with `melt deploy restore` ("Snapshot before a migration"). The rollback never restores it on its own.
- The snapshot is a logical `pg_dump` of the one database the `pg` health check names, kept on the same host under `<root>/deploy/snapshots/`. Other databases of the cluster, roles, and database-level settings (`ALTER DATABASE ... SET`, grants on the database) are not in it. An ICU-locale database is restored with the libc locale of the current one. There is no off-host copy. A scheduled backup and its retention are built ("Scheduled backup"). The retention removes old backups only, so snapshots before a migration stay until an operator removes them. The label carries the release, and the spec has no environment name to add, so DEPLOY-C-034 stays pending in the ledger. On the native provider (`provider: fastenv`) the same code takes the snapshot with provider jobs as its tools, and a guarded job that fails restores it ("Native replacements").
- A secret that rotates changes the fingerprint, so the service is redeployed. A rollback to an older release reads the current secret files.
- A service the spec no longer names keeps running. `melt deploy stop` only stops services in the spec it is given.
- `melt deploy` creates no schedule. A `schedule` or `schedules` key is an unknown field and is refused before the host is touched. A recurring task is a `cron_schedules` row a person writes through the queue schedule API, fired by the API server's sweep with that person's identity (`docs/design/scheduler.md`, "Recurring schedules", blueprint TQ-P-006 and TQ-X-007).
- `melt deploy` is single host today (`docs/decisions.md`, 2026-11-04 "Melt stays single-host"). Rolling replace and worker scaling both act on one host. The direction for availability above one host is two or more frontend instances on separate `melt-runtime` hosts (ENV-C-021). It is not built, no plan feature builds it, and the owner has not yet chosen how it is built.
- Worker scaling is built for the native provider only ("Worker scaling"). Scheduled jobs are not built as deployment configuration. The labeled snapshot before a migration (M9) is built for the legacy launcher ("Snapshot before a migration") and for the native provider ("Native replacements"). The schedule, webhook and database-event adapters exist as a library (`melt-runtime/src/event_sources.rs`, `docs/design/scheduler.md` "Event sources"). Nothing in `melt deploy` configures or runs them: their syntax, timer, listener and secret storage are owned here and are not built.

## Exporting a deploy's telemetry

Feature `platform-customer-telemetry`. A spec may carry `telemetry: { collector: <url>, token_file: <absolute path> }`. `melt deploy` and `melt deploy stop` then turn on `Runtime::with_telemetry` with an `anomaly` exporter that posts OTLP JSON to the collector (`melt_telemetry::exporter::to_otlp`), so the lifecycle spans and the usage metrics of `docs/design/telemetry.md` reach it. The token is read from the file at run time and goes only in the `Authorization` header. The collector must be `https`, or `http` on a loopback host, so a token never crosses a network in the clear. The receiver (Platform's `/v1/telemetry`) decides tenant, project, deployment and incarnation from the token, so nothing in the spec is attribution. The end of a run waits at most 5 seconds for the collector, and a collector that is down never fails the run.

- `telemetry` with `provider: fastenv` is refused at parse time. The native provider builds no runtime telemetry for a deployment yet, so exporting would be a claim with nothing behind it.
- `melt deploy export-compose` refuses a spec with `telemetry`.
- Collector egress for a workload is not added by this section. A native workload names `collector` in its `egress`, as before.
- Evidence: the unit tests of `deploy.rs` and `melt-telemetry/src/exporter.rs`, and `platform/tests/customer_telemetry.rs`, which posts the exporter's rows to a running Platform. Advisory: no Docker daemon, grant host or real collector host exists in the sandbox, so a `melt deploy` run that ships spans from a launched workload is not observed.

## Provider and profile selection

Designed 25 October 2026 by feature `fastenv-general-runtime-design`. The Melt-side client is implemented by feature `melt-runtime-fastenv-provider` ("Native deployment client, as implemented" below). It is off unless a spec names `provider: fastenv`. A spec without `provider` runs on `melt-runtime`'s own launcher exactly as before, and that remains the default until a separate consumer cutover passes its evidence.

The target spec gains explicit selection fields. Unknown fields stay refused.

```yaml
provider: fastenv # fastenv or docker; no default is changed until the consumer passes its gate
tier: grant # the only native tier; trusted is rejected
services:
  - name: render
    profile: native-service # native-worker, native-agent-proxy, native-service, local-app, ci-isolated
    credentials: { mode: none } # none, file, or ccsd-proxy
    network: { egress: [queue-api], ingress: [] } # empty unless explicitly granted
```

- Preflight validates the whole spec against the provider's capabilities before any pull or process change. An unsupported field fails with its name, reason and missing capability.
- Collector egress is never added by a telemetry setting. The spec names `collector` in `egress` to get it.
- A rolling replacement reserves capacity for both generations. An exclusive-write volume needs the old writer stopped and detached first, so the record states the outage.
- `local-app` runs on the Docker provider only. A host-network Docker deployment makes no native confinement claim.
- The authoritative profile table is in `crates/fastenv/docs/service-seam.md`.
- Implemented spelling differs from the proposal in one place. `network` is already the legacy text field (`private`, `host`, `bridge`), so the native endpoint lists are the flat service fields `egress` and `ingress`, and `credentials` is `{ mode: ... }`.

## Native deployment client, as implemented

Feature `melt-runtime-fastenv-provider`. Code: `melt/crates/melt-runtime/src/native.rs` (the client), `melt/crates/melt-cli/src/native_deploy.rs` (spec mapping and the socket connection), `Spec::parse` in `deploy.rs` (the fields). Tests: `melt/crates/melt-runtime/tests/native_provider.rs` and the unit tests of `native_deploy.rs`.

The new spec fields, all optional, are `provider` (`fastenv`), `tier` (`grant`), a `fastenv` section (`socket`, `token_file`, `deployment`, all required with it), and per service `profile`, `credentials: { mode }`, `egress`, `ingress` and `rollback` (`code` or `data`). A native field without `provider: fastenv` is refused at parse time. `provider: docker` is refused: the Docker backend is a `local-app` subset of the fastenv library with no deploy wiring here. `tier: trusted`, any other tier, a tier without a provider and a provider without a tier are refused by name. There is no fallback from a refused native request to the legacy launcher.

What a native `melt deploy` does:

1. `native_deploy::desired` maps every job and service to a version 1 `ServiceSpec`. It names every field it cannot map, all at once, and changes nothing. A workload with no `limits.disk_mb` or `limits.cpu_millis` is refused here ("Native resource bounds"). A secret maps to a file at `/run/secrets/<name>`, mode 0400, with the host file's bytes ("The typical app profile on the native provider"). A job maps to a provider service that must exit 0 within `timeout_secs`, which is also its `wall_clock_secs`. A `layout` maps when `fastenv.registry` names the node registry it is imported into, and a job's `run_once` replaces `skip_if_exists` ("Native replacements"). A broker `database` entry maps to its `volume` mounted read-only at its `endpoint`, and the lower-security opt-in and a job's `scram_verifier` to `ccsd-proxy` ("Database passwords"). Unmapped today: `user`, `ports`, a `network` other than `private`, a health kind other than `tcp` and `http`, a job or service with no explicit `entrypoint` or `args`, and a job's `volumes_of` and `skip_if_exists`. `read_only_root` is not mapped and is not read.
2. `Deployer::preflight` reads the provider's capabilities and the observed services. It plans every action and admits every envelope the plan would send through `Capabilities::admit`, plus the client's own rules, before any pull, create or process change. It refuses provider or tier drift against the persisted record, a tier other than `grant`, and a `rollback: data` claim. A refusal names `services.<name>.<field>`, the reason and the missing capability.
3. `Deployer::reconcile` persists intent before every mutation in `<root>/native/<deployment>.json` (temp file, fsync, rename). A file's bytes never reach that record: it holds their sha256, and the bytes sit in `<root>/native/<deployment>.files/<sha256>`, mode 0400, in a 0700 directory, so a rollback can send them again. The record holds the provider, tier, session, a sequence, and per service the applied spec digest, generation, observed incarnation, phase, the previous spec for rollback and the pending intent. A request id is derived from the persisted session, the service and the sequence, so a retry after a crash sends the same request. The next run resolves a pending intent first through `operation`. An `unknown` outcome is never retried and blocks the run.
4. A service the provider has and the record lacks is drift and is refused, never adopted. A recorded generation that differs from the observed one is drift. A running, healthy service with the recorded digest is adopted with no mutation.
5. Every stop names the exact incarnation taken from the observation and waits for the provider to report it exited. A service name never stands in for an incarnation.
6. A new incarnation passes a health gate before the old one is stopped. A declared probe needs `healthy`. With no probe declared, `running` is reported as running with health not observed, never as healthy. A failed gate stops that exact incarnation and rolls back.
7. An exclusive-write volume (any volume not `read_only`) stops the old writer first and waits for it to exit. The record carries the outage until the new incarnation passes its gate.
8. Rollback restores the previous spec through a compare-and-swap `replace`, newest change first, and removes a service that was new in the release. It never rolls volume data back, and the report says so.

Capability and refusal outcomes of this client:

| Request                                          | Outcome                                                                                                                                             | Evidence                                                                 |
| ------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------ |
| Create, adopt, unhealthy replacement             | Implemented in the client. Run against a stateful double only                                                                                       | `native_provider.rs`, advisory                                           |
| Changed spec (`replace`) rollout and rollback    | Implemented in the client. Run against a double only. A provider without `replace` is refused `op:replace` by preflight before any stop. The real version 1 server serves `replace` since `fastenv-native-server-replace`; no rollout has run against it | `a_provider_without_replace_refuses_a_changed_spec_before_any_stop`      |
| Exclusive-volume handoff                         | Ordering implemented and run against a double that refuses a second writer                                                                          | `an_exclusive_volume_hands_off_with_the_old_writer_stopped_first`        |
| `LocalProvider` as the native target             | Refused by name before any change: it lists only `stop`, no tier and no profile                                                                     | `the_transitional_local_provider_is_refused_by_name_and_nothing_changes` |
| Provider or tier drift, `trusted`, `docker`      | Refused                                                                                                                                             | `selection_is_explicit_and_the_legacy_default_stays`, drift test         |
| Data rollback claim                              | Refused (`data-rollback`)                                                                                                                           | `a_data_rollback_claim_is_refused`                                       |
| `ccsd-proxy`, undeclared egress, unmapped fields | Refused by the shared `admit` or by the mapping, before any side effect                                                                             | preflight tests                                                          |
| Scheduler launcher over the native provider      | Built as `NativeLauncher` (`melt-runtime/src/scheduler_launcher.rs`), advisory against a double. Selected only by `scheduler_wiring::wire` for an explicit native selection. Legacy is refused there, never a fallback. Every replica spec asks for `MELT_INCARNATION_ID` through `incarnation_env`. A provider that does not declare it refuses the start by name (`incarnation-env`). The real version 1 server declares it where its launcher is `NsHold`, which `fastenv serve` always uses (feature `fastenv-server-delivers-job-env-and-files`). No real-server run observed it | `melt-runtime/tests/scheduler_launcher.rs` |
| Jobs and secrets                                 | Built, advisory against the doubles. A job runs to exit 0 before the steps after it. A failing or hung job fails the run with its name | `native_provider.rs`, `native_job.rs`, `native_deploy.rs` unit tests |
| Image tree and volume data inside the job        | Still refused: the launcher holds and fences them but does not mount them (service-seam.md, "The integrated native foundation, as implemented")     | no run                                                                   |

Not run, and why. No run used the real fastenv server. Its fixture is a helper daemon plus a cgroup fixture that only `crates/fastenv/tests` builds, and `fastenv` cannot depend on `melt-runtime`. No run was protected or grant-tier. The legacy consumers were not compared through their real path here: `melt/crates/melt-cli/tests/deploy.rs` needs a launched container, which the CI image cannot start. Nothing in the legacy path changed except the parse-time fields above. Open owner decision: whether the production default ever switches to the native provider. This feature does not make it, and no implicit switch exists.

Credential orchestration (feature `melt-runtime-credential-orchestration`) is a library in `melt-runtime` and is not wired into `melt deploy`. It composes CCSD sessions and stays a library. A scaled replica's queue API identity is issued, enrolled and revoked by the scheduler instead ("Replica credentials"). `credentials: { mode: ccsd-proxy }` is admitted only by a provider that lists it, which a fastenv server does only with an enrolled CCSD receipt issuer. `melt deploy` binds such a workload's CCSD session only for the lower-security database opt-in, through `Deployer::with_before_activate` between `prepare` and `activate` ("Database passwords", feature `melt-deploy-accepts-env-opt-in`). Any other `ccsd-proxy` workload is held at its barrier, and its `activate` is refused `activation-receipt-required`. Nothing here switches a mode or a provider: `file` and `ccsd-proxy` are never substituted for each other, and an unsupported request is reported `Unsupported`. The contract and the matrix are in [runtime.md](runtime.md), "Credential orchestration, as implemented".


## Native resource bounds

Feature `melt-native-spec-disk-and-cpu-bounds`. A fastenv server admits no workload without a memory, pids, disk and cpu bound above zero (`workload_request` in `crates/fastenv/src/quota/admission.rs`). It refuses one at `prepare` with `limits.<field>: unbounded-limit`. A real run on the developer host on 5 November 2026 hit that refusal for `limits.disk_bytes`, because no spec field carried a disk bound. Code: `Spec::parse` in `deploy.rs` (the field), `map_as` and `ProviderTools` in `native_deploy.rs` (the mapping).

```yaml
services:
  - name: api
    limits: { memory_mb: 256, pids: 64, cpu_millis: 1000, disk_mb: 256 }
```

- `limits.disk_mb` is the workload's writable disk bound in MiB. It is sent as `limits.disk_bytes`. It is a native field: a spec without `provider: fastenv` that sets it is refused at parse time with `<name>: limits.disk_mb needs provider: fastenv`, because the legacy launcher bounds no disk.
- `limits.cpu_millis` is the existing cpu bound in thousandths of a cpu. It is sent as `limits.cpus`.
- Both are checked when the spec loads. A value that is not a whole number, or is 0, is refused there with the field's name.
- Both are optional in the spec. A native workload without one is refused at plan time by `native_deploy::desired`, and a scaled worker by `wire_configs`, as `services.<name>.limits.disk_mb` or `jobs.<name>.limits.cpu_millis`. No provider is contacted. The refusal is never left to `prepare`.
- Every workload kind carries both: a service, a job, the template every replica of a scaled worker starts from, and each snapshot tool job, which takes the database service's cpu, pids and disk bounds with its memory.
- Preflight admits `limits.disk_bytes` only from a provider that declares a disk bound (`Capabilities::disk`). The real version 1 server always declares one, hard or observed (`crates/fastenv/src/wire_server.rs`). The fixture provider (`native_job_fixture.rs`) and the scheduler's test double declare an observed bound, as that server does.
- `memory_mb` and `pids` are mapped as before. A native workload that omits one is still refused by the server at `prepare`, not at plan time. This feature does not change that.

| Request | Outcome | Evidence |
| --- | --- | --- |
| Bounds parse and map for every workload kind | Built | `a_native_disk_and_cpu_bound_parse_and_map_for_every_workload_kind`, the scaled template in `spec_scale_maps_to_the_wire_and_scale_config_field_by_field` (`native_deploy.rs`) |
| Zero, malformed or legacy disk bound | Refused when the spec loads, by name | `a_zero_or_legacy_disk_bound_and_a_zero_cpu_bound_are_refused_when_the_spec_loads` |
| A native workload with no disk or cpu bound | Refused at plan time, by name | `a_native_workload_without_a_disk_or_cpu_bound_is_refused_at_plan_time_by_name` |
| Bounds reach the provider, tool jobs included | Built, advisory against the in-process fixture provider | `a_native_deploy_sends_the_disk_and_cpu_bounds_of_every_workload_and_tool_job`, defeat run `defeat_run_dropping_the_bound_mapping_fails_the_limits_assertion` |
| A real fastenv server admits the bounds | Admitted on the developer host, 6 November 2026, `RealAdvisory` | The typical profile's real run (`native_typical_real.rs`, commit `ecd01508`, feature `melt-native-typical-real-run-on-host`) |

## Worker scaling

Features `melt-deploy-worker-scaling` and `melt-deploy-scaled-returns`. Code: `Spec::parse` in `melt/crates/melt-cli/src/deploy.rs` (the fields), `wire_configs`, `run_scaled` and `stop` in `native_deploy.rs`, and `scheduler`, `scheduler_with`, `run_scaled`, `ProductionDeps` and `ProviderRecord` in `scheduler_wiring.rs`. The controller contract is `scheduler.md`. Decisions: `docs/decisions.md`, 2026-11-04 "`melt deploy` runs the scheduler loop", and 2026-11-05 "the scheduler loop is its own process, `melt deploy scheduler`", which replaces its foreground loop.

```yaml
provider: fastenv
tier: grant
fastenv: { socket: /srv/fastenv.sock, token_file: /srv/fastenv.token, deployment: shop }
queue_api: { address: "127.0.0.1:7443", server_name: api.internal, tenant: tenant_a,
             ca_file: /srv/ca.pem, cert_file: /srv/ctl.pem, key_file: /srv/ctl.key,
             worker_ca_file: /srv/worker-ca.pem, worker_ca_key_file: /srv/worker-ca.key }
services:
  - name: render
    image: registry.example/render:1@sha256:...
    entrypoint: [/worker]
    profile: native-worker
    egress: [queue-api]
    scale: { min: 0, max: 4, agent_type: render, slots_per_replica: 1, idle_after_secs: 120 }
    drain_grace: 30 # seconds
```

| Spec field                     | Scheduler field                                        | Default                 |
| ------------------------------ | ------------------------------------------------------ | ----------------------- |
| `scale.min`, `scale.max`       | `ScaleConfig::min`, `max`, and the authority's `worker_max` | `min` 0, `max` required |
| `scale.agent_type`             | `ScaleConfig::agent_type`, the queue type read         | the service name        |
| `scale.slots_per_replica`      | `slots_per_replica`                                    | 1                       |
| `scale.idle_after_secs`        | `idle_after_ms`                                        | 120 s                   |
| `drain_grace`                  | `drain_grace_ms` and the launcher's `stop_grace_secs`  | 30 s                    |
| `memory_mb`, `pids`            | the per-replica reservation                            | 64 MiB, 32              |

- `scale` and `drain_grace` without `provider: fastenv` and `tier: grant` are refused at parse time, with the field named. The legacy launcher has no scaling and stays the default. A job cannot scale. An unknown `scale` key, `min` above `max`, `max` 0, a zero slot count or idle time, and `drain_grace` 0 or without `scale` are refused.
- A spec with `scale` needs `queue_api`, and `queue_api` needs a scaled service. Its paths are absolute. The scheduler reads the queue through the API server and holds no database credential. `worker_ca_file` and `worker_ca_key_file` are required: the certificate authority the API server trusts for client certificates, which the scheduler signs each replica's certificate with ("Replica credentials"). The key stays with the scheduler process.
- A scaled service needs no `health` check: a replica is ready when its worker reports `accepting`. A scaled service is not one provider service. The native deployer leaves it out of its desired state. Its mapped spec is the template of every replica, named `<service>-r<seq>`. Every native mapping refusal still applies to it.
- `melt deploy plan` and `melt deploy` admit each scaled service's template against the provider's declared capabilities, as the `Deployer`'s preflight admits an unscaled service: its profile, its credential mode, its egress endpoints and every other field `Capabilities::admit` checks, for the create, prepare and activate each replica sends. A refusal names `services.<name>.<field>` and the missing capability. The plan then exits 2. The deploy refuses before any layout push or mutation. Code: `native_deploy::preflight_scaled`. Feature `melt-deploy-plan-preflights-scaled`.
- `melt deploy` refuses a bad `scale` block before any change, deploys the unscaled services, prints one line per scaled service naming the scheduler process, and returns. Its exit code is the reconcile result of the unscaled services, as for any spec ("Commands"). It never runs the scheduler loop, so a runbook step whose `MELT_CMD` is `melt deploy <spec.yaml>` ends and its `verify-postflight` runs next. The `deployment`, `rebuild` and `recovery` kinds do this (`docs/design/runbooks.md`, "Runbook kinds").
- `melt deploy scheduler <spec.yaml>` is the scheduler loop as its own long-lived process, as `melt deploy backup-worker` is the backup worker ("Scheduled backup"). The app runs it under its own process supervisor, beside its API server and workers, after the first `melt deploy` of the spec. It wires every scaled service through `scheduler_wiring::wire` (one refusal starts none) and runs one `run_loop` per service, printing each event: started, ready, draining, stopped, released, failed, and every forced drain with its abandoned claims. A drain with a live claim waits up to `drain_grace` and is then forced. Nothing is stopped under a claim before that. A redeploy does not restart it: the loop reads the replica template from the spec it was started with, so the app restarts the process after a deploy that changes a scaled service.
- `melt deploy stop` writes `<root>/native/<deployment>.scheduler/stop`. The scheduler process stops within 200 ms of it and exits 0. A stop request written before the process started belongs to an earlier run and is ignored, as the backup worker ignores it. The same request stops the backup worker. The replicas stay as they are. Unscaled native services stay refused by `stop`, as before. `melt deploy status` names each scaled service and its bounds.
- The reservation authority is local, under `<root>/native/<deployment>.scheduler/<service>/`, because the fastenv service does not offer its own over the socket. Its durable record is the provider (`ProviderRecord`): an incarnation is held only when the provider named it under a replica service of that scaled service, and anything the provider does not answer keeps the capacity held.

| Request                                     | Outcome                                        | Evidence                                                                                          |
| ------------------------------------------- | ---------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| Parse and refusal of `scale`, `drain_grace` | Built                                          | `deploy.rs` unit tests                                                                            |
| Field-by-field mapping                      | Built                                          | `spec_scale_maps_to_the_wire_and_scale_config_field_by_field` (`native_deploy.rs`)                |
| Plan and deploy preflight of scaled services | Built, advisory against the fixture provider, with a defeat run | `a_scaled_worker_naming_an_undeclared_egress_endpoint_is_refused_by_plan_and_deploy`, `defeat_a_plan_that_skips_scaled_services_in_preflight_admits_the_undeclared_endpoint` |
| Backlog to `max`, idle to `min`             | Built, advisory against the double and stub    | `melt_deploy_with_scale_raises_replicas_to_max_on_backlog_and_lowers_them_to_min_when_idle`       |
| `melt deploy` returns 0 on a scaled spec, and `melt deploy scheduler` keeps replicas at target until stop | Built, advisory against the fixture provider, the double and the stub | `melt_deploy_of_a_scaled_spec_returns_0_and_the_scheduler_process_keeps_replicas_at_target`, `melt_deploy_scheduler_refuses_a_spec_with_no_scaled_service_and_a_legacy_spec` |
| The `deployment`, `rebuild` and `recovery` runbooks run `verify-postflight` after `melt deploy` of a scaled spec | Built, advisory: the real engine runs `melt deploy` as a process against the fixture provider, with a defeat run | `the_deployment_rebuild_and_recovery_kinds_run_verify_postflight_after_melt_deploy_of_a_scaled_spec`, `defeat_a_deploy_that_blocks_on_the_scheduler_loop_times_the_runbook_out_before_verify_postflight` |
| Replica credentials: issued, enrolled before start, served on a lease socket, revoked on replace and on scale-down. Each secret of a scaled service served on the same socket under its own scope | Built, advisory, with a defeat run | See "Replica credentials" |
| `melt deploy scheduler` as a process, with the real fastenv socket and the real queue API | Not run | The tests call `scheduler_with` in the test process over the double and the stub. The command's `production_deps` connects to the fastenv socket and reads the `queue_api` files, which no test runs. |
| Drain grace with a live claim               | Built, advisory, with a defeat run             | `a_drain_with_a_live_claim_is_not_forced_before_drain_grace_and_is_forced_after_it`, `defeat_run_without_the_drain_grace_wait_a_live_claim_is_abandoned_early` |
| The real fastenv server                     | Not run                                        | The launcher asks for `MELT_INCARNATION_ID` through `incarnation_env`. The real version 1 server declares it under `NsHold`. No replica ran there: the installed `fastenv-ns` lacks `relay` and `pinned-root` (scheduler.md), and a workspace-built `fastenv-ns` holds no host grant on the developer host (see "The typical app profile on the native provider") |

### Replica credentials

Feature `melt-deploy-scaled-worker-credentials`. Code: `crates/melt-cli/src/replica_credentials.rs` (`QueueReplicaCredentials`), the replica's reader in `crates/melt-worker/src/replica_lease.rs` (`identity_from_lease`, `ReplicaLease`, `read_scope`, and the variable names, feature `melt-worker-replica-identity-from-lease`), `ReplicaCredentials` in `crates/melt-runtime/src/scheduler_launcher.rs`, `ScaleDeps::credentials` in `scheduler_wiring.rs`, and the `worker.enroll` and `worker.revoke` controller calls in `crates/melt-queue/src/api.rs` (`docs/design/scheduler.md`, "Replica credentials"). Decision: `docs/decisions.md`, 2026-11-05, "the scheduler issues each scaled replica its queue API certificate and serves it through a melt-cred lease socket".

`melt deploy scheduler` gives every replica it starts its own queue API identity. The steps, in the order the launcher runs them:

1. The create. The replica's environment names its lease socket, `MELT_CRED_SOCKET=<root>/native/<deployment>.scheduler/<service>/cred/<seq>.sock`, the scope to lease, `MELT_WORKER_CRED_SCOPE=queue-worker`, and `MELT_WORKER_TENANT`. For each secret the service names (`secrets: {<name>: <host file>}`), it names that secret's scope, `MELT_SECRET_SCOPE_<NAME>=secret/<name>`, where `<NAME>` is the name upper-cased with every byte other than a letter or a digit as `_`. It names no secret value and no file that holds one. A template that sets one of these, a name that starts with `MELT_SECRET_SCOPE_`, or `MELT_WORKER_CERT_PATH`, `MELT_WORKER_KEY_PATH` or `MELT_WORKER_CA_PATH`, is refused by name. So are two secret names with the same variable, a scope longer than 128 bytes, and a secret whose host file cannot be read.
2. `prepare`. The provider allocates the incarnation.
3. The scheduler signs a fresh P-256 certificate for the replica ID with `worker_ca` (client auth, 30 days). It records the incarnation, the replica ID and the fingerprint in `credentials.json` beside the sockets, before anything else. It holds no key there. It then calls `worker.enroll` for the exact `(tenant, agent_type, worker_id, incarnation)`. Only then does it serve the certificate, its key and the API server's CA (`ca_file`) on the replica's socket: a `melt_cred::lease::LeaseStore` sealed under a fresh random key, mode 0600, whose policy admits this process's uid alone for leases of at most 60 s. The same store holds each named secret under `secret/<name>`, read from its host file at this step, and the policy admits the same uid on each of those scopes and on no other. A scope the service did not name is refused.
4. `activate`. An incarnation whose enrollment failed is removed and never activated, and the start fails.
5. The replica (`native_deploy::worker_api`, which `melt deploy backup-worker` uses too) reads its identity once with `melt_worker::ReplicaLease`: one lease, one read, then it revokes the lease, whether or not the read succeeded. Nothing is written to disk. Any worker binary uses the same reader: `ReplicaLease::from_env` takes the socket and scope from `MELT_CRED_SOCKET` and `MELT_WORKER_CRED_SCOPE` (default `queue-worker`), `identity` reads the certificate bundle, and `read_secret` reads one other named scope from the same socket the same way. melt-worker links the client crate `melt-lease`, never melt-cred, whose store and vault client a worker may not link (WORKER-P-001, `scripts/check-melt-worker-deps.sh`).
6. The stop. Once the provider reports the exact incarnation stopped, or the bound incarnation is already gone, the scheduler calls `worker.revoke` for its fingerprint, forgets the record and stops the socket. That covers a scale-down after a drain, a crashed replica the scheduler replaces, and a prepared incarnation removed after a failed activation. A revocation that fails fails the stop, so the capacity stays held and the next stop retries the revocation. A restarted scheduler reads `credentials.json` and still revokes what an earlier one enrolled.

**Secrets of a scaled service** (feature `melt-deploy-replica-leases-product-scopes`). A secret stays a host file, as for an unscaled service. It is not in the replica template: the create carries no file and no environment value of it, and neither does the provider's journal or a native release record. Its bytes leave the scheduler only as a lease read on a replica's socket. A replica reads one with `ReplicaLease::read_secret(<scope from MELT_SECRET_SCOPE_<NAME>>)`: one lease of at most 60 s, read once, then revoked. Each replica has its own socket and its own store, so a lease taken on one replica's socket does not read on another's. Once the incarnation stops, its socket stops and its scopes are gone. The scaled service's fingerprint hashes its template and each secret's contents, as an unscaled service's fingerprint does, so a rotated secret file changes it. `melt deploy plan` and `melt deploy` print it on the scaled service's line. The scheduler process reads the spec it was started with, so a changed fingerprint is the app's cue to restart it. Limit: every native replica runs as the scheduler's uid, so the lease policy cannot tell two replicas apart. A replica that could reach another replica's socket path could lease its scopes. The socket path is the only boundary, and no replica reaches a host socket on the real provider yet (the last row below).

The socket runs inside the scheduler process. A replica whose worker restarts after the scheduler restarted finds no socket and fails, and the scheduler replaces it. The API server keeps enrollments in memory, so a restarted API server holds none until the replicas are replaced (unchanged by this feature).

| Request | Outcome | Evidence |
| --- | --- | --- |
| Enrolled after `prepare`, before `activate`; revoked once stopped | Built, advisory against the launcher's provider double | `a_replica_is_enrolled_after_prepare_and_before_activate_and_revoked_once_stopped` (`melt-runtime/tests/scheduler_launcher.rs`) |
| An incarnation that cannot be enrolled is removed, never activated | Built, advisory | `an_incarnation_that_cannot_be_enrolled_is_removed_and_never_activated` |
| A failed revocation keeps the stop failed until it succeeds | Built, advisory | `a_revocation_that_fails_fails_the_stop_and_the_next_stop_revokes` |
| `melt deploy scheduler` over the double and the stub: every activation found its incarnation enrolled; a crashed replica's fingerprint is revoked and its socket gone; the replacement reads its own certificate from its socket; no replica got a file or a secret in its environment | Built, advisory | `a_scaled_replica_is_enrolled_before_it_starts_and_revoked_when_it_is_replaced`, and the revocations asserted in `melt_deploy_with_scale_raises_replicas_to_max_on_backlog_and_lowers_them_to_min_when_idle` (`scheduler_wiring.rs`) |
| A certificate path, a credential variable or a secret scope variable in a scaled service's `env`, or a secret whose host file cannot be read | Refused by name | `a_scaled_service_with_a_secret_file_or_a_certificate_path_is_refused_by_name` |
| A scaled worker leases each named secret from its own socket and reads the exact bytes; a scope it did not name is refused; a lease taken on one replica's socket does not read on another's; once the incarnation stops its socket is gone and a lease fails; no create, replica environment, event line or file under the runtime root holds a secret's bytes | Built, advisory, over the double and the stub. Defeat runs: without the per-scope policy allow the lease read fails; with the secret in the environment the scan fails | `a_scaled_worker_leases_each_named_secret_from_its_own_socket_and_nothing_else` (`scheduler_wiring.rs`) |
| A changed secret file changes the scaled service's fingerprint; the template holds no file of it | Built | `a_changed_secret_file_changes_the_scaled_services_fingerprint` |
| The replica's first queue API call against the real `WorkerApiServer` on Postgres: accepted when enrolled, refused (`401 unauthenticated_peer`) once revoked; a foreign tenant's enrollment refused | Built, advisory, developer host with the Postgres harness. Prints `PREREQUISITE SKIPPED` and passes where the harness cannot start; `MELT_REQUIRE_REAL_QUEUE=1` makes that a failure | `a_scaled_replicas_enrolled_certificate_reaches_the_real_api_and_is_refused_once_revoked` |
| Defeat run: enrollment skipped | The replica's first queue API call, `worker.register`, is refused `401 unauthenticated_peer` before any `Queue` call | `defeat_run_skipping_enrollment_the_replicas_first_queue_api_call_is_refused` |
| A worker binary reads its identity and a named scope through `melt_worker::ReplicaLease`; every lease is revoked after the read; a missing bundle field and a wrong scope are refused by name | Built, advisory. Defeat run: without the revoke, the revoke assertions fail | `a_replica_reads_its_identity_and_ca_once_and_the_lease_is_revoked`, `a_named_secret_scope_reads_from_the_same_socket_and_is_revoked`, `a_bundle_missing_a_field_is_refused_by_name`, `a_wrong_scope_is_refused_by_name` (`melt-worker/tests/replica_lease.rs`) |
| The socket inside a real fastenv job | Not observed | The provider does not mount job paths yet ("Native deployment client, as implemented"), so a replica on the real server cannot reach a host socket. No replica ran there |

Tier observed: advisory, the developer host. The provider is the in-process double, the API server is the stub or the real `WorkerApiServer` in the test process, the lease socket and the certificates are real. No fastenv server, container or protected runner ran.

## Egress to an outside host

Feature `melt-native-egress-outside-dns-host`. Code: `egress_entry` in `melt/crates/melt-cli/src/native_deploy.rs`, the `egress` loop of `Spec::parse` in `deploy.rs`, and the `outside` class in `crates/fastenv/src/relay.rs` (`outside_endpoint`, `Target::Outside`, `outside_destination`). The relay contract is `crates/fastenv/docs/service-seam.md`, "The outside endpoint class, as implemented".

A native workload reaches a host outside the deployment, such as an inference provider's API, by naming it in its own `egress` list as `host:port`:

```yaml
services:
  - name: render
    profile: native-worker
    egress: [queue-api, "api.example.com:443"]
```

- A plain word in `egress` names an operator endpoint, as before. An entry with a dot, a colon or a star is an outside endpoint. Its host is a DNS name of two or more labels whose last label starts with a letter, and its port is 1 to 65535. The host is lowercased.
- A wildcard (`*.example.com:443`) is refused at parse time as `outside-wildcard-refused`. A bare IP, IPv4 or IPv6, with or without a port or brackets, is refused as `outside-ip-literal-refused`. So is a host whose last label is numeric, such as `10.1`. Any other bad form (no port, port 0, a scheme, a path, a one-label name) is `outside-entry-malformed`. The spec is refused before the host is touched.
- A bare IP is refused by decision of this feature. Canon did not say whether one is allowed. The relay resolves a name, so an address is never the entry, and an operator who needs a fixed address declares an ordinary endpoint with a pinned `addr` target.
- The entry is the endpoint name. The fastenv operator declares an endpoint of class `outside` with that exact name and an `outside` target of the same host and port, and the job token's grant names it. A workload whose spec does not list it gets no slot for it. A host or port the operator did not declare is refused (`endpoint-not-declared`, or `network.egress` at preflight).
- The relay resolves the name on every connect and connects to the declared port. The workload never resolves it, and an open frame that names any other host or port is refused as `caller-destination-refused`. The workload connects to the endpoint's loopback `listen_port` inside its job. Pointing its client's name at that port, for TLS name checks, is the workload's own configuration.
- The relay does not filter the answer's address range beyond refusing an unspecified, multicast or broadcast address (`outside-answer-refused`). A name that resolves to a private or loopback address is reached there. The operator owns which names are declared.

| Request                                          | Outcome                       | Evidence                                                                                                         |
| ------------------------------------------------ | ----------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| Spec parse and mapping, per workload             | Built                         | `an_outside_egress_entry_is_a_dns_host_and_port_and_maps_per_workload` (`native_deploy.rs`)                      |
| Wildcard and bare IP refused with the reason     | Built                         | `an_outside_egress_entry_with_a_wildcard_or_a_bare_ip_is_refused_with_its_reason`, and the relay's parse test   |
| Named host reached, other host and port refused  | Built, unit tier, with a defeat run | `an_outside_endpoint_reaches_its_named_host_and_port_and_nothing_else`, `defeat_run_an_outside_relay_that_allows_any_host_reaches_the_other_host` (`relay.rs`) |
| The real fastenv server and a real outside host  | Not run                       | The relay runs in-process with a fixture resolver that maps both names to loopback listeners. No `fastenv serve` ran a job: the server does not advertise `native-service`, so no native service starts on it. No byte reached an outside host |

## Native default gate

Feature `melt-runtime-native-default`. Code: `melt/crates/melt-runtime/src/native_default_gate.rs`. Command: `melt native-default-gate [--base SHA]`. Tests: the unit tests of that module and `melt/crates/melt-cli/tests/native_default_gate.rs`. Evidence is advisory and runs no container.

The gate is the check in front of the production default switch. It is not the switch. It changes no default, selects no provider and starts nothing. The legacy launcher stays the default. Whether the default ever moves to the native provider is an open owner decision, and the gate reports it as a refusal until canon records it.

**The matrix.** One row per existing Melt consumer: `testpg`, `testpg-pgvector`, `testmail`, `melt-deploy-apps`, `compose-ramp`, `scheduler-agent-flow`, `platform-task-executor`, `platform-deploy-executor`, `examples` and `melt-typical-app-profile`. Each row holds the real user, image, mount, network and credential profile, the native capabilities that profile needs and the provider lacks (a gap), and the proofs that exist. A row cannot be dropped: a matrix without a required consumer is refused. `compose-ramp` and `examples` carry a stated reason why they never run on the native provider, so they need no native proof. The `testrt` helper is the backend selection of the `testpg` and `testmail` rows, not a consumer with a profile of its own. The helper rows take their gaps from `testrt::native_refusals`, so they move when the recorded observation moves.

**What the gate requires.** For each native consumer: no gap, and for each required kind (useful work, failure, rollback where the consumer rolls back, and the applicable native assurance) a proof on the native provider at the minimum tier (`RealAdvisory`: a real process on the real provider, advisory, per the owner decision of 31 October 2026 that protected proof is not required) on the cutover base. A proof on a test double or fixture is `Fixture` and a refusal judgement is `Unit`. Both are below the minimum. A proof of the legacy launcher is the comparison baseline and never counts. A proof on another commit than the cutover base is stale. The gate returns every reason, not the first.

**Delivery gaps follow the declaration.** The gaps `env-delivery`, `file-delivery` and `incarnation-env` come from what the native provider declares (`DeliveryDeclared`), never from docs alone. `DeliveryDeclared::from_capabilities` reads a provider's version 1 `Capabilities`. `incarnation_env` declares the incarnation and the environment both, because the version 1 server sets it to its launcher's `delivers_env()` and refuses a spec's `env` by name exactly where that is false. No capability field declares file delivery, so `file-delivery` stays a gap even though `NsHold` delivers files. The gate prints the declaration it used (`native delivery declared: ...`). The record is `NATIVE_DELIVERY`: env and `incarnation_env` declared, files not. A unit test ties it to `NsHold::delivers_env()`. A provider that declares nothing keeps all three gaps (the defeat run, `defeat_run_native_default_gate_a_provider_without_delivery_keeps_the_three_gaps` and `defeat_run_a_provider_without_the_delivery_capability_still_shows_the_three_gaps`). A declared delivery still leaves every `Fixture` and `Unit` proof refused as `WeakerTier`.

**Result on today's evidence (base `5bf421f1`).** Refused. Every native consumer has a gap, and every native proof that exists is `Fixture` or `Unit`. The gaps: the image root and volume data are not mounted into a job (`image-tree-mount`, `volume-mount`), secrets as spec `files` (`file-delivery`, declared by no capability), the startup user, ports, host and bridge networks, `ccsd-proxy` activation, loopback publication, a login or tcp health probe, a task `source_mount` and an output volume. `env-delivery` and `incarnation-env` are closed by the real server's declaration under `NsHold` (feature `melt-native-gaps-after-fastenv-delivery`). Jobs are no longer a gap: they map (feature `melt-native-provider-typical-app-profile`). One consumer ran on a real fastenv server: the typical profile, whose useful-work proof is `RealAdvisory` on commit `ecd01508` (`TYPICAL_REAL_RUN`). That commit is not the cutover base, so the gate refuses the proof as `StaleBase`. Its failure, rollback and assurance proofs stay `Fixture` or `Unit`. No native proof is protected. The default stays on the legacy launcher. The recorded base is the commit the test files exist at. The gate does not rerun them.

**Defeat runs** (unit tests): removing one consumer proof is refused as `MissingProof`. A `Fixture` proof is refused as `WeakerTier`. A proof on another base, or a moved cutover base, is refused as `StaleBase`. A legacy proof never stands in for a native one. A consumer with a gap is refused even with every proof. A dropped consumer row is refused. A complete matrix is still refused while the owner decision is open.

**Preserved and unchanged.** Named provider and tier refusal, with no fallback to a weaker provider (`native_provider.rs`: `selection_is_explicit_and_the_legacy_default_stays`, `provider_and_tier_drift_against_the_record_are_refused`). Data-volume behavior: an exclusive volume stops its old writer first, and a rollback never rolls volume data back, and a `rollback: data` claim is refused (`a_data_rollback_claim_is_refused`). No data-volume migration between providers exists, and none is claimed. Not observed: any native consumer on the real server, any protected run, and the legacy consumers' real path in the CI image.

## The typical app profile on the native provider

Feature `melt-native-provider-typical-app-profile`. Decision: `docs/decisions.md`, 2026-11-04 "a native deploy maps jobs and secrets, and a native worker is handed its incarnation". Fixture: `melt/crates/melt-cli/tests/fixtures/native/typical-app.yaml`: an api, a scaled worker, Postgres with a durable volume, secrets, and one seed job after Postgres that the api waits for. Every workload of it declares `limits` with `memory_mb`, `pids`, `cpu_millis` and `disk_mb` ("Native resource bounds"). The default provider is unchanged: a spec without `provider` runs on the legacy launcher.

- A job names `profile`, `credentials`, `egress` and `after` like a service. `scale`, `drain_grace`, `rollback` and `ingress` on a job are refused at parse time. A native field on a job without `provider: fastenv` is refused, never ignored.
- A secret is a version 1 file at `/run/secrets/<name>`, mode 0400. Its bytes are read from the host file when the spec maps. A file that cannot be read, or is not UTF-8, is refused by name. A secret is never an environment value.
- The run order is the legacy one (`Spec::order`). A job or service that names a scaled service in `after` is refused, because the scheduler starts it after the deploy. Jobs run only when a service changes, as on the legacy launcher. A job runs to exit 0. Any other exit, a signal, an unobserved exit status or no exit within `timeout_secs` fails the run as `job <name>: <reason>`. A timed-out job is stopped by its exact incarnation. A failing job rolls back what the run had changed.
- A job runs again by preparing a new incarnation of its recorded generation, or by `replace` when its spec changed. An earlier incarnation of the job that has not exited is drift.
- The worker is the scheduler's (`Worker scaling`). Every replica spec carries `incarnation_env: MELT_INCARNATION_ID`. A provider that declares `Capabilities::incarnation_env` hands the job the incarnation it allocated at `prepare`.

| Request                                       | Outcome                                                               | Evidence                                                                                       |
| --------------------------------------------- | --------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| The profile maps                              | Built                                                                 | `the_typical_profile_maps_with_no_refusal` (`native_deploy.rs`)                                |
| Each field still unsupported                  | Refused by name, all at once, no mutation                             | `every_field_still_unsupported_in_the_typical_profile_is_refused_by_name_at_once`, `every_unsupported_field_of_the_typical_profile_is_refused_at_once_with_no_mutation` |
| Seed job before the api, a failing seed job   | Built, advisory against the doubles                                   | `native_provider.rs`, `native_job.rs`                                                          |
| Adopt, unhealthy replacement                  | Built, advisory against the double                                    | `the_typical_profile_adopts_and_replaces_an_unhealthy_api_running_the_job_again`              |
| Secret bytes in the deployment record         | Never: the record holds a digest                                      | `the_typical_profile_runs_the_seed_job_to_completion_before_the_api_is_ready`                 |
| The real fastenv server                       | All eight steps ran on this host, 6 November 2026. `melt deploy` exited 0. Tier `RealAdvisory` | The throwaway server started with the installed `fastenv-ns` and its domain watchdog, advertised `native-service` from the recorded run, answered with the grant and declared `incarnation_env`. `melt deploy` pulled the images, activated Postgres through its health gate, ran the seed job to exit 0, then started the api and the worker |
| Idempotence and health-gate rollback on the real server | Both passed on this host, 6 November 2026 | `check_idempotent`, `check_rolled_back`, and the defeat run `defeat_run_a_broken_health_check_without_a_rollback_fails_the_rollback_assertion` (`native_typical_real.rs`) |

What the real version 1 server delivers (feature `fastenv-server-delivers-job-env-and-files`, merged 4 November 2026). `fastenv serve` launches every job through `NsHold` (`crates/fastenv/src/launcher/ns_hold.rs`). `NsHold` is the launcher that delivers. It sets exactly `PATH`, `HOME` and the spec's `env` on fastenv-ns, plus the incarnation under the name in `incarnation_env`. It binds each spec file read-only at its path, mode 0400 by default. The server declares `incarnation_env` as its launcher's `delivers_env()`. A launcher that delivers neither makes the server refuse `env`, `files` or `incarnation_env` by name before any side effect (`crates/fastenv/docs/service-seam.md`, "Job env and files, as delivered"). The gate row closes `env-delivery` and `incarnation-env` on that declaration. It keeps `file-delivery`, because no capability field declares file delivery. A file in a pinned image tree must already be a plain file of the tree, which is unobserved on a kernel.

The throwaway server (feature `fastenv-throwaway-rootless-server-for-tests`). `native_typical_real.rs` no longer needs an operator-run server. It starts `fastenv::throwaway::ThrowawayServer` as the test's own user, on a private socket, root and cgroup root, and tears it down when the run ends (`crates/fastenv/docs/service-seam.md`, "A throwaway server for tests"). fastenv-ns comes from `FASTENV_THROWAWAY_NS`, or is built from the workspace. The installed launcher is never used. A launcher that lacks `relay` or `pinned-root` is refused by name. The test enrolls each `melt deploy` process and writes its token. Every deploy is enrolled as the one operator principal `melt-deploy`, because the deployer reuses its persisted session and the server refuses a session another principal opened (`session-foreign`). It fills `@FASTENV_SOCKET@` and `@FASTENV_TOKEN@` in the operator's spec (`MELT_NATIVE_REAL_SPEC`), and takes the image and volume integrations from `MELT_NATIVE_REAL_INTEGRATIONS`. After the first deploy it runs `melt deploy` again and asserts nothing changed. It then deploys the spec with the api health check broken and asserts the run failed and rolled back. The same helper is usable from a consumer crate's tests, with `fastenv` as a dev-dependency at the pinned tag. `fastenv-throwaway` wraps it for a CI shell.

Producing the inputs (feature `melt-native-typical-real-run-on-host`). `melt/scripts/native-real-env.sh run` builds the spec, the integrations, two single-layer images from public images pinned by digest, fresh secret files, the volume registry and the queue PKI under `$HOME/tmp/mnr`, starts a registry stand-in for the descriptor transport, and runs `native_typical_real.rs`. The integrations carry the relay table (`fastenv::throwaway::Integrations::relay`): the seed's `postgres` egress, the `pg` and `api` ingress, `queue-api`, and one health endpoint per probed port. The test starts a real queue API for the scheduler when the spec's address is `@QUEUE_ADDR@`. Nothing it writes is committed, and the image digests depend on the host uid. Decision: `docs/decisions.md`, 2026-11-05.

Observed tier (6 November 2026, kernel 6.8.0-147-generic, branch commit `2700ffdf` on main `5d8a98e5`). The installed `/usr/local/libexec/fastenv/fastenv-ns` lists `barrier map-user nest-scope nest-narrow relay pinned-root`, its probe passes, and the host's AppArmor grant covers that path, so `FASTENV_THROWAWAY_NS` names it. `native_service_profile.rs` recorded a passing `native-service` run with that launcher, and the integrations name it as `profile_evidence`, so the server advertises `native-service`. Steps 1 to 4 ran. Step 5 did not pass. Preflight passed. The first try was refused at `prepare` with `network.relay: too-many-slots`: a job's relay holds at most 64 pairs across every endpoint it is granted, readiness endpoints included, so the script gives each endpoint 8 and the Postgres health endpoint 40. Then Postgres was pulled, prepared and activated, and `melt deploy` exited 1 with `postgres: the health gate timed out`, and rolled Postgres back. The cause is a seam gap, not this host. The server measures readiness once, inside `activate`, and returns it only in that operation's result (`ready`, `readiness`, `wire_server.rs`). Its snapshot reports every service's health as `HealthState::Unobserved` (`journal.rs`, the snapshot builder). Melt's gate (`melt-runtime/src/native.rs`, `gate`) waits for a snapshot health of `Healthy`, and its plan replaces a probed service whose health is not `Healthy`. So no probed service can pass the gate, and a second deploy would replace it. Tier recorded: none. `TYPICAL_REAL_RUN` stays `None`. Steps 5 to 8 are blocked on plan feature `fastenv-snapshot-reports-health`: the server journals the readiness `activate` measured as the incarnation's health, so `snapshot` reports `healthy` or `unhealthy`. Each readiness probe spends one setup-time pair of its health endpoint (`slots-exhausted`), so the relay cannot re-probe later. The script pre-initializes the `pgdata` volume with the pinned Postgres image, because a cold initdb outlasts the pairs at one probe per 50 ms. A CI container without a delegated cgroup refuses `no-cgroup-delegation` first.

Observed tier (6 November 2026, later, branch commit `c82c7a4e` on main `2dfba94a`, developer host, advisory). Main now carries `fastenv-snapshot-reports-health`. The `native-service` run was recorded again with the installed launcher (23 of 23 cases). Steps 1 to 4 ran. In step 5 Postgres activated and its snapshot reported `healthy`, so the health gate passed. The seed job was then refused at `prepare` with `limits.wall_clock_secs: watchdog-unavailable: no watchdog has ever held this domain`, and the deploy rolled Postgres back and exited 1. The seed job's `timeout_secs` becomes `limits.wall_clock_secs`, and a fastenv server admits a timed job only while a domain watchdog is live (`admit_deadline`, `crates/fastenv/src/wire_server.rs`). The throwaway server starts none, and no operator command does. Tier recorded: none. `TYPICAL_REAL_RUN` stays `None`. Steps 5 to 8 wait on the throwaway server starting the domain watchdog as its own process (proposed plan feature `fastenv-throwaway-starts-domain-watchdog`). The installed launcher still lacks `relay-probe-reuse`. That did not block this run, because the pre-initialized `pgdata` answers within the Postgres health endpoint's 40 pairs.

Observed tier (6 November 2026, last, branch commit `ecd01508` on main `ae7900ce`, kernel 6.8.0-147-generic, developer host, advisory). Main now carries `fastenv-throwaway-starts-domain-watchdog`, so the throwaway server holds the domain watchdog and admits the timed seed job. `FASTENV_THROWAWAY_NS` named the installed `/usr/local/libexec/fastenv/fastenv-ns`. All eight steps ran. `melt deploy` exited 0. The seed job ran to exit 0 before the api was ready. A second deploy of the same spec changed nothing. A deploy with the api health check broken failed and rolled back to the previous spec. Tier recorded: `RealAdvisory`, in `TYPICAL_REAL_RUN` (`melt-runtime/src/native_default_gate.rs`) with the date and commit. The first try of this run failed the idempotence step with `session-foreign`: the test enrolled each deploy as its own principal, and the deployer reuses the session the first deploy opened. The test and the script now enroll every deploy as the one principal `melt-deploy`. The launcher of this run lacked `relay-probe-reuse` and the env-release barrier. Neither blocked a step.

Launcher reinstalled (6 November 2026, 20:49). Since 6 November 2026 at 20:49 the reinstalled `/usr/local/libexec/fastenv/fastenv-ns` lists `barrier map-user nest-scope nest-narrow relay pinned-root relay-datagram release-env relay-probe-reuse` and its probe says `ok` (feature `fastenv-grant-runs-after-reinstall`, main `958c1bb3`, developer host, advisory, never protected-runner proof). With it, `native_service_profile.rs` recorded a new `native-service` run (23 of 23 required cases, verdict `supported`) that replaces the earlier run as the throwaway server's `profile_evidence`: a run holds only for the launcher it names, so the earlier one no longer passes. A slow start probed past its relay pairs passes melt's native health gate (`melt-runtime/tests/native_health_gate.rs`), and fails it on `unhealthy` when the relay spends a pair per refused probe. The env-release barrier ran at grant tier (`crates/fastenv/tests/credential_activation.rs`, the `grant_tier_*` tests). `TYPICAL_REAL_RUN` was not re-run with this launcher.

## Native replacements

Feature `melt-native-deploy-snapshot-layout-runonce`. Code: `crates/melt-cli/src/native_deploy.rs`, `crates/melt-cli/src/deploy/snapshot.rs`, `Registry::push_layout` in `crates/melt-runtime/src/registry.rs`, and `Deployer::reconcile_with` and `State::job_ran_to_exit_0` in `crates/melt-runtime/src/native.rs`. Tests: the `native_deploy::tests` unit tests named below.

Six legacy fields read the host, run a container the native provider does not have, or hand a container a value when it starts. Each has a native form, or a refusal that names it:

| Legacy field | Native form | What the native deploy does |
| --- | --- | --- |
| `snapshot:` with a `pg` health check | `snapshot:` with `volume`, `volume_dir`, `user`, `database` and `broker_volume` | Before the first guarded job that runs, the legacy code (`snapshot.rs`) takes the labeled snapshot. A guarded job that fails restores it once the run is unwound |
| `skip_if_exists` on a job | `run_once: true` on a job | The job is skipped when the deployment record (`<root>/native/<deployment>.json`) shows it ran to exit 0. No host path is read |
| `layout` | `layout` with `fastenv.registry: http://name[:port]` | The layout is pushed to the node registry before the run, and the provider pulls the image from there by digest |
| A broker `database` entry's `endpoint`, a host directory mounted read-only | `volume` on the entry, the provider volume over that directory | The volume is mounted read-only at `endpoint`, so the workload gets the legacy `MELT_DB_*` settings and no password ("Database passwords", "On the native provider") |
| `scram_verifier` on a job, asked of CCSD over its socket when the job runs and put in the job's environment | The same field | The job maps to `ccsd-proxy`. Between its prepare and its activate, `melt deploy` binds a CCSD session to the prepared incarnation with `WatcherSessionBindScramVerifier`, and CCSD hands the verifier to fastenv for that incarnation's barrier release. No spec or record holds it ("Database passwords", "The one password file left") |
| `user` | `profile` | Refused. The provider chooses the identity from the profile, so the spec names the profile whose identity the workload needs. The refusal says so |

The snapshot. The native provider maps no `pg` health check, so the section names the connection itself: the admin role `user`, the `database`, and `broker_volume`, the admin role's CCSD Postgres brokers (feature `melt-native-snapshot-through-brokers`, ccsd ADR 0013, step 12):

```yaml
snapshot:
  service: db
  before: migrate
  pg_bin: /usr/lib/postgresql/16/bin
  volume: snaps # the provider volume the dumps are written to
  volume_dir: /srv/melt/snaps # the host directory behind it
  user: app_admin
  database: app
  broker_volume:
    volume: pg-brokers # a provider volume over the one directory the admin role's brokers listen in
    volume_dir: /var/lib/ccsd/pg/app # that directory: <volume_dir>/.s.PGSQL.<socket>
    main: 6570 # the broker on the snapshot's database: the dump
    maintenance: 6571 # on template1
    staging: 6572 # on melt_restore
    scratch: 6573 # on melt_verify; only a backup's check needs it
```

The tools never hold a password. `password_secret` and `port` in a snapshot are refused by name. A broker serves one role on one database (step 11), so each database the tools touch has its own broker, and each broker is a socket in the one broker volume. The operator registers that volume over the brokers' directory, shared read-only across service scopes, and puts nothing else in it. Each tool job mounts it read-only at `/run/pg-brokers` and connects with `-h /run/pg-brokers -p <socket>`, picking the socket by the database it needs. A database no broker serves is refused by name. The tool job has no egress, so the brokers are its only way to Postgres. Refused by name when the spec loads: a broker volume that is the snapshot's own `volume` (a broker socket is never mounted writable), a `volume_dir` that overlaps the dumps' `volume_dir`, a broker volume a workload of the spec also mounts, a missing `main`, `maintenance` or `staging`, two brokers on one socket, and `brokers` (host endpoint directories, which the native provider does not mount). Before any change, `melt deploy`, `melt deploy plan`, `melt deploy restore` and `melt deploy backup` refuse a broker volume directory that holds anything but sockets, and a named broker with nothing listening on its socket. melt-runtime refuses a job whose broker mount names its source or output volume or shares a path with either (`broker_mount`). Evidence is advisory: the fixture provider and the backup tests' tool runner, which play the provider and the broker against real Postgres (`native_deploy::tests`, `deploy::backup::tests`, `melt-runtime/tests/native_job.rs`). No fastenv server mounted the broker volume and no real broker served a native tool job yet.

The dumps go to `volume`, a provider volume the operator registered over the host directory `volume_dir`. The labeled snapshots live in `<volume_dir>/<label>/`, so `melt deploy` reads the dump back, checks its header and table of contents, and writes `snapshot.json` there, as on the legacy launcher. Each tool (`pg_dump`, `pg_restore --list`, and the three restore steps) is a one-shot provider job named `<service>-snapshot`. It runs from the database's image and profile, with no egress, the snapshot volume mounted writable at `/run/snapshot` and the broker volume read-only at `/run/pg-brokers`. No `PGPASSFILE` or `.pgpass` file is written. It must exit 0 within `timeout_secs`. Each tool job is removed once it ended. A snapshot that cannot be taken fails the run before the guarded job starts, and the run is unwound. A guarded job that fails is unwound first, then the snapshot is restored with the legacy restore: a new database, then a swap. The report says the database is back at the label, or why it was not restored and the restore command. `melt deploy restore <spec.yaml> <label>` on a native spec runs the same restore. The spec is refused when the native fields are partial, a password secret or port is named, the volume is one of the database's own, the database is scaled, or the tool job's name is taken. The native provider keeps no `deployments.jsonl`, so a native restore is recorded in its report only.

Run once. A `run_once` job runs as any job does: only when a service changes. Once its record shows it ran to exit 0, every later run skips it and says `job <name>: skipped, run_once and the deployment record shows it ran to exit 0`, and `melt deploy plan` shows it kept. A run-once job that failed runs again. `run_once` on a legacy spec is refused, naming `skip_if_exists`.

The layout. A native `layout` needs `fastenv.registry`, and a `fastenv.registry` with no layout is refused. Before any mutation the deploy runs the provider preflight, then pushes each layout's image under its own repository path (`registry.example/app:1@sha256:...` goes to `<registry>/app`) by digest, never a tag. Every blob is checked against its digest before it is sent, and a blob the registry holds is not sent again. A layout that cannot be pushed fails the run with nothing deployed. The mapped spec names `<registry>/<repository>` and the digest, so the provider pulls the image from the node registry.

| Request | Outcome | Evidence |
| --- | --- | --- |
| Snapshot before the guarded job, restore after a failed migration | Built, advisory against the fixture provider. The test's operator plays the tools and the migration | `a_native_snapshot_is_taken_before_the_guarded_job_and_a_failed_migration_restores_it`, defeat run `defeat_a_native_deploy_without_the_snapshot_call_fails_the_restore_test` |
| Snapshot, restore and backup check on a real server through real brokers | Passed at grant tier on the developer host, advisory | `the_native_snapshot_restore_and_backup_check_pass_through_real_brokers_on_a_real_server_where_the_host_allows`, defeat run `defeat_run_a_broker_that_does_not_admit_the_jobs_peer_uid_refuses_the_dump` (`tests/native_snapshot_real.rs`) |
| Native snapshot fields | Parsed and refused by name | `a_native_snapshot_section_is_parsed_with_its_native_fields_and_refused_without_them` |
| `run_once` skips on a redeploy, runs again after a failure | Built, advisory against the fixture provider | `a_run_once_job_runs_on_the_first_deploy_and_is_skipped_on_a_redeploy`, `a_run_once_job_that_failed_runs_again`, defeat run `defeat_ignoring_the_run_once_guard_runs_the_job_twice` |
| Layout import, run by digest | Built, advisory against a test registry and the fixture provider | `a_native_layout_is_imported_into_the_node_registry_and_runs_by_digest`, `a_tampered_layout_is_refused_and_nothing_is_deployed` |
| `user` and `skip_if_exists` refusals | Point at `profile` and `run_once` | `the_user_and_skip_if_exists_refusals_point_at_their_native_replacements` |

Grant-tier run, 7 November 2026 (feature `melt-native-snapshot-grant-tier-run`). Advisory developer-host evidence, never protected-runner proof. `tests/native_snapshot_real.rs`, run by `melt/scripts/native-real-env.sh snapshot`, deploys a database service and a migration on the throwaway server with the installed `fastenv-ns`. The snapshot before the migration, `melt deploy restore` and `melt deploy backup` with its check into `melt_verify` all passed, each tool a job from the database's image with the snapshot volume and the broker volume mounted, reaching testpg only through real CCSD brokers. The tool jobs wrote the 0700 label directories on a registered volume. Core allowed every broker connection, 8 in all, because the job's host UID read through `SO_PEERCRED` across fastenv-ns was the session's principal. The defeat run gives the brokers' sessions to another UID, and the dump is refused before the migration runs. The database service there runs the image's `melt-pg-anchor`, a Postgres that answers the health check and holds no data. The data the snapshot takes is testpg's. The run found that the server keeps a scope after its incarnation is removed, so each tool job after the first is now a `replace` of the one before (`melt-runtime` `NativeJobs::start`, defeat run `JobDefeat::CreateOverEndedJob`). Not run: a native Postgres holding the data the snapshot takes, and a protected runner. The real server's node registry pull is not wired (`crates/fastenv/docs/service-seam.md`, "Not in this seam"), so a layout pushed to the node registry is not yet pulled by a real server.

## Compose ramp, as implemented

Feature `melt-deploy-compose-ramp`. Owner decision of 23 October 2026 (`docs/decisions.md`): Docker and Compose are an on-ramp and an off-ramp, never the production path. Code: `melt/crates/melt-cli/src/compose.rs`. Tests: its unit tests, `melt/crates/melt-cli/tests/compose.rs` (the real binary, files only) and `melt/crates/melt-runtime/tests/compose_ramp.rs` (the Docker adapter over the in-memory engine). Fixture: `melt/crates/melt-runtime/tests/fixtures/compose/supported.yaml`.

```sh
melt deploy import-compose compose.yaml [--release NAME] [--root DIR] [--cgroup DIR] [--out spec.yaml]
melt deploy export-compose spec.yaml [--out compose.yaml]
```

Both print a mapping report and exit 0 (mapped) or 2 (refused). The report has one line per field, sorted by path, as `mapped`, `note` or `refused`, so the same input gives the same text. Without `--out` the run is a dry run and writes nothing. A refused run writes nothing: the file is published only by an atomic rename after every check passes. The conversion never starts a container and the result is never started by it.

Import (Compose to spec). A published spec has no refusal and passes `Spec::parse`, the same admission `melt deploy` runs. The output names no provider, so it runs on the legacy launcher, the default. It keeps no implicit native selection.

| Compose field                                                            | Spec field or outcome                                                                                              |
| ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------ |
| `image` with a digest                                                    | `image`. A tag alone is refused, since a tag can move                                                              |
| `command`, `entrypoint` (list form)                                      | `args`, `entrypoint`. The string form and an empty list are refused                                                |
| `environment`                                                            | `env`. A secret-looking name, a value taken from the host, and `$VAR` interpolation are refused. `$$` is one `$`    |
| `user`                                                                   | `user`                                                                                                             |
| `network_mode: host` or `none`                                           | `network: host` (note: no confinement claim) or `private`. Any other value, or none stated, is refused             |
| `read_only`                                                              | `read_only_root`. Absent is written as `false` with a note, because Compose's default is writable                  |
| `stop_grace_period`, `mem_limit`, `pids_limit`, `cpus`                   | `stop_grace_secs`, `limits`. A value Melt cannot record exactly is refused                                         |
| named volumes, short or long form                                        | `volumes`. Bind mounts, options (`ro`), anonymous volumes, drivers and a volume used by two services are refused   |
| top-level secrets with `file`, listed on a service                       | `secrets`. `environment`, `external`, `content`, `uid`, `gid` and `mode` are refused                               |
| `depends_on` with `condition: service_healthy`                           | `after`. The list form, `service_started` and `service_completed_successfully` are refused                          |
| `x-melt-health`, `x-melt-ports`                                          | `health`, `ports`. A service with no `x-melt-health` is refused, because Melt needs a probe                        |
| `build`, `privileged`, `cap_add`, `security_opt`, `devices`, `pid`, `ipc`, `userns_mode`, `post_start`, `pre_stop`, `healthcheck`, `ports`, `env_file`, `restart`, `tmpfs`, `networks`, any other field or `x-` extension | Refused by name with a reason. Nothing is dropped silently |

Export (spec to Compose). It refuses jobs, `layout`, a native provider selection and the native service fields, an `after` that names a job, a `bridge` network, a release that is not a Compose project name, and a volume or secret name that two services would share in Compose's project-wide namespace. Then it checks itself: it imports the file it made and compares each workload field by field. A field lost, changed or added on the way out (a dropped secret, a swapped network, an added `privileged`) is refused as a false equivalent and no file is written.

Semantic loss that is reported, not hidden:

- Health. Compose's `healthcheck` runs a command in the container. Melt probes from outside. The probe travels in `x-melt-health`, which Docker does not evaluate. A Compose run has no health gate unless one is added by hand.
- Ports. `x-melt-ports` is carried and not enforced by Docker.
- Volume data. Only the declaration moves. The data in a Docker volume or under `<root>/volumes` is not copied.
- Host networking. `network_mode: host` shares the host network namespace on both sides. The Docker adapter's spec has no host network at all (`compose_ramp.rs`).

Not run, and why. No Docker engine, no registry and no launcher ran. The round trip is exact on the spec fields above and is proof of the conversion only. `compose_ramp.rs` runs the Docker adapter over the in-memory engine, so it is advisory and compares limits, volumes, network and privilege, not environment values (the engine state does not expose them) and not health. A real `docker compose up` of an exported file was not run. Open owner decisions, unchanged: whether the production default ever moves to the native provider, and whether `x-melt-health` should become a Compose `healthcheck` the engine can run. Neither is made here. Jobs have no Compose form, and a Compose service that is a one-shot job is imported as a service that needs a probe.
