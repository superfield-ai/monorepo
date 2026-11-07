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

A database password always comes from CCSD, Superfield's credential manager. No app workload holds one in a file, a mount or its environment. `seed` and `server` each name a `database` block. `melt deploy` gives each one only its own CCSD Postgres broker endpoint, a local socket that serves its role and asks CCSD for every connection.

1. Write the Postgres admin password to a host file that only you can read. It is the database server's own password: `initdb` and the `postgres` health check read it. No app workload mounts it, and no secret value goes in a spec.

   ```sh
   sudo install -d -m 0700 /etc/__NAME__
   sudo install -m 0600 /dev/stdin /etc/__NAME__/pgpass   # type the password, then Ctrl-D
   ```

2. Deploy the database alone. `initdb` runs once, then `postgres` starts.

   ```sh
   melt deploy deploy/database.yaml
   ```

3. Start CCSD with a store, with your UID as its administrator and the broker's UID as the Postgres broker of provider `melt-pg`. Keep it running. It prints `created store ... with store id HEX`. Later starts open the same store with `--store-id HEX` in place of `--create-store`.

   ```sh
   ccsd --socket /var/lib/ccsd/__NAME__/core.sock --allow-uid "$(id -u)" --allow-uid BROKER_UID \
     --allow-uid 65532 --store /var/lib/ccsd/__NAME__/store --create-store --admin "$(id -u)" \
     --pg-broker BROKER_UID=melt-pg
   ```

   Then write the CCSD policy and apply it with `ccsd-ctl`, as yourself. Put the store ID CCSD printed in place of `STORE_ID`. The policy lets the workloads' UID reach the paths `/melt/db/postgres` and `/melt/db/app_rw` through a broker, at tier 1, to the upstream `127.0.0.1:5432`, for sessions of at most 60 seconds. CCSD takes it only from its administrator. It refuses anyone else and names their UID.

   ```sh
   cat > /var/lib/ccsd/__NAME__/policy.json <<'EOF'
   {
     "store_id": "STORE_ID",
     "policy_epoch": 1,
     "roster_epoch": 1,
     "rules": [
       {
         "id": "melt-db",
         "kind": "allow",
         "actions": ["authorize"],
         "uids": [65532],
         "paths": ["/melt/db/postgres", "/melt/db/app_rw"],
         "tiers": [1],
         "max_local_lifetime_secs": 60,
         "scopes": ["connect"],
         "destinations": ["127.0.0.1:5432"],
         "delivery_modes": ["ccsd-proxy"]
       }
     ]
   }
   EOF
   ccsd-ctl --socket /var/lib/ccsd/__NAME__/core.sock policy apply /var/lib/ccsd/__NAME__/policy.json
   ```

   A later policy change raises `policy_epoch`. CCSD refuses the same or a lower epoch.

4. Run `melt init-host` against that database. It is a host command, not a step of a spec. It reaches Postgres only as the admin role through that role's CCSD brokers, one per database it touches, and reads no admin password. It creates the application roles and databases, and stores every role password in CCSD for the workloads' UID. It writes one file under `--out`, the KMS key `kms/master.keys`, which is a key and not a password. `--generate` prints a new recovery phrase. Store it offline. It is the only way to derive the same secrets again.

   Before it runs, the admin password must be in CCSD at `/melt/db/postgres`, a Tier 1 vault entry of provider `melt-pg`. One admin broker must also serve each database init-host touches: `postgres`, `superfield_app`, `superfield_analytics` and `superfield_audit`. Each is a `ccsd-pg-broker` with `--path /melt/db/postgres --role postgres --database <db>`, under a session bound as in step 5 for the UID that runs `melt init-host`. Not built yet: a shipped command that imports the admin password into CCSD. Neither `ccsd-ctl` nor `melt` has one, so today only a CCSD administrator's vault import over the socket does it.

   ```sh
   sock=/var/lib/ccsd/__NAME__/core.sock
   melt init-host --out /etc/__NAME__/host --ccsd-socket "$sock" --owner-uid 65532 --generate \
     --admin-broker postgres=/var/lib/ccsd/__NAME__/pg/init-postgres:5432 \
     --admin-broker superfield_app=/var/lib/ccsd/__NAME__/pg/init-superfield_app:5432 \
     --admin-broker superfield_analytics=/var/lib/ccsd/__NAME__/pg/init-superfield_analytics:5432 \
     --admin-broker superfield_audit=/var/lib/ccsd/__NAME__/pg/init-superfield_audit:5432 </dev/null
   ```

   `melt init-host` refuses by name, before any change, a database with no broker, a broker with nothing listening, and anything on standard input with `--generate`.

5. Bind a CCSD session for each workload with a `database` block, then start its `ccsd-pg-broker` on the endpoint the block names. `ccsd-ctl session bind` runs as you, the administrator. The session's principal is the workload's UID, 65532, and CCSD checks the policy for that UID. `--digest` is the image digest you copied into `deploy/deploy.yaml` for that workload. The command prints the broker's `--session-id` and `--incarnation-id` flags. Run each broker as the broker's UID, with its `--socket-dir` already created and owned by that UID.

   ```sh
   sock=/var/lib/ccsd/__NAME__/core.sock
   seed=$(ccsd-ctl --socket "$sock" session bind --workload seed --uid 65532 --path /melt/db/postgres \
     --destination 127.0.0.1:5432 --scope connect --digest sha256:MIGRATE_DIGEST)
   ccsd-pg-broker --core-socket "$sock" --broker-uid BROKER_UID $seed \
     --socket-dir /var/lib/ccsd/__NAME__/pg/seed --socket-number 5432 --upstream 127.0.0.1:5432 \
     --path /melt/db/postgres --database superfield_app --role postgres --scope connect &

   server=$(ccsd-ctl --socket "$sock" session bind --workload server --uid 65532 --path /melt/db/app_rw \
     --destination 127.0.0.1:5432 --scope connect --digest sha256:SERVER_DIGEST)
   ccsd-pg-broker --core-socket "$sock" --broker-uid BROKER_UID $server \
     --socket-dir /var/lib/ccsd/__NAME__/pg/server --socket-number 5432 --upstream 127.0.0.1:5432 \
     --path /melt/db/app_rw --database superfield_app --role app_rw --scope connect &
   ```

6. Write the worker's API credential to `/etc/__NAME__/worker.cred`, mode 0600. How the server issues it is the app's own choice.

7. Deploy the whole release. The database is unchanged, so it is left alone. `melt deploy` refuses a `database` block whose broker endpoint has no listener, before any change. `seed` runs once `postgres` is healthy, then `server`, then `worker`.

   ```sh
   melt deploy deploy/deploy.yaml
   melt deploy status deploy/deploy.yaml
   ```

Every later release is step 7 alone, with new digests and a new `release` label.

## The lower-security opt-in

A `database` block may name `credentials: ccsd-env-lower-security`, with `host` and `port` in place of `endpoint`. CCSD would then set `MELT_DB_PASSWORD` in the workload's environment at activation, and the workload would hold the password. `melt init-host --ccsd-env-lower-security` stores the passwords for it. `melt deploy` refuses it today, by name, before any change: CCSD sets the variable only at a fastenv activation, and no wire message carries it to `melt deploy`.

## Limits

- CCSD's daemon does not start or supervise a broker, so step 5 starts each one by hand. A bound CCSD session lasts at most 60 seconds unless something renews it, and nothing renews it until CCSD's lifecycle watcher does. Until then a broker serves its workload for that long only, and step 5 is repeated for each run.
- `ccsd-ctl session bind` states the workload's image digest. No lifecycle watcher observed the workload, so CCSD trusts the administrator's statement.

- Every workload is on the host network, and every address is 127.0.0.1. `melt deploy` does not yet name a bridge network and its peers.
- The release runs on one host. Two instances on separate hosts need more than `melt deploy` has today.
- One worker runs. Worker scaling and scheduled tasks are not in the spec.
- A rollback restores images and configuration. It cannot undo a schema change. A schema change goes through the seed job.
