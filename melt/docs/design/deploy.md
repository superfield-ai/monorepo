# Deploy: `melt deploy`

Status: built by `melt-manifests-deploy`. Step ordering (`after`) built by `melt-deploy-job-ordering`. Code: `crates/melt-cli/src/deploy.rs`. Tests: `crates/melt-cli/tests/deploy.rs` (the hello-service) and `platform/tests/deploy.rs` (Platform and Postgres, with a real Git round trip).

`melt deploy` runs one release on one host. It starts each workload as a digest-pinned OCI image on `melt-runtime` (`docs/design/runtime.md`). It needs no Kubernetes and no Docker daemon. The owner decided on 9 October 2026 that Melt targets neither (`docs/decisions.md`).

## Commands

- `melt deploy <spec.yaml>` rolls the release out and exits. The containers keep running, so the next command adopts them.
- `melt deploy status <spec.yaml>` prints the recorded release, and each service's health, process, current digest, and previous digest.
- `melt deploy stop <spec.yaml>` stops every service the spec names. Volumes, secrets, and records stay.

Exit codes: 0 when the release runs or nothing needed to change, 1 when the release failed and the last good release was restored, 2 when the spec or the host was refused before anything changed.

## The spec

One YAML file. Unknown fields are refused at every level.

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
    env: { PLATFORM_DB_USER: postgres }
    user: '10001:10001'
    network: host # private (the default) or host
    timeout_secs: 120
    secrets: { admin-password: /etc/melt/admin.password }
services: # rolled out in order
  - name: platform
    image: registry.example/platform:1@sha256:<64 hex>
    user: '10001:10001'
    network: host
    env: { PLATFORM_TOKEN_FILE: /run/secrets/token }
    secrets: { token: /etc/melt/platform.token }
    volumes: { data: /data }
    limits: { memory_mb: 512, pids: 256, cpu_millis: 1000 }
    read_only_root: true # the default
    stop_grace_secs: 10
    health: { kind: http, port: 8080, path: /health, deadline_secs: 60 }
```

- An image is named `name@sha256:<digest>`. A tag alone is refused. The tag is a label for people. A pull never sends it.
- A service needs a health check, `http` (a 2xx answer) or `tcp` (a connect). A job has none. It succeeds by exiting 0 within `timeout_secs` (600 by default).
- A secret is a host file. The service sees it as `/run/secrets/<name>`, on a read-only mount of its own directory. Other services never see it. `melt deploy` copies each secret to `<root>/secrets/<service>/`, mode 0400 and owned by the service's numeric user, and mounts that directory. A service that owns secrets or volumes needs a numeric `user` (`uid` or `uid:gid`), so the host files can be given to it.
- A variable whose name ends in `PASSWORD`, `PASSWD`, `TOKEN`, `SECRET`, `PRIVATE_KEY`, `API_KEY`, or `MASTER_KEY` is refused in `env`. A secret never travels in an environment variable. A `_FILE` variable names the path of a mounted secret, and the program reads it. Platform reads `PLATFORM_TOKEN_FILE` and `PLATFORM_DB_PASSWORD_FILE`. Postgres reads `POSTGRES_PASSWORD_FILE`.
- A volume is a host directory at `<root>/volumes/<service>/<name>`, read-write, mode 0700, owned by the service's user. It survives every release.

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

## Running a program of the image: Postgres as a plain process

Built by `melt-deploy-postgres-workload`. Tests: `crates/melt-cli/tests/deploy_postgres.rs`, with the pinned `testpg` image, as an ordinary user.

- `entrypoint: [program, ..]` replaces the image's entrypoint (the Docker `--entrypoint`). The image's own command is dropped unless `args` is given. On the unprivileged tier the program runs with the image's own loader.
- `wrap: [path, ..]` names programs of the image that another program of the image starts through a shell, like `postgres` under `initdb`. The unprivileged tier replaces each with a script that runs it under the image's loader (the code `testpg` uses, `plain::Image::wrap`). The service may then run the host's `/bin/sh` and read `/bin`, `/usr`, `/lib`, `/lib64`.
- `host_read: [path, ..]` names host paths the workload may read on the unprivileged tier, for a program that opens a fixed absolute path. Postgres needs `/usr/share/zoneinfo`. Nothing else of the host is readable except `/etc/passwd`, `/etc/group`, and `/etc/nsswitch.conf`, which a program reads to look up its own user. A uid with no passwd entry is served by the image's `libnss_wrapper.so` (preloaded, with the entry and the wrapped programs), the same way `testpg` does it.
- Jobs only: `volumes_of: <service>` puts the job's volumes in that service's volume directory, so a job and a service share one. `skip_if_exists: <path>` names a file inside one of the job's volumes. The job is skipped when the file exists, which makes a one-shot setup run once: `melt deploy` prints `job initdb: skipped, <host path> exists`.
- There is no mount namespace on the unprivileged tier, so a mount target is not a real path. Every argument and environment value that is a mount target or an image volume path, or `name=<such a path>`, is rewritten to the host directory that backs it (`-D /var/lib/postgresql/data`, `--pwfile=/run/secrets/pw`). Other tiers have the real path and do not rewrite.
- A run that changes `entrypoint`, `wrap`, or `host_read` changes the service's fingerprint. A spec without them keeps its old fingerprint.

```yaml
release: db-1
runtime: { root: /home/me/melt, cgroup: /sys/fs/cgroup/melt }
jobs:
  - name: initdb
    image: registry-1.docker.io/library/postgres:16@sha256:<64 hex>
    entrypoint: [/usr/lib/postgresql/16/bin/initdb]
    args: [-D, /var/lib/postgresql/data, -U, postgres, --auth=scram-sha-256, -E, UTF8, --locale=C, '--pwfile=/run/secrets/pgpass']
    wrap: [/usr/lib/postgresql/16/bin/postgres]
    host_read: [/usr/share/zoneinfo]
    network: host
    volumes_of: postgres
    volumes: { data: /var/lib/postgresql/data }
    skip_if_exists: /var/lib/postgresql/data/PG_VERSION
    secrets: { pgpass: /home/me/melt-secrets/pgpass }
services:
  - name: postgres
    image: registry-1.docker.io/library/postgres:16@sha256:<64 hex>
    entrypoint: [/usr/lib/postgresql/16/bin/postgres]
    args: [-D, /var/lib/postgresql/data, -c, listen_addresses=127.0.0.1, -p, '5432', -c, unix_socket_directories=, -c, dynamic_shared_memory_type=mmap]
    host_read: [/usr/share/zoneinfo]
    network: host
    volumes: { data: /var/lib/postgresql/data }
    health: { kind: tcp, port: 5432, deadline_secs: 120 }
```

Limits found by the test. The TCP probe is healthy when the port accepts, a moment before the server accepts queries (`57P03`), so a client retries. `dynamic_shared_memory_type=mmap` and `unix_socket_directories=` keep Postgres off `/dev/shm` and a socket directory that Landlock does not allow. The job runs again whenever any service changed, so `skip_if_exists` is what keeps `initdb` from running twice.

## One run

1. Parse and check the spec. Open the runtime. Make sure every image is in its store, verified by digest: imported from its `layout`, or pulled from its registry over TLS that trusts the host's CA bundle (`SSL_CERT_FILE` or the usual paths).
2. Copy the secrets and make the volumes. Work out each service's fingerprint: a hash of its whole configuration and of each secret's contents. A service changed when its fingerprint is not the one recorded for the last release, or when it does not run healthy on its digest. If nothing changed, the run ends here with "nothing to change". It starts no job, writes no record, and touches no container. This is how the same release twice changes nothing, and how a service that died is repaired by running its release again.
3. Run each job to the end. A job that fails or runs too long stops the run. With no `after`, every job runs before any service changes, so a failed job changes no service.
4. Roll out the changed services in order (the order of "Ordering: `after`"). A service on a private network starts beside the old one, and the old one keeps serving until the new one is healthy. A service on the host network stops first, because the new container would fight the old one for its ports.
5. Check every service again. If one failed to become healthy, or is unhealthy after the rollout, the run rolls back: each service it replaced is deployed again from the configuration recorded for the last release, and a service that was new in this release is stopped. The exit code is 1.
6. On success, write `<root>/deploy/current.json` (the release, and each service's fingerprint and spec entry) by atomic replace, and append a line to `<root>/deploy/deployments.jsonl`. Leave the containers running.

Neither file holds a secret.

## Operator order for a new host

1. `melt deploy` a spec with the database alone. Its admin password is a mounted secret.
2. `melt init-host` against that database. It creates the application roles and writes their passwords as files (`db/<role>.password`) and the key file (`kms/master.keys`).
3. `melt deploy` the full spec. A job with `after: <database>` seeds the schema as the admin role, once the database is healthy in the same run. The services read their role's password file. The database is unchanged, so it is left alone.

## Limits

- The services that talk to each other (the API edge and Postgres) run on the host network, because the launcher has no veth, bridge, or per-container policy yet. The database listens on 127.0.0.1 only. A network policy per container is pending, so DEPLOY-C-030, ENV-C-007, ENV-C-021, and WORKER-C-006 stay pending in the ledger.
- Platform's Git worker is a child of the API edge, one image and one container. A separate worker workload needs a Platform change.
- A rollback restores images and configuration. It cannot undo what a new image did to a volume or to the database schema. A schema change goes through the seed job and the migration policy (`docs/engineering-plan.md`, M2).
- A secret that rotates changes the fingerprint, so the service is redeployed. A rollback to an older release reads the current secret files.
- A service the spec no longer names keeps running. `melt deploy stop` only stops services in the spec it is given.
- One host. Two frontend instances on separate hosts (ENV-C-021) need more than this.
- Scheduled jobs and a labeled snapshot before a migration (M9) are not built.
