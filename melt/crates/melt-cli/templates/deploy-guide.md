# First deploy of __NAME__

`melt new` wrote two deploy specs. `deploy/database.yaml` holds the database alone. `deploy/deploy.yaml` holds the whole release. Both run with `melt deploy` on one host, with no Docker daemon and no Kubernetes.

## What runs, in order

The `after` edges in `deploy/deploy.yaml` fix this order:

1. `initdb`, a job. It creates the Postgres data directory once. It is skipped when `PG_VERSION` exists.
2. `postgres`, a service. It listens on 127.0.0.1:5432. It is healthy once a real login as `postgres` works.
3. `seed`, a job. It runs `melt migrate seed` as the admin role against `superfield_app`.
4. `server`, a service. It serves the API on 127.0.0.1:8080 and answers `/health`.
5. `worker`, a service. It talks only to the server API. It holds no database setting.

## Before the first deploy

- Add the binaries `__NAME__-server` and `__NAME__-worker`. Each must answer `GET /health` on its `LISTEN_ADDR`. Each reads every secret from the `_FILE` path its `env` names.
- Build each binary static, for example with `--target x86_64-unknown-linux-musl`. `melt image build` refuses a dynamically linked binary.
- Put the schema in `db/seed.json`, the master seed `melt migrate seed` applies. The image build below puts it at `/app/web/seed.json`.
- Build the three images. Copy each printed digest into the matching `image:` line of `deploy/deploy.yaml`, in place of the 64 zeros.

```sh
melt image build --binary target/x86_64-unknown-linux-musl/release/__NAME__-server --out /srv/images/__NAME__-server
melt image build --binary target/x86_64-unknown-linux-musl/release/__NAME__-worker --out /srv/images/__NAME__-worker
melt image build --binary "$(command -v melt)" --assets db --out /srv/images/__NAME__-migrate
```

## The first deploy

1. Write the Postgres admin password to a host file that only you can read. No secret value goes in a spec.

   ```sh
   sudo install -d -m 0700 /etc/__NAME__
   sudo install -m 0600 /dev/stdin /etc/__NAME__/pgpass   # type the password, then Ctrl-D
   ```

2. Deploy the database alone. `initdb` runs once, then `postgres` starts.

   ```sh
   melt deploy deploy/database.yaml
   ```

3. Run `melt init-host` against that database. It is a host command, not a step of a spec. It reads the admin password from standard input, creates the application roles and databases, and writes the derived secrets under `--out`: `db/<role>.password` for each role and `kms/master.keys`. `--generate` prints a new recovery phrase. Store it offline. It is the only way to derive the same secrets again.

   ```sh
   sudo cat /etc/__NAME__/pgpass | melt init-host --port 5432 --out /etc/__NAME__/host --generate
   ```

4. Write the worker's API credential to `/etc/__NAME__/worker.cred`, mode 0600. How the server issues it is the app's own choice.

5. Deploy the whole release. The database is unchanged, so it is left alone. `seed` runs once `postgres` is healthy, then `server`, then `worker`.

   ```sh
   melt deploy deploy/deploy.yaml
   melt deploy status deploy/deploy.yaml
   ```

Every later release is step 5 alone, with new digests and a new `release` label.

## Limits

- Every workload is on the host network, and every address is 127.0.0.1. `melt deploy` does not yet name a bridge network and its peers.
- The release runs on one host. Two instances on separate hosts need more than `melt deploy` has today.
- One worker runs. Worker scaling and scheduled tasks are not in the spec.
- A rollback restores images and configuration. It cannot undo a schema change. A schema change goes through the seed job.
