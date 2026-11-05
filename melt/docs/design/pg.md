# Postgres: the thin layer over a bought codec

Status: built in the feature `melt-pg-buys-wire-client`. Crate: `melt-pg`. Bought codec: `postgres-protocol` 0.6, from the rust-postgres project.

This document lets one agent rewrite `melt-pg` in one day.

## Rule

Melt does not write the Postgres wire protocol. `postgres-protocol` encodes every frontend message. It parses every backend message. It runs the SCRAM-SHA-256 exchange, with SASLprep. `melt-pg` puts those messages in order. It gives callers a blocking API.

Steps 4 and 5 of the buy-versus-build procedure decide this (`docs/engineering-strategy.md` section 3). The wire protocol is stable, spec-bound computation. The owner withdrew `melt-pg`'s exception on 10 October 2026 (`docs/decisions.md`). The bought client and the refused ones are listed in `docs/deps.md`.

## Why `postgres-protocol`

The source of each candidate was read before the choice.

- `postgres-protocol` is a codec and nothing else. It has no pool. It has no migration model. It has no macros. It has no schema model. It holds no state between calls.
- `tokio-postgres` asks for binary results for every column. Its `&str` parameter binds only to text types. Melt's callers read every column as text. They also bind a string to `$1::int`. Every caller would have to change. It also runs each connection as a background task. It sends hidden queries to look up unknown types.
- `postgres` wraps `tokio-postgres`. It has the same limits. It also builds a tokio runtime for each connection.
- `sqlx` is refused under step 6. It is mostly macros, so it is not agentic-first. Diesel, SeaORM, and other ORMs are refused under step 6, because each brings a schema model.

## What the layer does

`Connection` is one blocking TCP connection. Each call writes the codec's messages to the socket. It then reads backend messages until the server is ready again.

- **Connect.** The socket dials with one deadline shared by every resolved address. The read and write timeouts come from `ConnectOptions`. The startup message names the user, the database, and `client_encoding` UTF8. When `ConnectOptions::statement_timeout` is set, it also sends `statement_timeout` in milliseconds, so a statement over it fails with SQLSTATE 57014 and the connection stays usable. Keep it below the read timeout, so the named error arrives before the client's bare `EAGAIN`.
- **Authenticate.** SCRAM-SHA-256 is the only method. The codec's `ScramSha256` builds each message and checks the server's proof. Its nonce comes from `rand`'s thread generator, which `getrandom` seeds. `melt-pg` sends no channel binding, so the gs2 header is `n`. A server that skips the proof is refused. A server that asks for cleartext or MD5 is refused.
- **Query.** `query` sends Parse, Bind, Describe, Execute, and Sync in one write. The server infers each parameter's type. Each parameter travels as text. Each result column comes back as text. A result is `Rows`: column names, rows of optional strings, and the command tag.
- **Batch.** `batch_execute` sends one simple query with no parameters. It returns the last statement's result. It is for migrations and setup. A `COMMIT` that the server turned into `ROLLBACK` is an error.
- **Transactions.** `transaction(|tx| ..)` sends BEGIN, runs the closure, and commits when it returns `Ok`. The closure gets a `Transaction`, which can query. The guard owns BEGIN, COMMIT, and ROLLBACK. The `Transaction` is also the rollback guard: dropping it uncommitted sends ROLLBACK. So an `Err` returns after a rollback, and a panic rolls back as it unwinds and then carries on. The commit is judged by the ReadyForQuery status, not by the command tag. A transaction the server already failed is never sent COMMIT: it is rolled back, and the call is an error even when the closure returned `Ok`. A closure that ends the transaction itself gets an error. A connection that cannot roll back is marked broken. A call on a connection that already has a transaction open is refused.
- **Errors.** A server error becomes `PgError::Server` with its SQLSTATE. The connection reads on to ReadyForQuery, so it stays usable.
- **Notifications.** A notification that arrives during a query is kept. `wait_notification` blocks up to a deadline. A timeout between messages leaves the connection usable. A timeout in the middle of a message breaks it.
- **Framing guard.** Bytes from the socket go into an inbox. The codec parses a whole message from it. A message longer than 256 MiB is refused before it is read.
- **Broken connections.** Any I/O or framing failure marks the connection broken. A broken connection is dropped, never reused.
- **COPY.** It is refused. The connection is marked broken.

## Connection settings

`ConnectOptions::from_config` (`crates/melt-pg/src/config.rs`) builds the options from a `melt_core::Config`. `melt migrate` uses it. An application command that opens the same database uses it too, so the keys and their rules live in one place. `melt_pg::CONFIG_KEYS` lists the keys.

- `MELT_DB_HOST`, `MELT_DB_PORT`, `MELT_DB_USER`, `MELT_DB_NAME`: required. A missing key is refused by name, in this order. An empty value counts as missing. A port that is not a number is refused.
- `MELT_DB_PASSWORD`: the password, required unless `MELT_DB_PASSWORD_FILE` is set.
- `MELT_DB_PASSWORD_FILE`: a file that holds the password. It wins over `MELT_DB_PASSWORD`. The password is the file's first line, as `initdb --pwfile` reads it. An unreadable file or one with no password is an error, never a fall back to `MELT_DB_PASSWORD`. It is the `_FILE` form a deploy job uses (`docs/design/new.md`).

The constructor leaves `timeout` and `statement_timeout` unset. The caller sets them. `melt migrate` sets a 30 second socket timeout.

## TLS

`TlsConfig::from_ca_pem` trusts exactly the certificates the caller passes as PEM. It uses `rustls` with the `ring` provider. There are no system roots. There is no switch that turns verification off. `connect_tls` sends the codec's SSLRequest. An `N` answer is an error, never a fall back to plain text. The handshake ends before the startup message. So a server with the wrong certificate never sees the password.

## Pools and roles

`Pool` opens connections lazily up to a maximum. A checkout waits for a returned connection up to a deadline. `get_async` is the same checkout for a caller on tokio. It waits on tokio's blocking thread pool through `spawn_blocking`, so it never parks a runtime thread. A returned connection with an open transaction is rolled back. A broken connection is discarded. An idle connection that the server closed is replaced at checkout.

`Pools` holds one pool for each blueprint role: `app_rw`, `analytics_w`, and `audit_w`. It refuses two pools that share a role. It refuses two pools that share a database with the same grants. A pool built with `Pool::with_grants` declares the per-table rights its role holds, so a read-only evaluator and an insert-only app may share one application database. Blueprint: DATA-P-001, DATA-C-002, IMPL-DATA-RS-004.

## Escaping

`escape::quote_ident` and `escape::quote_literal` wrap the codec's port of libpq's escaping. They refuse a NUL byte. They are only for identifiers and DDL literals. Row values are always bound parameters.

## Where the rest of step 2 lives

Step 2 keeps the trust model and the schema in Melt. `melt-pg` carries them as SQL. It does not define them.

- Roles are created by `melt-data::init`. `Pools` keeps them apart.
- The seed's version check is in `melt-data::seed`.
- The field-encryption context is in `melt-data::registry`, with keys from `melt-cred`.
- Audit identity is in `melt-data::audit`.

## What was dropped

The hand-written client is gone. These files were deleted:

- `proto.rs`: the message builder, the frame reader, and the body cursor.
- `scram.rs`: the SCRAM exchange. It had no SASLprep. It had a hand-written constant-time compare.
- `base64.rs`: a hand-written base64 codec.

These were also removed:

- The direct `/dev/urandom` read for the SCRAM nonce.
- The direct dependencies on `hmac`, `sha2`, and `pbkdf2`. The codec uses `hmac` and `sha2` inside.
- The hand-written escaping. The codec's escaping replaces it. A literal with a backslash now starts with a space.

`melt-runtime::testpg` also stopped reading `/dev/urandom`. It takes its test password from `getrandom`.

## Not built

- COPY.
- Channel binding (SCRAM-SHA-256-PLUS).
- A client certificate.
