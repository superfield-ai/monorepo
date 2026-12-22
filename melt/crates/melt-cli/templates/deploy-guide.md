# First deploy of __NAME__

`melt new` wrote two deploy specs. `deploy/database.yaml` holds the database alone. `deploy/deploy.yaml` holds the whole release. Both run with `melt deploy` on one host, with no Docker daemon and no Kubernetes.

## What runs, in order

The `after` edges in `deploy/deploy.yaml` fix this order:

1. `initdb`, a job. It creates the Postgres data directory once, with a verifier of the admin password that CCSD gives it. It is skipped when `PG_VERSION` exists.
2. `postgres`, a service. It listens on 127.0.0.1:5432. It is healthy once a real login as `postgres` through the admin role's CCSD broker works.
3. `schema`, a job. It runs `melt migrate schema` as the admin role against `superfield_app`.
4. `server`, a service. It serves the API on 127.0.0.1:8080 and answers `/health`.
5. `worker`, a service. It talks only to the server API. It holds no database setting.

## Before the first deploy

- Build every binary and image on a development or control host. Never build one on a staging or production host. A step there only installs, verifies and runs what was built.
- Have an administrator set up the host once. Superfield's tools need no root. These specs and steps use directories that only an administrator can make. On the serving host, the administrator makes `/var/lib/ccsd/__NAME__`, `/var/lib/melt/__NAME__`, `/etc/__NAME__` and `/srv/images`, owned by your user, mode 0700. On the build host, the administrator makes `/srv/images` the same way. `USER` and `GROUP` below are what `id -un` and `id -gn` print for you. The `cgroup:` line of the specs needs no setup, because only a root deploy uses it. melt takes its limits from your user's own cgroup. On a host that gives none, services run without limits, and `melt deploy` warns `no cgroup limits`.

  ```sh
  # Run once on the serving host, as the administrator.
  install -d -m 0700 -o USER -g GROUP /var/lib/ccsd/__NAME__ /var/lib/melt/__NAME__ /etc/__NAME__ /srv/images
  # Run once on the build host, as the administrator.
  install -d -m 0700 -o USER -g GROUP /srv/images
  ```

- Add the binaries `__NAME__-server` and `__NAME__-worker`. Each must answer `GET /health` on its `LISTEN_ADDR`. Each reads every secret from the `_FILE` path its `env` names.
- Build each binary static, for example with `--target x86_64-unknown-linux-musl`. `melt image build` refuses a dynamically linked binary.
- Put the schema in `db/schema.json`, the wanted schema `melt migrate schema` makes the database match. It holds `CREATE` statements and grants only, one per object. The image build below puts it at `/app/web/schema.json`.
- Build the three images. Copy each printed digest into the matching `image:` line of `deploy/deploy.yaml`, in place of the 64 zeros.
- Put your own user and group on each `user:` line of `deploy/deploy.yaml`, as `user: "UID:GID"` with the numbers `id -u` and `id -g` print. `melt deploy` gives a workload's secret files to its `user`, and only root can give a file to another user. A service that has a secret and another user stops the deploy before any job or service runs.

```sh
melt image build --binary target/x86_64-unknown-linux-musl/release/__NAME__-server --out /srv/images/__NAME__-server
melt image build --binary target/x86_64-unknown-linux-musl/release/__NAME__-worker --out /srv/images/__NAME__-worker
melt image build --binary "$(command -v melt)" --assets db --out /srv/images/__NAME__-migrate
```

When the host that serves the release is another host, copy each layout directory to the same path there, and install `melt`, `ccsd`, `ccsd-ctl` and `ccsd-pg-broker` there from a build host too. Check that the SHA-256 of each installed program equals the one the build host has: run the `sha256sum` line below on both and compare. On the serving host, check each image against the digest on its `image:` line. `melt image verify` compares the layout's image with the digest in `TARGET_DIGEST`, and exits 1 when they differ.

```sh
sha256sum "$(command -v melt)" "$(command -v ccsd)" "$(command -v ccsd-ctl)" "$(command -v ccsd-pg-broker)"
TARGET_DIGEST=sha256:SERVER_DIGEST melt image verify /srv/images/__NAME__-server
TARGET_DIGEST=sha256:WORKER_DIGEST melt image verify /srv/images/__NAME__-worker
TARGET_DIGEST=sha256:MIGRATE_DIGEST melt image verify /srv/images/__NAME__-migrate
```

## The first deploy

A database password always comes from CCSD, Superfield's credential manager. No workload holds one in a file, a mount or its environment, and no password is ever a host file, the Postgres server's own admin password included. `initdb` gets only a SCRAM-SHA-256 verifier of that password from CCSD. Every admin login, the `postgres` health check and `melt init-host` included, goes through the admin role's CCSD Postgres broker. `schema` and `server` each name a `database` block. `melt deploy` gives each one only its own broker endpoint, a local socket that serves its role and asks CCSD for every connection.

Every step uses shipped commands: `ccsd`, `ccsd-ctl`, `ccsd-pg-broker` and `melt`.

**One account, the default.** These steps run CCSD, its brokers, `melt deploy` and every workload on one Unix account, yours. Superfield's owner decided on 15 December 2026 that fastenv, not Unix accounts, provides the main isolation between workloads. On `provider: fastenv` each job runs in its own namespaces with its own limits, and CCSD's socket and files do not exist inside the job unless you mount them. Keep CCSD's socket, store and key out of every volume a workload mounts. CCSD tells callers apart only by Unix account. So a workload that can reach CCSD's socket as you can act as CCSD's administrator: it could ask for a database password, change the policy, replace stored secrets, bind sessions and get any secret released to your account (read in code, not run). `deploy/deploy.yaml` and `deploy/database.yaml` name no provider, so they run on the unprivileged tier, which does not keep a workload away from that socket. Run workloads that serve real data on `provider: fastenv`. Your account also owns CCSD's vault. Its key is not on the serving host: step 1 keeps it in the seal service on your control host. While the forward is up, a process of your account can still ask that service to unseal (ccsd ADR 0022). Separate Unix accounts are an opt-in, `accounts: separate`, for a specific case that justifies it, such as two workloads CCSD must tell apart. Melt's `docs/design/deploy.md`, "Separate accounts", has the steps. This guide does not use them.

You run every command as yourself, an ordinary user and not root, CCSD's administrator. `melt deploy` then runs every job and service as your UID too, and warns you that isolation is weak. So every CCSD session in these steps names your UID, every password is stored for your UID, and every broker runs as you under `ccsd-ctl session keep`, which renews its session.

These hand steps are for a host that serves the release. A dev run of a `provider: fastenv` spec needs none of steps 1 to 4: `melt dev up <spec> --root <dir> --relay <file>` starts a CCSD of its own on a new store under `<dir>/ccsd`, with the software key beside that store, applies a development policy, imports a generated admin password that no file, argument or environment variable ever holds, and starts the admin role's brokers. `melt dev stop <dir>` removes all of it, the key included. That key is the one development-only exception to the remote seal, and it ends when CCSD retires its software seal (ccsd ADR 0005). `melt dev run` and `melt dev hold` do the same. The spec's `root` and CCSD socket are then under `<dir>`, written as `@ROOT@/...`.

1. Start CCSD on the remote operator seal. CCSD's key, the KEK that seals its vault, stays in `ccsd-seal-service` on your control host, never on the serving host (ccsd ADR 0022, profile `operator-seal-remote-ssh`). A supervised `ssh -N -R` from the control host puts the service's socket on the serving host, and CCSD pins the service's public key. A store whose key is already on the serving host moves with "Moving a host to the remote seal" below.

   An administrator sets these four lines in the serving host's `/etc/ssh/sshd_config` once, then reloads sshd. `StreamLocalBindUnlink yes` lets a reconnect replace a stale socket file. `StreamLocalBindMask 0177` makes the socket mode 0600. OpenSSH refuses a forwarded socket while TCP forwarding is off, so both forwarding lines are needed.

   ```text
   StreamLocalBindUnlink yes
   StreamLocalBindMask 0177
   AllowStreamLocalForwarding remote
   AllowTcpForwarding remote
   ```

   On the control host, as yourself, start the seal service and keep it running. It makes its key directory on its first start and prints `ccsd-seal-service: public key HEX`. Copy that key, because CCSD pins it below. Then start the forward under a loop that starts ssh again when it exits. Put the serving host's ssh address in place of `SERVING_HOST`. Add its host key to your `known_hosts` first, because `StrictHostKeyChecking=yes` refuses an unknown one. `ExitOnForwardFailure=yes` makes ssh exit when sshd does not make the socket. The `ServerAlive` options end a dead connection within 15 seconds, so the loop connects again.

   ```sh
   # On the control host.
   mkdir -p -m 700 "$HOME/ccsd-seal/__NAME__"
   ccsd-seal-service --dir "$HOME/ccsd-seal/__NAME__/key" --socket "$HOME/ccsd-seal/__NAME__/seal.sock" \
     --allow-uid "$(id -u)" &
   while true; do
     ssh -N -o ExitOnForwardFailure=yes -o ServerAliveInterval=5 -o ServerAliveCountMax=3 \
       -o StrictHostKeyChecking=yes \
       -R "/var/lib/ccsd/__NAME__/seal.sock:$HOME/ccsd-seal/__NAME__/seal.sock" SERVING_HOST
     sleep 5
   done &
   ```

   On the serving host, first start CCSD's audit sink and audit verifier, and keep both running. CCSD signs an audit record for every grant, renewal and refusal and keeps it in its journal. `ccsd-audit-shipper`, which CCSD starts itself, copies each record to the sink. The verifier reads each record back from the sink and signs a receipt for it. CCSD compacts its journal only behind such a receipt, so without these two the journal grows until CCSD refuses every call ("Limits" below). Install `ccsd-audit-sink`, `ccsd-audit-verifier` and `ccsd-audit-shipper` from the build host and check them as you check `ccsd`.

   `ccsd-ctl verifier-key create` makes the verifier's key once. It writes the seed file with mode 0600, refuses to replace a file that exists, and prints `KEYID:PUBKEY`. The block keeps that line in `issuer.key`, because the verifier takes the key ID before the colon and CCSD pins the whole line with `--receipt-issuer-key`. The verifier learns CCSD's audit keys from CCSD's socket with `--core-socket` and `--core-uid` (ccsd ADR 0032). So it signs a receipt only once every earlier record of the store is in the sink, and it waits until CCSD is up. `shipper.json` names the account of the shipper and of the verifier, and the two sockets. Here all three run as you, each in a directory of its own with mode 0700.

   ```sh
   # On the serving host.
   audit=/var/lib/ccsd/__NAME__/audit
   mkdir -p -m 700 "$audit" "$audit/sink" "$audit/verifier"
   [ -e "$audit/verifier/seed" ] || ccsd-ctl verifier-key create "$audit/verifier/seed" > "$audit/issuer.key"
   cat > "$audit/shipper.json" <<JSON
   {"uid": $(id -u), "sink_socket": "$audit/sink.sock", "verifier_socket": "$audit/verifier.sock", "verifier_uid": $(id -u)}
   JSON
   issuer=$(cat "$audit/issuer.key")
   ccsd-audit-sink --dir "$audit/sink" --socket "$audit/sink.sock" &
   ccsd-audit-verifier --serve "$audit/verifier.sock" --sink "$audit/sink.sock" \
     --seed-file "$audit/verifier/seed" --key-id "${issuer%%:*}" \
     --core-socket /var/lib/ccsd/__NAME__/core.sock --core-uid "$(id -u)" &
   ```

   Then start CCSD with a store, with your UID as its administrator and as the Postgres broker of provider `melt-pg`. Put the service's public key in place of `SERVICE_KEY`. `--seal-service-uid` is your UID on the serving host, the account the forward logs in as, which owns the socket. `--audit-shipper` makes CCSD start the shipper as the account `shipper.json` names, and start it again when it exits. `--receipt-issuer-key` pins the verifier's key. Keep CCSD running. It prints `created store ... with store id HEX`. Later starts open the same store with `--store-id HEX` in place of `--create-store`, with the same seal and audit flags.

   ```sh
   # On the serving host.
   ccsd --socket /var/lib/ccsd/__NAME__/core.sock --allow-uid "$(id -u)" \
     --store /var/lib/ccsd/__NAME__/store --create-store --admin "$(id -u)" \
     --pg-broker "$(id -u)=melt-pg" \
     --seal-service /var/lib/ccsd/__NAME__/seal.sock --seal-service-uid "$(id -u)" --seal-service-key SERVICE_KEY \
     --audit-shipper /var/lib/ccsd/__NAME__/audit/shipper.json \
     --audit-shipper-bin "$(command -v ccsd-audit-shipper)" \
     --receipt-issuer-key "$(cat /var/lib/ccsd/__NAME__/audit/issuer.key)"
   ```

   With the key pinned, only the verifier's receipt lets CCSD drop audit records from its journal, and only records the sink holds. When no valid receipt arrives for 60 seconds, CCSD refuses each new grant and each broker reauthorization with code 22 (`AuditDeadline`) until one does (ccsd ADR 0024). A stopped sink or verifier therefore stops new database connections after a minute. A restarted one lifts the refusal, and no record is lost, because CCSD keeps every record the sink has not confirmed. "Shipping CCSD's audit records" below covers the sink on the control host and a store that ran before these flags.

   CCSD refuses to start while the socket is missing, and while another UID holds it. In that second case it names `--seal-service-uid`. It never falls back to a key on its own disk. While the forward is down, CCSD refuses each call that needs the key with `Unavailable`. Once ssh connects again, the same CCSD process serves again. A process of your account on the serving host can still ask the service for unseals through the socket while the forward is up. Root there can read the keys in CCSD's memory (ccsd ADR 0022, "Residual risks of `operator-seal-remote-ssh`").

2. Import the Postgres admin password into CCSD with `ccsd-ctl vault import`. It is the database server's own password. It is a Tier 1 vault entry at `/melt/db/postgres` for the brokers of provider `melt-pg`, owned by your UID, the UID that runs `melt deploy`, `melt init-host` and the `schema` job. The command reads the password once, from a prompt with echo off, or from standard input. It never takes it as an argument, a file or an environment variable, and it never prints it. It makes the vault when there is none. Nobody needs to know this password, because every login goes through a broker, so let a generator make it:

   ```sh
   sock=/var/lib/ccsd/__NAME__/core.sock
   openssl rand -base64 32 | ccsd-ctl --socket "$sock" vault import --path /melt/db/postgres \
     --owner-uid "$(id -u)" --tier 1 --provider melt-pg
   ```

   CCSD takes the import only from its administrator. It refuses anyone else and names their UID. A second import of the same path is refused by name and changes nothing. Add `--replace` only when you mean to replace the password, and then change it in Postgres too.

3. Write the CCSD policy and apply it with `ccsd-ctl`. Put the store ID CCSD printed in place of `STORE_ID`, and your UID (`id -u`) in place of each `OPERATOR_UID`. The policy has three rules. `melt-db` lets your UID, the UID the server runs as, reach `/melt/db/app_rw` through a broker. `melt-admin` lets you reach `/melt/db/postgres` through a broker, for the health check, `melt init-host` and the `schema` job, and lets `melt deploy` prepare the session of `initdb`. Both are at tier 1, for sessions of at most 60 seconds. Both are limited to the destination `127.0.0.1:5432`. A broker names its upstream as its destination. The session of `initdb` names the `destination` of `scram_verifier` in the specs. To move Postgres, change that field and both rules together. CCSD refuses a session that names another destination with `Policy(Destination)`. It refuses one that names none with `Policy(MissingValue)`. `melt-db-bootstrap` lets you have a SCRAM-SHA-256 verifier of `/melt/db/postgres`, for `initdb`, and never the password. CCSD takes the policy only from its administrator.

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
         "uids": [OPERATOR_UID],
         "paths": ["/melt/db/app_rw"],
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

4. Start the admin role's broker for the `postgres` health check, and leave it running. Every broker in this guide runs under `ccsd-ctl session keep`. It binds a session whose principal is you, runs the broker with the two flags that name that session, and renews the session until you stop the command or CCSD refuses ("Limits" below). Make each broker's socket directory first. Each command below runs in the background of your shell. To keep one past the shell, give it its own terminal or a unit of your host's process supervisor, without the `&`. `--digest` names the Postgres image in the specs.

   ```sh
   pg=sha256:ca0bd484cb98bf4b24eb1010e73fb3fcbd6714d240fbc1a10eea5b7dbecb641d
   mkdir -p -m 700 /var/lib/ccsd/__NAME__/pg/health
   ccsd-ctl --socket "$sock" session keep --workload health --uid "$(id -u)" --path /melt/db/postgres \
     --destination 127.0.0.1:5432 --scope connect --digest "$pg" -- \
     ccsd-pg-broker --core-socket "$sock" --broker-uid "$(id -u)" \
     --socket-dir /var/lib/ccsd/__NAME__/pg/health --socket-number 5432 --upstream 127.0.0.1:5432 \
     --path /melt/db/postgres --database postgres --role postgres --scope connect &
   ```

5. Deploy the database alone. `initdb` runs once, with only CCSD's verifier of the admin password. Then `postgres` starts, and its health check logs in through the broker of step 4. `melt deploy` refuses, before any change, a CCSD socket that is not there and a health broker that nothing serves.

   ```sh
   melt deploy deploy/database.yaml
   ```

6. Run `melt init-host` against that database. It is a host command, not a step of a spec. It reaches Postgres only as the admin role through that role's CCSD brokers, one per database it touches, and reads no admin password. It creates the application roles and databases, and stores every role password in CCSD for your UID, the UID the server runs as. With `--out` it writes one file there, the KMS key `kms/master.keys`, which is a key and not a password. `--generate` prints a new recovery phrase. Store it offline. It is the only way to derive the same secrets again.

   First start one admin broker for each database init-host touches: `postgres`, `superfield_app`, `superfield_analytics` and `superfield_audit`. Each session's principal is you, because you run `melt init-host`. Wait until each prints `ccsd-pg-broker: listening on`, then run `melt init-host`.

   ```sh
   init_brokers=()
   for db in postgres superfield_app superfield_analytics superfield_audit; do
     mkdir -p -m 700 "/var/lib/ccsd/__NAME__/pg/init-$db"
     ccsd-ctl --socket "$sock" session keep --workload "init-$db" --uid "$(id -u)" \
       --path /melt/db/postgres --destination 127.0.0.1:5432 --scope connect --digest "$pg" -- \
       ccsd-pg-broker --core-socket "$sock" --broker-uid "$(id -u)" \
       --socket-dir "/var/lib/ccsd/__NAME__/pg/init-$db" --socket-number 5432 --upstream 127.0.0.1:5432 \
       --path /melt/db/postgres --database "$db" --role postgres --scope connect &
     init_brokers+=($!)
   done
   ```

   ```sh
   melt init-host --out /etc/__NAME__/host --ccsd-socket "$sock" --owner-uid "$(id -u)" --generate \
     --admin-broker postgres=/var/lib/ccsd/__NAME__/pg/init-postgres:5432 \
     --admin-broker superfield_app=/var/lib/ccsd/__NAME__/pg/init-superfield_app:5432 \
     --admin-broker superfield_analytics=/var/lib/ccsd/__NAME__/pg/init-superfield_analytics:5432 \
     --admin-broker superfield_audit=/var/lib/ccsd/__NAME__/pg/init-superfield_audit:5432 </dev/null
   ```

   These four brokers stay serving while their commands run. When `melt init-host` is done, nothing else uses them, and each renewal takes room in CCSD's journal ("Limits" below), so you may stop them. Stopping a command ends its broker, and its session ends within 60 seconds.

   ```sh
   kill "${init_brokers[@]}"
   ```

   `melt init-host` refuses by name, before any change, a database with no broker, a broker with nothing listening, and anything on standard input with `--generate`.

   To rotate later, start the four brokers again and run `melt init-host` again with the same phrase, `--epoch` one higher, an empty `--out`, and `--previous-keys` naming the `kms/master.keys` of the epoch before. Above epoch 1 `--previous-keys` is required. The new key file holds every older master key version plus the new one, so data sealed before the rotation still opens. init-host refuses, before any change, a previous key file that is missing, readable by other users, malformed, or already holding a version at or above the new epoch.

   A host that may keep no key in a file passes `--kms-ccsd-path /melt/kms/master-keys --epoch 1` in place of `--out`. init-host then writes no file. It stores every master key version, 1 to `--epoch`, in CCSD at that path for `--owner-uid`. The path holds at most 128 bytes, and each of its parts only letters, digits, `_` and `-`, so it has no dot. With this form `--epoch` is required and no flag but `--admin-broker` is given twice. `--generate` works at epoch 1 only, on a new host.

   To rotate, start the four brokers again and run it again with the same phrase on standard input and `--epoch` one higher. init-host refuses, before any change, an epoch it has already used for that path and a phrase other than the stored one. If a run fails after it started to change things, run it again with `--epoch` one higher. A path another UID owns cannot be reused.

   If a first run with `--generate` fails, nobody saw its phrase. On a new host, run it again with `--generate --recover-failed-generate --epoch 1`. It is refused unless CCSD records a `--generate` run at the path that stored no keyring and no run with a given phrase. After a run with a given phrase, `--generate` is refused at that path: use that phrase or another path. Never use it on a host whose keys are already stored elsewhere. Read "Rotating the master key" in melt's `docs/design/deploy.md` first.

   The app releases the keys from CCSD itself. Any workload that runs as the owner UID and can reach the CCSD core socket can release them too. In these steps that is every workload, because each runs as you. Put this rule in the policy of step 3, with your UID in place of `OPERATOR_UID`. If that policy is applied already, raise `policy_epoch` and apply it again:

   ```json
   {
     "id": "melt-kms",
     "kind": "allow",
     "actions": ["release"],
     "uids": [OPERATOR_UID],
     "paths": ["/melt/kms/master-keys"],
     "tiers": [0],
     "delivery_modes": ["socket-release"]
   }
   ```

7. Start the broker of each workload with a `database` block, on the endpoint the block names, and leave both running. The principal of each session is you, because each workload runs as your UID, and CCSD admits a login only from that UID. The `schema` job connects minutes after this step, and the server for as long as it runs. `--digest` is the image digest you copied into `deploy/deploy.yaml` for that workload.

   ```sh
   mkdir -p -m 700 /var/lib/ccsd/__NAME__/pg/schema /var/lib/ccsd/__NAME__/pg/server
   ccsd-ctl --socket "$sock" session keep --workload schema --uid "$(id -u)" --path /melt/db/postgres \
     --destination 127.0.0.1:5432 --scope connect --digest sha256:MIGRATE_DIGEST -- \
     ccsd-pg-broker --core-socket "$sock" --broker-uid "$(id -u)" \
     --socket-dir /var/lib/ccsd/__NAME__/pg/schema --socket-number 5432 --upstream 127.0.0.1:5432 \
     --path /melt/db/postgres --database superfield_app --role postgres --scope connect &

   ccsd-ctl --socket "$sock" session keep --workload server --uid "$(id -u)" --path /melt/db/app_rw \
     --destination 127.0.0.1:5432 --scope connect --digest sha256:SERVER_DIGEST -- \
     ccsd-pg-broker --core-socket "$sock" --broker-uid "$(id -u)" \
     --socket-dir /var/lib/ccsd/__NAME__/pg/server --socket-number 5432 --upstream 127.0.0.1:5432 \
     --path /melt/db/app_rw --database superfield_app --role app_rw --scope connect &
   ```

8. Write the worker's API credential to `/etc/__NAME__/worker.cred`, mode 0600. How the server issues it is the app's own choice.

9. Deploy the whole release. The database is unchanged, so it is left alone, and `initdb` is skipped. `melt deploy` refuses a `database` block whose broker endpoint has no listener, before any change. `schema` runs once `postgres` is healthy, then `server`, then `worker`.

   ```sh
   melt deploy deploy/deploy.yaml
   melt deploy status deploy/deploy.yaml
   ```

Every later release is step 9 alone, with new images built, copied and checked as in "Before the first deploy", their digests and a new `release` label, and the health broker of step 4 and the brokers of step 7 running.

## Moving a host to the remote seal

A host set up before this guide used the remote seal started `ccsd` with no `--seal-service`. That `ccsd` keeps its key in `kek/` inside its store, beside the vault, so a reader of the store's files opens every secret. Move such a host once, in this order. No secret is stored again.

1. Set up the control host and the forward as step 1 of "The first deploy" says, and copy the service's public key. Leave the old `ccsd` running.
2. Move the vault to the service. `seal migrate` rewraps every entry under the service's key and prints `migrated entries N`. The same `ccsd` process serves at once. While it runs, the old start has no `--seal-service-key`, so only the socket's UID is checked: the forward must log in as the account that runs `ccsd`.

   ```sh
   sock=/var/lib/ccsd/__NAME__/core.sock
   ccsd-ctl --socket "$sock" seal migrate /var/lib/ccsd/__NAME__/seal.sock
   ```

3. Stop `ccsd`, then start it again with the seal flags. The old command line no longer starts, because the vault now names the service. Put the store ID in place of `STORE_ID` and the service's key in place of `SERVICE_KEY`. Keep every other flag the old start had, such as `--responder` or `--rotation-provider`.

   ```sh
   ccsd --socket /var/lib/ccsd/__NAME__/core.sock --allow-uid "$(id -u)" \
     --store /var/lib/ccsd/__NAME__/store --store-id STORE_ID --admin "$(id -u)" \
     --pg-broker "$(id -u)=melt-pg" \
     --seal-service /var/lib/ccsd/__NAME__/seal.sock --seal-service-uid "$(id -u)" --seal-service-key SERVICE_KEY
   ```

4. Erase the old key. `seal erase-retired` removes the retired key file from the store's `kek/`. Each secret you stored before the move still releases through the service.

   ```sh
   sock=/var/lib/ccsd/__NAME__/core.sock
   ccsd-ctl --socket "$sock" seal erase-retired
   ```

Do this move before you install a `ccsd` that no longer has the software seal (ccsd feature `ccsd-software-seal-retired`). Such a `ccsd` refuses the old command line, because a start with `--store` needs `--seal-service`. If it is already installed, step 2 and step 4 run against a one-way start instead of the old `ccsd`: `--socket`, `--allow-uid`, `--admin`, `--responder`, `--store` and `--store-id` from the old command line, the remote seal's `--seal-service-uid` and `--seal-service-key`, and `--migrate-from-software-kek /var/lib/ccsd/__NAME__/store/kek`. It refuses the old line's broker, proxy, monitor, fastenv, schedule, shipper, checkpoint and fencing flags. That start serves only `seal migrate` and `seal erase-retired`, and refuses every other call by name. Run step 2 against it, then step 4, then stop it and do step 3. Once the old key is erased, that start refuses to run again.

Under a `team` policy, a plain `seal migrate` and a plain `seal erase-retired` are refused `QuorumRequired`. For each, write the request with `ccsd-ctl --socket "$sock" seal request migrate /var/lib/ccsd/__NAME__/seal.sock --out-dir DIR`, or `seal request erase-retired --out-dir DIR`. The roster's approvers read it with `ccsd-approver show` and sign it with `ccsd-approver sign`. `ccsd-approver bundle` joins the signatures into one file. Then run the step with `--bundle FILE` added (ccsd ADR 0029).

## Shipping CCSD's audit records

Step 1 of "The first deploy" runs the sink and the verifier on the serving host. That is the default, and it has these limits:

- The sink is a directory of write-once files (ccsd ADR 0023). It gives no retention guarantee against root on the serving host, or against your account, which runs CCSD, the sink and every workload. A taken-over workload could remove records the sink holds. A real object-lock or WORM sink is not built.
- Nothing prunes the sink's directory. It grows by the size of every audit record CCSD signs, which is most of what the journal grew by before. Watch its size as you watch the store's.
- After a reboot, start the sink and the verifier of step 1 before CCSD, with the same lines without the key line. Or run all three under your host's process supervisor.

**The sink and the verifier on the control host.** You may run the sink and the verifier on your control host beside the seal service instead. The same supervised `ssh` then carries their two sockets to the serving host with two more `-R` options, and CCSD's socket back to the control host with `-L` for the verifier's `--core-socket`. `--core-uid` is then your UID on the control host, the account that runs the forward, so the verifier's check of who answers on CCSD's socket checks the forward only. The trade: the records the sink holds survive a lost serving host, and root on the serving host cannot remove them. But a forward that stays down for more than 60 seconds makes CCSD refuse new grants and broker reauthorization with code 22 until it is back, as a stopped verifier does. With the forward of step 1 down, CCSD also cannot unseal. No test runs this layout. The layout of step 1 is the one the tests run.

**A store that ran before these flags.** Stop CCSD, run the audit block of step 1, and start CCSD again with `--store-id` and the three audit flags. CCSD's journal still holds every record it signed since the store was made. The shipper sends the earlier epochs of the store first, and the verifier signs no receipt for the current epoch until they are in the sink (ccsd ADR 0032). Until the first receipt, CCSD refuses new grants with code 22. A journal of 2.7 MB holds about 11,000 records, which ship in under a minute. Then CCSD compacts the journal at its next receipt once it is half full.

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
- A CCSD administrator stores the value for that UID with `ccsd-ctl --socket /var/lib/ccsd/__NAME__/core.sock secret store --path SECRET_PATH --owner-uid UID`, which reads it from standard input or a prompt.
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

## Pools behind a CCSD broker

An app behind a CCSD broker builds one pool for each database role it uses, such as one `app_rw` pool, and shares it across the app. It never builds a pool for each module or handler. Each broker serves one role of one database, so each extra pool adds open connections that CCSD authorizes and rechecks. A carbonext api that built about 18 pools held about 30 open idle connections after a busy spell, and a staging host's CCSD journal filled in about 6 hours because of it. `melt-pg` closes an idle connection after 60 seconds and any connection older than 30 minutes by default (`docs/design/pg.md`, "Pools and roles"), so set a smaller maximum for a pool that serves few requests.

## Limits

- Each broker of this guide runs under `ccsd-ctl session keep`. The command renews the session, starts a broker that exited again, binds a new session after a restart of CCSD, and binds nothing after a denial (ccsd ADR 0035). Nothing starts the command itself again. After a reboot, check that the seal service and the forward of step 1 run on the control host, then start `ccsd` and each broker of steps 4 and 7, or run them all under your host's process supervisor. When CCSD stopped without closing its store, as on a power loss, it first needs `--responder` and a reconcile (ccsd ADR 0010), and grants nothing until then.
- One account runs CCSD, the brokers, `melt deploy` and every workload. That is the default. A workload that can reach CCSD's socket can open it as you, its administrator, and you are the broker's UID too. So a workload that is taken over could ask CCSD for a database password, change the policy, replace stored secrets, bind sessions and get any secret released to your account (read in code, not run). On `provider: fastenv` the job's own mount namespace keeps the socket out unless you mount it. The unprivileged tier does not. Your account also owns CCSD's vault. The key stays in the seal service on your control host, but while the forward is up a process of your account can ask that service to unseal (ccsd ADR 0022). CCSD's broker can run under a UID of its own (ccsd ADR 0013), as part of the `accounts: separate` opt-in. This guide does not cover that: `session keep` here starts each broker as you, and a session `ccsd-ctl session bind` binds for another UID is never renewed, so it ends after 60 seconds.
- A workload that runs under another UID than yours gets no kept session, because only a session's owner may renew it. `ccsd-ctl session bind --uid` gives it 60 seconds, for a password stored for that UID.
- These steps do not work as root. `ccsd-ctl` refuses root as a secret's owner and as a session's principal, and the broker refuses to run as root.
- A kept or supervised session is not served without limit. Every renewal is a record in CCSD's journal, which holds at most 64 MiB. CCSD compacts the journal while it runs, once it is half full and the verifier of step 1 has signed a receipt for the records it drops (ccsd ADR 0024). A compaction keeps one record for all the renewals of each session that is still open, so kept sessions take the journal back under half after each compaction. Without the sink and the verifier nothing is compacted. Then, by an estimate from one measurement (270 bytes each 20 seconds for each session), the three sessions of steps 4 and 7 fill the journal in about 19 days, and the seven with those of step 6 in about 8 days. CCSD then refuses every call (`JournalFault`). `ccsd-ctl journal compact --store DIR` compacts the journal of a stopped CCSD. Watch the size of `journal.log` in the store, and CCSD's warning at 75 percent.
- `ccsd --pg-workload FILE` makes CCSD's daemon start one broker for each session bound for that workload. The daemon starts it again when it exits (ccsd ADR 0013, "Broker supervision"). It does not renew a session that `ccsd-ctl session bind` binds. CCSD renews only a session its fastenv watcher bound (`ccsd --fastenv`).
- A rotation-mode broker that `melt deploy` starts from `pg_rotation:` has a supervisor. It renews the broker's session and binds a new one when CCSD says the session is over, never after a denial (ccsd ADR 0035).
- `ccsd-ctl session bind` states the workload's image digest. No lifecycle watcher observed the workload, so CCSD trusts the administrator's statement.

- Every workload is on the host network, and every address is 127.0.0.1. `melt deploy` does not yet name a bridge network and its peers.
- The release runs on one host. Two instances on separate hosts need more than `melt deploy` has today.
- One worker runs. Worker scaling and scheduled tasks are not in the spec.
- A rollback restores images and configuration. It cannot undo a schema change. A schema change goes through the schema job.
