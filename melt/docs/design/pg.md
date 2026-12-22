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

- **Connect.** A host that is an absolute path dials the local socket `<host>/.s.PGSQL.<port>` ("Connection settings"). Otherwise the socket dials with one deadline shared by every resolved address. The read and write timeouts come from `ConnectOptions`. The startup message names the user, the database, and `client_encoding` UTF8. When `ConnectOptions::statement_timeout` is set, it also sends `statement_timeout` in milliseconds, so a statement over it fails with SQLSTATE 57014 and the connection stays usable. Keep it below the read timeout, so the named error arrives before the client's bare `EAGAIN`.
- **Authenticate.** SCRAM-SHA-256 is the only method. The codec's `ScramSha256` builds each message and checks the server's proof. Its nonce comes from `rand`'s thread generator, which `getrandom` seeds. `melt-pg` sends no channel binding, so the gs2 header is `n`. A server that skips the proof is refused. A server that asks for cleartext or MD5 is refused.
- **Query.** `query` sends Parse, Bind, Describe, Execute, and Sync in one write. The server infers each parameter's type. Each parameter travels as text. Each result column comes back as text. A result is `Rows`: column names, rows of optional strings, and the command tag.
- **Pipeline.** `query_pipelined` takes one SQL text and a list of parameter lists. It sends one Parse, Bind, Describe, Execute, and Sync group for each list, without waiting for a reply between them, so the whole call is one round trip. Postgres ends the implicit transaction at each Sync, so each run commits or fails on its own. It sends no `BEGIN` and refuses to run inside an open transaction, sending nothing. It returns one result for each list, in order. A refused run does not stop the ones after it, and the connection stays usable. An I/O or framing failure breaks the connection and fails the whole call. It reads replies while it still has bytes to write, because a server stops reading while its replies are not read. It does so with the socket nonblocking for the length of the write. The socket timeout then bounds how long neither direction moves.
- **Batch.** `batch_execute` sends one simple query with no parameters. It returns the last statement's result. It is for migrations and setup. A `COMMIT` that the server turned into `ROLLBACK` is an error.
- **Transactions.** `transaction(|tx| ..)` sends BEGIN, runs the closure, and commits when it returns `Ok`. The closure gets a `Transaction`, which can query. The guard owns BEGIN, COMMIT, and ROLLBACK. The `Transaction` is also the rollback guard: dropping it uncommitted sends ROLLBACK. So an `Err` returns after a rollback, and a panic rolls back as it unwinds and then carries on. The commit is judged by the ReadyForQuery status, not by the command tag. A transaction the server already failed is never sent COMMIT: it is rolled back, and the call is an error even when the closure returned `Ok`. A closure that ends the transaction itself gets an error. A connection that cannot roll back is marked broken. A call on a connection that already has a transaction open is refused.
- **Errors.** A server error becomes `PgError::Server` with its SQLSTATE. The connection reads on to ReadyForQuery, so it stays usable.
- **Notifications.** A notification that arrives during a query is kept. `wait_notification` blocks up to a deadline. A timeout between messages leaves the connection usable. A timeout in the middle of a message breaks it.
- **Framing guard.** Bytes from the socket go into an inbox. The codec parses a whole message from it. A message longer than 256 MiB is refused before it is read.
- **Broken connections.** Any I/O or framing failure marks the connection broken. A broken connection is dropped, never reused.
- **Connections the server ended.** `idle_peer_closed` is true when the server ended an idle connection, for example when a CCSD password rotation retires its login (CCSD ADR 0014). The pool asks it at checkout. A caller that holds one connection asks it before each reuse.
- **COPY.** It is refused. The connection is marked broken.

## Connection settings

`ConnectOptions::from_config` (`crates/melt-pg/src/config.rs`) builds the options from a `melt_core::Config`. `melt migrate` uses it. An application command that opens the same database uses it too, so the keys and their rules live in one place. `melt_pg::CONFIG_KEYS` lists the keys.

A database password always comes from a credential manager, and CCSD is Superfield's own (owner decisions of 6 November 2026, `docs/decisions.md`). A broker is the default. `MELT_DB_CREDENTIALS` picks the mode, and `melt_pg::CredentialMode` reads it.

- **`ccsd-broker`, the default.** It applies when `MELT_DB_CREDENTIALS` is unset or names it. `MELT_DB_HOST` is the CCSD Postgres broker's socket directory, an absolute path, and `MELT_DB_PORT` is the number in its socket name, so the client dials `<MELT_DB_HOST>/.s.PGSQL.<MELT_DB_PORT>` as libpq reads `host=<dir> port=<n>` (ccsd ADR 0013). The options hold no password. The broker asks CCSD core for every connection and authenticates to Postgres itself. A host that is not an absolute path is refused, because it would reach Postgres with no credential manager. `MELT_DB_PASSWORD` is refused by name.
- **`ccsd-env-lower-security`, the opt-in.** CCSD sets `MELT_DB_PASSWORD` in the workload's environment at activation (ccsd ADR 0012, "Environment delivery"). The options carry it, and the client runs SCRAM-SHA-256 with it over TCP or a local socket. It is lower security: the workload holds the password, and local denial cannot recall a copy. The mode's name says so, and `CredentialMode::is_lower_security` and `describe` report it. A missing `MELT_DB_PASSWORD` is refused by name.
- `MELT_DB_PASSWORD_FILE` is refused by name in both modes, even when empty. A password never comes from a file or a mount.
- `MELT_DB_HOST`, `MELT_DB_PORT`, `MELT_DB_USER`, `MELT_DB_NAME`: required. A missing key is refused by name, in this order. An empty value counts as missing. A port that is not a number is refused. An unknown `MELT_DB_CREDENTIALS` is refused by name.
- `ConnectOptions::from_config_with_defaults` takes the caller's defaults for `MELT_DB_USER` and `MELT_DB_NAME` (`DbDefaults`). A default applies only when the key is unset or empty. Nothing defaults the host, the port or the password.

No error names a password value, and `ConnectOptions`' `Debug` shows the password as redacted. The constructor leaves `timeout` and `statement_timeout` unset. The caller sets them. `melt migrate` sets a 30 second socket timeout.

**The local socket.** A host that starts with `/` is a socket directory. The socket's file descriptor is carried in the same stream handle as TCP, because `read`, `write`, `peek` and the timeouts are the same system calls on a Unix stream socket. `TCP_NODELAY` is never set on it. TLS on a local socket is refused before any connection. With no password, the client expects the endpoint to answer the startup with `AuthenticationOk`, which is what the broker does. A request for any password is refused, and nothing is sent. With a password, a local socket keeps the SCRAM rule below.

**The deploy side.** A workload's `database` block makes `melt deploy` set these keys (`docs/design/deploy.md`, "Database passwords"). A workload that writes as two roles, such as app_rw and audit_w, names a `databases` list with one broker per role, and each entry's keys carry its `env_prefix`, such as `AUDIT_MELT_DB_HOST`. The workload builds a `Config` from the `CONFIG_KEYS` under that prefix with the prefix taken off, so `ConnectOptions::from_config` reads no prefix itself ("One broker per role" in `docs/design/deploy.md`). In the default mode it sets the broker's socket directory and number, and mounts only that workload's endpoint. The opt-in is named in the spec and set as `MELT_DB_CREDENTIALS=ccsd-env-lower-security` with a TCP host and port. CCSD sets `MELT_DB_PASSWORD` only at a fastenv activation, through its watcher bind with environment (ccsd wire type 72). `melt deploy` sends that bind on the native provider, between the workload's prepare and its activate, and CCSD releases the value only under a Development policy profile (feature `melt-deploy-accepts-env-opt-in`). The legacy launcher refuses the opt-in by name. `melt init-host` stores the role passwords in CCSD for either mode. The `melt new` deploy scaffold names a `database` block for its seed job and its server, and no `MELT_DB_PASSWORD_FILE`.

## Testing through the broker

An app tests its database access in the default mode, through a real broker, with `melt_test::ccsd::BrokeredPg`. It is behind melt-test's `ccsd-broker` feature, which is test-only: turn it on in a dev-dependency, never in a normal one, so no app binary links CCSD (`scripts/product-deps.toml`).

```toml
[dev-dependencies]
melt-test = { path = "../melt-test", features = ["ccsd-broker"] }
```

`BrokeredPg::start(role, database)` starts a testpg Postgres, a SCRAM role that owns the database, a real CCSD core in the test process with the role's random password in its vault, and the real CCSD Postgres broker on a socket for the current UID. `config()` returns the keys `ConnectOptions::from_config` reads in the `ccsd-broker` mode: `MELT_DB_HOST` (the socket directory), `MELT_DB_PORT` (the socket number), `MELT_DB_USER` and `MELT_DB_NAME`. `env()` returns the same pairs for a child process. Nothing returns the password. A test checks a value with `holds_password` and a directory with `files_holding_password`, and the password never leaves the helper. Postgres gets a SCRAM-SHA-256 verifier of it, made by the bought codec, so no server log can hold the password. `psql` runs setup SQL as testpg's superuser. `db_connects` counts the connections core allowed and refused.

The helper renews the session from a thread every 21 seconds, so a test longer than the 60-second session window keeps access. The broker runs on a tokio runtime of its own, never on the one core's daemon answers on, as `ccsd-pg-broker` is its own process in production. Two connections ending at once on a shared runtime once stalled the daemon for 10 seconds (main 810564b9).

melt-test's own `tests/brokered_pg.rs` holds a connection past the window and checks that no password is in the settings, the client options, the environment or the helper's files. Its two defeat runs turn renewal off (`without_renewal`: access ends at the bound) and bind the session to another UID (`workload_uid`: core refuses this process's connection). `melt-pg`'s `tests/ccsd_broker.rs` and `melt-cli`'s `tests/support_ccsd` use the same helper.

## TLS

`TlsConfig::from_ca_pem` trusts exactly the certificates the caller passes as PEM. It uses `rustls` with the `ring` provider. There are no system roots. There is no switch that turns verification off. `connect_tls` sends the codec's SSLRequest. An `N` answer is an error, never a fall back to plain text. The handshake ends before the startup message. So a server with the wrong certificate never sees the password.

## Pools and roles

`Pool` opens connections lazily up to a maximum. A checkout waits for a returned connection up to a deadline. `get_async` is the same checkout for a caller on tokio. It waits on tokio's blocking thread pool through `spawn_blocking`, so it never parks a runtime thread. A returned connection with an open transaction is rolled back. A broken connection is discarded. An idle connection that the server closed is replaced at checkout. The check at checkout never waits: it looks only at what has already arrived on the socket, with the socket nonblocking for that one look. It runs outside the pool lock. The connection still counts against the maximum while it is checked, so another checkout, a return or a sweep does not wait for it. A connection that fails the check gives up its slot, and the same checkout takes the next idle connection or opens a new one. The deadline bounds only the wait for a slot, so a checkout with a zero wait still replaces a closed connection.

`Pools` holds one pool for each blueprint role: `app_rw`, `analytics_w`, and `audit_w`. It refuses two pools that share a role. It refuses two pools that share a database with the same grants. A pool built with `Pool::with_grants` declares the per-table rights its role holds, so a read-only evaluator and an insert-only app may share one application database. Blueprint: DATA-P-001, DATA-C-002, IMPL-DATA-RS-004.

**Idle timeout and maximum lifetime.** Added 9 December 2026 (`ccsd-broker-connection-design-docs`). A pool closes an idle connection after `idle_timeout` and closes any connection older than `max_lifetime` when it is next returned or checked out. The defaults are `idle_timeout` 60 seconds and `max_lifetime` 30 minutes, and a pool is built with a setting of its own that replaces either. A connection behind a CCSD broker is an open grant that core rechecks ([CCSD ADR 0013](../../../ccsd/docs/adr/0013-postgres-static-key-broker.md) step 5), so a connection that stays open and idle forever holds a grant, a socket and a broker task for nothing. On carbonext staging about 30 such connections, with a record each every 2.5 seconds, filled CCSD's journal in about 6 hours. The pool never closes a connection that is checked out, and it closes at checkout or in a sweep of the idle list, never in the middle of a transaction. A closed connection is opened again lazily at the next checkout. Implemented by `melt-pg-pool-closes-idle-connections`.

**One pool per database role behind a broker.** A CCSD broker serves one role of one database ([CCSD ADR 0013](../../../ccsd/docs/adr/0013-postgres-static-key-broker.md) steps 1 and 11), so an app behind one builds one `Pool` for each role it uses and shares it, rather than a pool for each module or handler. `Pools` already holds one for each role. Each extra pool multiplies the open connections, and so the broker connections core must authorize, by its own maximum.

## Escaping

`escape::quote_ident` and `escape::quote_literal` wrap the codec's port of libpq's escaping. They refuse a NUL byte. They are only for identifiers and DDL literals. Row values are always bound parameters.

## Where the rest of step 2 lives

Step 2 keeps the trust model and the schema in Melt. `melt-pg` carries them as SQL. It does not define them.

- Roles are created by `melt-data::init`. `Pools` keeps them apart. `melt init-host` creates the blueprint's three by default, or the roles an app declares with `--roles FILE`, each with read-write, insert-only or read-only rights on its own database (`docs/design/deploy.md`, "Declared roles").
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
