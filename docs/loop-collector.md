# The dev loop collector

The dev loop needs one place to send telemetry. `melt-collector` is that place: the `anomaly` OTLP/HTTP receiver, served from Melt's Postgres driver, with a bearer token per tenant and a retention window that is required and capped. `workctl`, `flowd`, and CI containers post standard OTLP traces and logs to it. Rows land in the `episodes` schema, each stamped with the tenant its token names, and are deleted once they are older than the window.

The code is `melt/crates/melt-telemetry/src/collector.rs` and the binary is `melt/crates/melt-telemetry/src/bin/melt-collector.rs`. The receiver itself, its wire decoding, and the store live in `anomaly/crates/anomaly`. The end-to-end test is `melt/crates/melt-telemetry/tests/collector.rs`.

## What it accepts

| Path         | Body                                                                 | Answer                                                     |
| ------------ | -------------------------------------------------------------------- | ---------------------------------------------------------- |
| `/v1/traces` | OTLP `ExportTraceServiceRequest`, protobuf or JSON, gzip or identity | 200, with `partialSuccess` when a record could not be kept |
| `/v1/logs`   | OTLP `ExportLogsServiceRequest`, protobuf or JSON, gzip or identity  | 200, with `partialSuccess` when a record could not be kept |

Every request needs `Authorization: Bearer <token>`. Without a valid token the answer is 401 before the body is read. A malformed request gets the status the OTLP specification names: 404 for another path, 405 for another method, 415 for another content type or encoding, 413 for a body over the limit, 400 for a body that does not decode. When the database cannot take the rows the answer is 503 with `Retry-After`, which every OTLP exporter treats as retryable, and nothing is written. Metrics are not accepted.

## Tenants

Each credential is `tenant:token`. The tenant is written into every row the token delivers, as the `tenant.id` resource attribute and as the `tenant` column on `episodes.spans` and `episodes.logs`. A `tenant.id` the client put in its payload is replaced, so a client can only write under the tenant its token names. One tenant may hold several tokens, so a token can be rotated without a gap. One token belongs to exactly one tenant, and the collector refuses to start otherwise. Tenant names are printable ASCII without spaces, at most 128 bytes.

For the dev loop, a tenant is one loop: `loop-dev` for a developer's `workctl` and `flowd`, `loop-ci` for the CI containers, and one per customer sandbox later. Queries scope on the column:

```sql
select name, start_unix_nano from episodes.spans where tenant = 'loop-ci' and status_code = 2;
```

## Retention

`MELT_COLLECTOR_RETENTION` is required. It is a duration such as `72h` or `7d`, at least `60s` and at most `90d`. The collector refuses to start without it or with a longer value, so no deployment keeps telemetry forever. A prune runs when the collector starts, which also proves the database is reachable and the role has its grants, and then every `MELT_COLLECTOR_PRUNE_INTERVAL` (default `60s`, never longer than the retention). Every prune deletes the spans that ended, and the logs that were recorded, before now minus the retention, for every tenant. `melt-collector prune` runs one prune and exits, for a scheduled job instead of the thread.

## Settings

| Key                                                                                | Meaning                                                                                                                     | Default        |
| ---------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------- | -------------- |
| `MELT_COLLECTOR_LISTEN`                                                            | `host:port` to listen on                                                                                                    | `0.0.0.0:4318` |
| `MELT_COLLECTOR_CREDENTIALS`                                                       | `tenant:token` entries separated by commas or whitespace                                                                    | none           |
| `MELT_COLLECTOR_CREDENTIALS_FILE`                                                  | A file of `tenant:token` lines, `#` comments allowed. Mount a Secret here.                                                  | none           |
| `MELT_COLLECTOR_RETENTION`                                                         | How long telemetry is kept. Required, `60s` to `90d`.                                                                       | none           |
| `MELT_COLLECTOR_PRUNE_INTERVAL`                                                    | How often the prune runs. Never longer than the retention.                                                                  | `60s`          |
| `MELT_COLLECTOR_MAX_BODY_BYTES`                                                    | Largest request body after decompression                                                                                    | 4 MiB          |
| `MELT_COLLECTOR_WORKERS`                                                           | Threads answering requests                                                                                                  | 4              |
| `MELT_COLLECTOR_POOL`                                                              | Database connections the collector may hold                                                                                 | 4              |
| `MELT_COLLECTOR_APP_ROLE`                                                          | The role `melt-collector seed` grants to                                                                                    | none           |
| `MELT_DB_HOST`, `MELT_DB_PORT`, `MELT_DB_USER`, `MELT_DB_PASSWORD`, `MELT_DB_NAME` | The database, the same keys `melt migrate` reads, through `melt_pg::ConnectOptions::from_config` (`melt/docs/design/pg.md`) | none           |

At least one of the credential settings is needed. Every problem is reported at once, in one line, and the process exits with status 2 before it listens.

## Deploying it

1. **Seed the schema as the admin.** This runs the `episodes` DDL and the grants for the app role. It is idempotent and adds the `tenant` column to a database seeded before it existed.

   ```sh
   MELT_DB_HOST=db MELT_DB_PORT=5432 MELT_DB_USER=postgres MELT_DB_PASSWORD=... MELT_DB_NAME=superfield_app \
   MELT_COLLECTOR_APP_ROLE=app_rw melt-collector seed
   ```

2. **Issue one token per tenant.** Any printable ASCII string without spaces or quotes. Put them in a Secret mounted at the credentials file, one `tenant:token` per line. The collector never logs a token, and its `Debug` output redacts them.

3. **Serve as the app role.** The app role can read, insert, and delete telemetry and never run DDL.

   ```sh
   MELT_DB_HOST=db MELT_DB_PORT=5432 MELT_DB_USER=app_rw MELT_DB_PASSWORD=... MELT_DB_NAME=superfield_app \
   MELT_COLLECTOR_CREDENTIALS_FILE=/run/secrets/collector MELT_COLLECTOR_RETENTION=72h melt-collector serve
   ```

   It prints one JSON line per event on stdout: `listening` with the address and the counts, `pruned` with what each prune removed, `prune_failed` with the reason, and `error` on a refused start.

4. **Put TLS in front of it.** The collector speaks plain HTTP on one port. The edge terminates TLS, the way it does for every Melt app, and the collector is reachable only from the edge and from the loop's own network. Health is the `listening` line and a `200` or `401` on `/v1/traces`; a `503` means the database is the problem.

The receiver is stateless. Stopping the process ends in-flight requests without an answer, and the OTLP exporters on the client side retry them. Rows are only ever written inside one transaction, so a stop never leaves a half-written batch.

### The compose deployment

`docker-compose.yml` has a `collector` service for local use. Start the database, seed, and serve:

```sh
docker compose up -d db
docker compose run --rm collector seed
docker compose up -d collector
```

It listens on `127.0.0.1:4318` with the `loop-dev` and `loop-ci` tenants, a 72 hour retention, and the compose database's own role. The tokens in the compose file are for a laptop and nothing else.

## Pointing the loop at it

Each client sets the standard OTLP exporter variables, so no client needs a Melt or anomaly library:

```sh
OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer <token>"
```

- **`workctl` and `flowd`.** Both emit OTLP once the `ctl` plan's feature for it lands. Until then they emit nothing, and the collector stays idle for them. That feature is filed in the `ctl` plan and is not part of this repository.
- **CI containers.** A gate step posts its spans the same way. Because the receiver accepts the OTLP JSON mapping, a shell step can report with nothing but `curl`:

  ```sh
  curl -sS -H "Authorization: Bearer $CI_TOKEN" -H 'Content-Type: application/json' \
    --data @spans.json "$OTEL_EXPORTER_OTLP_ENDPOINT/v1/traces"
  ```

- **Melt apps and the `anomaly` exporter.** `anomaly::otlp::OtlpHttp` posts to the same endpoint with the same header. The end-to-end test uses it as the `workctl` stand-in.

## What is proved

`melt/crates/melt-telemetry/tests/collector.rs` runs on a throwaway Postgres container and covers:

- two tenants posting over real sockets, one through the `anomaly` exporter and one through a bare HTTP POST, and every row landing under the tenant its token named, including a payload that claimed the other tenant;
- PII scrubbed before the write;
- the start-up prune and the scheduled prune deleting rows older than the window from every tenant and nothing else;
- no token, a wrong token, and a Basic credential refused with 401 and nothing written;
- a malformed body, a wrong path, and a wrong content type refused with the status the specification names, and an invalid record answered as a partial success;
- a retention over the cap refused, an unreachable database refusing the start, a role without grants refusing the start, and a database that disappears while serving answered with 503 and `Retry-After`.

The receiver's own tests in `anomaly/crates/anomaly/tests/otlp_receiver.rs` cover the wire formats, gzip, body limits, and the constant-time token comparison.
