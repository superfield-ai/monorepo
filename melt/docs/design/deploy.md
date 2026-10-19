# Deploy: `melt deploy`

Status: built by `melt-manifests-deploy`. Code: `crates/melt-cli/src/deploy.rs`. Tests: `crates/melt-cli/tests/deploy.rs` (the hello-service, on the unprivileged tier as an ordinary user) and `platform/tests/deploy.rs` (Platform and Postgres, with a real Git round trip).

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
jobs: # one-shot workloads, run in order before any service changes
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
- A service needs a health check, `http` (a 2xx answer), `tcp` (a connect), or `pg` (a real Postgres login). A `pg` check names `user`, `database`, and `password_secret`, which must name a mounted secret; a server that still answers `57P03` "starting up" or rejects the credential is not healthy. A job has none. It succeeds by exiting 0 within `timeout_secs` (600 by default).
- A secret is a host file. The service sees it as `/run/secrets/<name>`, on a read-only mount of its own directory. Other services never see it. `melt deploy` copies each secret to `<root>/secrets/<service>/`, mode 0400 and owned by the service's numeric user, and mounts that directory. A service that owns secrets or volumes needs a numeric `user` (`uid` or `uid:gid`), so the host files can be given to it.
- A variable whose name ends in `PASSWORD`, `PASSWD`, `TOKEN`, `SECRET`, `PRIVATE_KEY`, `API_KEY`, or `MASTER_KEY` is refused in `env`. A secret never travels in an environment variable. A `_FILE` variable names the path of a mounted secret, and the program reads it. Platform reads `PLATFORM_TOKEN_FILE` and `PLATFORM_DB_PASSWORD_FILE`. Postgres reads `POSTGRES_PASSWORD_FILE`.
- A volume is a host directory at `<root>/volumes/<service>/<name>`, read-write, mode 0700, owned by the service's user. It survives every release.

## One run

1. Parse and check the spec. Open the runtime. Make sure every image is in its store, verified by digest: imported from its `layout`, or pulled from its registry over TLS that trusts the host's CA bundle (`SSL_CERT_FILE` or the usual paths).
2. Copy the secrets and make the volumes. Work out each service's fingerprint: a hash of its whole configuration and of each secret's contents. A service changed when its fingerprint is not the one recorded for the last release, or when it does not run healthy on its digest. If nothing changed, the run ends here with "nothing to change". It starts no job, writes no record, and touches no container. This is how the same release twice changes nothing, and how a service that died is repaired by running its release again.
3. Run each job to the end. A job that fails or runs too long stops the run before any service changes.
4. Roll out the changed services in order. A service on a private network starts beside the old one, and the old one keeps serving until the new one is healthy. A service on the host network stops first, because the new container would fight the old one for its ports. On the unprivileged tier every service is on the host network, because the tier has no network namespace, so every replaced service stops first there.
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

1. `melt deploy` a spec with the database alone. Its admin password is a mounted secret.
2. `melt init-host` against that database. It creates the application roles and writes their passwords as files (`db/<role>.password`) and the key file (`kms/master.keys`).
3. `melt deploy` the full spec. A job seeds the schema as the admin role. The services read their role's password file. The database is unchanged, so it is left alone.

## Limits

- The services that talk to each other (the API edge and Postgres) run on the host network, because `melt deploy` does not yet name `network: bridge` and its peers. The launcher has the bridge (`docs/design/runtime.md`, "Bridge network"). The database listens on 127.0.0.1 only. A network policy per container is pending, so DEPLOY-C-030, ENV-C-007, ENV-C-021, and WORKER-C-006 stay pending in the ledger.
- Platform's Git worker is a child of the API edge, one image and one container. A separate worker workload needs a Platform change.
- A rollback restores images and configuration. It cannot undo what a new image did to a volume or to the database schema. A schema change goes through the seed job and the migration policy (`docs/engineering-plan.md`, M2).
- A secret that rotates changes the fingerprint, so the service is redeployed. A rollback to an older release reads the current secret files.
- A service the spec no longer names keeps running. `melt deploy stop` only stops services in the spec it is given.
- One host. Two frontend instances on separate hosts (ENV-C-021) need more than this.
- Scheduled jobs and a labeled snapshot before a migration (M9) are not built.
