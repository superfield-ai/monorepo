# First deploy of __NAME__

`melt new` wrote two deploy specs. `deploy/database.yaml` holds the database alone. `deploy/deploy.yaml` holds the whole release. Both run with `melt deploy` on one host, with no Docker daemon and no Kubernetes.

## What runs, in order

The `after` edges in `deploy/deploy.yaml` fix this order:

1. `initdb`, a job. It creates the Postgres data directory once, with a verifier of the admin password that CCSD gives it. It is skipped when `PG_VERSION` exists.
2. `postgres`, a service. It listens on 127.0.0.1:5432. It is healthy once a real login as `postgres` through the admin role's CCSD broker works.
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

A database password always comes from CCSD, Superfield's credential manager. No workload holds one in a file, a mount or its environment, and no password is ever a host file, the Postgres server's own admin password included. `initdb` gets only a SCRAM-SHA-256 verifier of that password from CCSD. Every admin login, the `postgres` health check and `melt init-host` included, goes through the admin role's CCSD Postgres broker. `seed` and `server` each name a `database` block. `melt deploy` gives each one only its own broker endpoint, a local socket that serves its role and asks CCSD for every connection.

Every step uses shipped commands: `ccsd`, `ccsd-ctl`, `ccsd-pg-broker` and `melt`. You run them as yourself, CCSD's administrator, except each broker, which runs as the broker's UID.

These hand steps are for the host that serves the release. A dev run of a `provider: fastenv` spec needs none of steps 1 to 4: `melt dev up <spec> --root <dir> --relay <file>` starts a CCSD of its own on a new store under `<dir>/ccsd`, applies a development policy, imports a generated admin password that no file, argument or environment variable ever holds, and starts the admin role's brokers. `melt dev stop <dir>` removes all of it. `melt dev run` and `melt dev hold` do the same. The spec's `root` and CCSD socket are then under `<dir>`, written as `@ROOT@/...`.

1. Start CCSD with a store, with your UID as its administrator and the broker's UID as the Postgres broker of provider `melt-pg`. Keep it running. It prints `created store ... with store id HEX`. Later starts open the same store with `--store-id HEX` in place of `--create-store`.

   ```sh
   ccsd --socket /var/lib/ccsd/__NAME__/core.sock --allow-uid "$(id -u)" --allow-uid BROKER_UID \
     --allow-uid 65532 --store /var/lib/ccsd/__NAME__/store --create-store --admin "$(id -u)" \
     --pg-broker BROKER_UID=melt-pg
   ```

2. Import the Postgres admin password into CCSD with `ccsd-ctl vault import`. It is the database server's own password. It is a Tier 1 vault entry at `/melt/db/postgres` for the brokers of provider `melt-pg`, owned by your UID, the UID that runs `melt deploy` and `melt init-host`. The command reads the password once, from a prompt with echo off, or from standard input. It never takes it as an argument, a file or an environment variable, and it never prints it. It makes the vault when there is none. Nobody needs to know this password, because every login goes through a broker, so let a generator make it:

   ```sh
   sock=/var/lib/ccsd/__NAME__/core.sock
   openssl rand -base64 32 | ccsd-ctl --socket "$sock" vault import --path /melt/db/postgres \
     --owner-uid "$(id -u)" --tier 1 --provider melt-pg
   ```

   CCSD takes the import only from its administrator. It refuses anyone else and names their UID. A second import of the same path is refused by name and changes nothing. Add `--replace` only when you mean to replace the password, and then change it in Postgres too.

3. Write the CCSD policy and apply it with `ccsd-ctl`. Put the store ID CCSD printed in place of `STORE_ID`, and your UID (`id -u`) in place of each `OPERATOR_UID`. The policy has three rules. `melt-db` lets the workloads' UID reach `/melt/db/postgres` and `/melt/db/app_rw` through a broker. `melt-admin` lets you reach `/melt/db/postgres` through a broker, for the health check and `melt init-host`, and lets `melt deploy` prepare the session of `initdb`. Both are at tier 1, for sessions of at most 60 seconds. Both are limited to the destination `127.0.0.1:5432`. A broker names its upstream as its destination. The session of `initdb` names the `destination` of `scram_verifier` in the specs. To move Postgres, change that field and both rules together. CCSD refuses a session that names another destination with `Policy(Destination)`. It refuses one that names none with `Policy(MissingValue)`. `melt-db-bootstrap` lets you have a SCRAM-SHA-256 verifier of `/melt/db/postgres`, for `initdb`, and never the password. CCSD takes the policy only from its administrator.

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
       },
       {
         "id": "melt-admin",
         "kind": "allow",
         "actions": ["authorize"],
         "uids": [OPERATOR_UID],
         "paths": ["/melt/db/postgres"],
         "tiers": [1],
         "max_local_lifetime_secs": 60,
         "scopes": ["connect"],
         "destinations": ["127.0.0.1:5432"],
         "delivery_modes": ["ccsd-proxy"]
       },
       {
         "id": "melt-db-bootstrap",
         "kind": "allow",
         "actions": ["release"],
         "uids": [OPERATOR_UID],
         "paths": ["/melt/db/postgres"],
         "tiers": [1],
         "delivery_modes": ["scram-verifier"]
       }
     ]
   }
   EOF
   ccsd-ctl --socket /var/lib/ccsd/__NAME__/core.sock policy apply /var/lib/ccsd/__NAME__/policy.json
   ```

   A later policy change raises `policy_epoch`. CCSD refuses the same or a lower epoch.

4. Start the admin role's broker for the `postgres` health check. `ccsd-ctl session bind` binds a session whose principal is you, and prints the broker's `--session-id` and `--incarnation-id` flags. `--digest` names the Postgres image in the specs. Run each broker in this guide as the broker's UID, with its `--socket-dir` already created and owned by that UID.

   ```sh
   pg=sha256:ca0bd484cb98bf4b24eb1010e73fb3fcbd6714d240fbc1a10eea5b7dbecb641d
   health=$(ccsd-ctl --socket "$sock" session bind --workload health --uid "$(id -u)" --path /melt/db/postgres \
     --destination 127.0.0.1:5432 --scope connect --digest "$pg")
   ccsd-pg-broker --core-socket "$sock" --broker-uid BROKER_UID $health \
     --socket-dir /var/lib/ccsd/__NAME__/pg/health --socket-number 5432 --upstream 127.0.0.1:5432 \
     --path /melt/db/postgres --database postgres --role postgres --scope connect &
   ```

5. Deploy the database alone. `initdb` runs once, with only CCSD's verifier of the admin password. Then `postgres` starts, and its health check logs in through the broker of step 4. `melt deploy` refuses, before any change, a CCSD socket that is not there and a health broker that nothing serves.

   ```sh
   melt deploy deploy/database.yaml
   ```

6. Run `melt init-host` against that database. It is a host command, not a step of a spec. It reaches Postgres only as the admin role through that role's CCSD brokers, one per database it touches, and reads no admin password. It creates the application roles and databases, and stores every role password in CCSD for the workloads' UID. With `--out` it writes one file there, the KMS key `kms/master.keys`, which is a key and not a password. `--generate` prints a new recovery phrase. Store it offline. It is the only way to derive the same secrets again.

   First start one admin broker for each database init-host touches: `postgres`, `superfield_app`, `superfield_analytics` and `superfield_audit`. Each session's principal is you, because you run `melt init-host`.

   ```sh
   for db in postgres superfield_app superfield_analytics superfield_audit; do
     ids=$(ccsd-ctl --socket "$sock" session bind --workload "init-$db" --uid "$(id -u)" \
       --path /melt/db/postgres --destination 127.0.0.1:5432 --scope connect --digest "$pg")
     ccsd-pg-broker --core-socket "$sock" --broker-uid BROKER_UID $ids \
       --socket-dir "/var/lib/ccsd/__NAME__/pg/init-$db" --socket-number 5432 --upstream 127.0.0.1:5432 \
       --path /melt/db/postgres --database "$db" --role postgres --scope connect &
   done
   melt init-host --out /etc/__NAME__/host --ccsd-socket "$sock" --owner-uid 65532 --generate \
     --admin-broker postgres=/var/lib/ccsd/__NAME__/pg/init-postgres:5432 \
     --admin-broker superfield_app=/var/lib/ccsd/__NAME__/pg/init-superfield_app:5432 \
     --admin-broker superfield_analytics=/var/lib/ccsd/__NAME__/pg/init-superfield_analytics:5432 \
     --admin-broker superfield_audit=/var/lib/ccsd/__NAME__/pg/init-superfield_audit:5432 </dev/null
   ```

   `melt init-host` refuses by name, before any change, a database with no broker, a broker with nothing listening, and anything on standard input with `--generate`.

   To rotate later with `--out`, run `melt init-host` again with the same phrase, `--epoch` one higher, an empty `--out`, and `--previous-keys` naming the `kms/master.keys` of the epoch before. Above epoch 1 `--previous-keys` is required. The new key file holds every older master key version plus the new one, so data sealed before the rotation still opens. init-host refuses, before any change, a previous key file that is missing, readable by other users, malformed, or already holding a version at or above the new epoch.

   A host that may keep no key in a file passes `--kms-ccsd-path /melt/kms/master-keys --epoch 1` in place of `--out`. init-host then writes no file. It stores every master key version, 1 to `--epoch`, in CCSD at that path for `--owner-uid`. The path holds at most 128 bytes, and each of its parts only letters, digits, `_` and `-`, so it has no dot. With this form `--epoch` is required and no flag but `--admin-broker` is given twice. `--generate` works at epoch 1 only, on a new host.

   To rotate, run it again with the same phrase on standard input and `--epoch` one higher. init-host refuses, before any change, an epoch it has already used for that path and a phrase other than the stored one. If a run fails after it started to change things, run it again with `--epoch` one higher. A path another UID owns cannot be reused.

   If a first run with `--generate` fails, nobody saw its phrase. On a new host, run it again with `--generate --recover-failed-generate --epoch 1`. It is refused unless CCSD records a `--generate` run at the path that stored no keyring and no run with a given phrase. After a run with a given phrase, `--generate` is refused at that path: use that phrase or another path. Never use it on a host whose keys are already stored elsewhere. Read "Rotating the master key" in melt's `docs/design/deploy.md` first.

   The app releases the keys from CCSD itself. Any workload that runs as the owner UID and can reach the CCSD core socket can release them too. Put this rule in the policy of step 3. If that policy is applied already, raise `policy_epoch` and apply it again:

   ```json
   {
     "id": "melt-kms",
     "kind": "allow",
     "actions": ["release"],
     "uids": [65532],
     "paths": ["/melt/kms/master-keys"],
     "tiers": [0],
     "delivery_modes": ["socket-release"]
   }
   ```

7. Bind a CCSD session for each workload with a `database` block, then start its `ccsd-pg-broker` on the endpoint the block names. The session's principal is the workload's UID, 65532, and CCSD checks the policy for that UID. `--digest` is the image digest you copied into `deploy/deploy.yaml` for that workload.

   ```sh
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

8. Write the worker's API credential to `/etc/__NAME__/worker.cred`, mode 0600. How the server issues it is the app's own choice.

9. Deploy the whole release. The database is unchanged, so it is left alone, and `initdb` is skipped. `melt deploy` refuses a `database` block whose broker endpoint has no listener, before any change. `seed` runs once `postgres` is healthy, then `server`, then `worker`.

   ```sh
   melt deploy deploy/deploy.yaml
   melt deploy status deploy/deploy.yaml
   ```

Every later release is step 9 alone, with new digests and a new `release` label, and the health broker of step 4 and the brokers of step 7 running.

## A dev deployment

`runbooks/deployment-dev.yaml` brings the server up on one developer host through `melt dev up`, and records each step. It uses `deploy/dev.yaml` and `deploy/dev.relay.json`. There is no database and no CCSD. The host needs the fastenv host grant and a delegated cgroup v2 subtree, and you are not root.

1. Build the server image into the layout the spec names, once for each new build:

   ```sh
   mkdir -p -m 700 /var/tmp/melt-dev/__NAME__
   melt image build --binary target/x86_64-unknown-linux-musl/release/__NAME__-server \
     --out /var/tmp/melt-dev/__NAME__/layouts/server
   ```

2. Put the digest it prints on the `image:` line of `deploy/dev.yaml`, in place of the old one.

3. Make the key that seals the runbook records, once. The command refuses to replace a key file:

   ```sh
   mkdir -p ~/.config/__NAME__
   (umask 077 && set -C && printf '1:%s\n' "$(openssl rand -hex 32)" > ~/.config/__NAME__/dev-runbook.keys)
   ```

4. Run the four steps from the app root. `SERVER_DIGEST` is the digest of step 1:

   ```sh
   export MELT_ENV=dev
   export MELT_RUNBOOK=runbooks/deployment-dev.yaml
   export MELT_DIGEST=sha256:SERVER_DIGEST
   export MELT_STATE_DIR=/var/tmp/melt-dev/__NAME__/runbook-state
   export MELT_KEYFILE="$HOME/.config/__NAME__/dev-runbook.keys"
   melt runbook step dev:image-provenance
   melt runbook step dev:preflight
   melt runbook step dev:deploy
   melt runbook step dev:verify-postflight
   melt runbook status
   ```

`dev:preflight` fails when no service of `deploy/dev.yaml` pins `MELT_DIGEST`. `dev:deploy` leaves a process that holds the run. `dev:verify-postflight` asks that process whether the server is ready, with `melt dev status /var/tmp/melt-dev/__NAME__/run`, and fails when no service of the running spec pins `MELT_DIGEST`. The server then answers on 127.0.0.1:18080. End the run with `melt dev stop /var/tmp/melt-dev/__NAME__/run`. The records in the state directory stay.

- Run `melt dev stop /var/tmp/melt-dev/__NAME__/run` before you run the steps for a new digest, after an interrupt, and before the next `dev:deploy` whenever you ran `melt dev up` yourself. `melt dev up` refuses a run root that is not empty.
- A bring-up that fails by itself leaves no run. Fix the cause and run the four steps again. An interrupt of `melt runbook step` does not stop `melt dev up`, which can still bring the run up.
- If the process that holds the run was killed, `melt dev stop` says it is gone and the root remains, and nothing tears it down. `melt dev check-clean --base /var/tmp/melt-dev/__NAME__` names the root, and the processes and sockets of the run that it finds. It removes nothing, and it does not look for the run's fastenv cgroup. `melt dev up` refuses the root while it is there.
- `melt runbook step` shows only the last line a failed command printed. Run that step's command yourself to see the rest.
- A passed `dev:deploy` does not run again for the same digest. After a stop, or to go back to a digest that already passed, stop the current run first with `melt dev stop /var/tmp/melt-dev/__NAME__/run`. Then put that digest in `deploy/dev.yaml`, export it again as `MELT_DIGEST`, run the command of `dev:deploy` from the runbook yourself, and run `dev:verify-postflight`. A new digest starts all four steps again.

## The lower-security opt-in

A `database` block may name `credentials: ccsd-env-lower-security`, with `host`, `port` and `ccsd_socket` in place of `endpoint`. It is a lower-security option for development only. The broker stays the default. CCSD sets `MELT_DB_PASSWORD` in the workload's environment at activation, and the workload holds the password. `melt init-host --ccsd-env-lower-security` stores the passwords for it. Only the native provider (`provider: fastenv`) delivers it: `melt deploy` binds the workload's CCSD session between prepare and activate. CCSD refuses it by name unless its policy is a Development profile, and the legacy launcher refuses it by name before any change.

## Secrets of a scaled worker

The specs `melt new` wrote run one worker and do not scale it. A service with `scale` (`provider: fastenv`) names each secret as a host file, or as a CCSD static secret, which no host file holds:

```yaml
secrets:
  model-key: { ccsd: /__NAME__/model-key, ccsd_socket: /var/lib/ccsd/__NAME__/core.sock }
```

Set CCSD up before the scheduler starts:

- The UID that runs `melt deploy scheduler` is one of the daemon's `--allow-uid` UIDs.
- A CCSD administrator stores the value for that UID, with CCSD's `SecretStore` call. `ccsd-ctl` has no command for it yet.
- The CCSD policy has an `allow` rule for action `release` that names that UID, the path and Tier 0. A `team` policy's rule also names the delivery mode `socket-release`.
- CCSD runs. `melt deploy plan` and `melt deploy` refuse a `ccsd_socket` that accepts no connection.

What to expect:

- Each replica reads the secret from its own lease socket, with `ReplicaLease::read_secret`.
- `melt deploy scheduler` exits 1, naming the secret, when it cannot reach CCSD, gets no answer in time or is refused at its start. Run it under a process supervisor that starts it again.
- While it runs, a replica whose release fails is not started. The scheduler prints `released` and `failed` lines and no reason. It tries again after a growing delay of up to 5 minutes. Running replicas keep what they read.
- A scheduler that cannot start revokes no certificate of an earlier one's replicas. Restore CCSD, or remove the CCSD `secrets` entries from the spec. Start the scheduler. Once it is ready, run `melt deploy stop`.

Change a value or go back:

- To change a value, store it again at the same path for the same UID. A new version reaches the next replica the scheduler starts. To replace every replica, run `melt deploy stop`, then `melt deploy`, then start the scheduler. `melt deploy stop` ends every workload of the spec.
- To go back to a host file, put its path in the spec in place of the CCSD entry. Then run those same three steps.
- An older `melt` rejects the CCSD form. Before a downgrade, run `melt deploy stop` with the current `melt`, then take the form out of the spec.

Limits:

- Keep `ccsd_socket` outside every volume any workload mounts. On the native provider every workload reaches CCSD as the same host UID as the scheduler. One that reached the socket could ask for any secret that UID may release. Melt does not check this.
- A service without `scale`, and a job, cannot name this form. Its secrets are host files.
- `melt dev` refuses a spec that names this form. A dev spec names host files.

The rules are in melt's `docs/design/deploy.md`, "Secrets of a scaled service".

## Dev runs: check for leaks and leftovers

A dev run of this app makes fresh secrets and keys. Give each run one runtime root that holds the marker file `.melt-dev-run`, keep every secret it makes under one directory of that root, and name each cgroup it makes `melt-dev-*`. Check the keys and the secrets before the root is removed, and check that nothing is left after.

```sh
root=$HOME/tmp/melt-dev-__NAME__
# While the run is up, or after it stops:
melt dev private-keys --root "$root" --allow "$root/tls-keys.sha256" --keep "$root/ccsd/store"
# After `melt deploy stop`, before the root is removed:
melt dev scan --root "$root" --secrets "$root/secrets" --keep "$root/ccsd/store"
# After the root is removed:
melt dev check-clean --base "$HOME/tmp"
```

- `melt dev private-keys` names each private key file whose SHA-256 is not in the `--allow` file. List the digests of the TLS keys the run makes itself, with `sha256sum`.
- `melt dev scan` names each file under the root, and each of your processes, that holds a secret value outside `--secrets` and the copies melt and fastenv keep. It reads values from the files under `--secrets`, one on each line of at least 16 bytes.
- `melt dev scan` cannot pass while a fastenv job runs. It cannot read the environment of the job's `fastenv-ns` processes, so it exits 1 and names them. Run it after `melt deploy stop`. That scan searches no job's arguments or environment, because the jobs have ended.
- `melt dev check-clean` names each runtime root, process, cgroup and socket of a dev run that is left.

Each exits 1 when it finds something or cannot check something. `melt dev scan` passes over processes older than the secrets whose environment Linux hides, and counts them in its last line. It prints no secret value. The other two print paths and never file contents. The rules and limits are in melt's `docs/design/deploy.md`, "Dev run checks".

## Limits

- This guide starts each broker by hand. A broker started by hand is not restarted when it exits. A session that `ccsd-ctl session bind` binds is never renewed, so it ends after 60 seconds. A broker on it serves for that long only, so steps 4, 6 and 7 are repeated for each run.
- `ccsd --pg-workload FILE` makes CCSD's daemon start one broker for each session bound for that workload. The daemon starts it again when it exits (ccsd ADR 0013, "Broker supervision"). It does not renew a session that `ccsd-ctl session bind` binds. CCSD renews only a session its fastenv watcher bound (`ccsd --fastenv`).
- A rotation-mode broker that `melt deploy` starts from `pg_rotation:` has a supervisor. It renews the broker's session and binds a new one when CCSD refuses the renewal (ccsd ADR 0035).
- `ccsd-ctl session bind` states the workload's image digest. No lifecycle watcher observed the workload, so CCSD trusts the administrator's statement.

- Every workload is on the host network, and every address is 127.0.0.1. `melt deploy` does not yet name a bridge network and its peers.
- The release runs on one host. Two instances on separate hosts need more than `melt deploy` has today.
- One worker runs. Worker scaling and scheduled tasks are not in the spec.
- A rollback restores images and configuration. It cannot undo a schema change. A schema change goes through the seed job.
