# ADR 0013: Postgres static-key broker

**Status:** Proposed. Records the owner decisions of 6 November 2026 for database passwords. Library evidence against a real Postgres, with core in the same process.
**Date:** 2026-11-06
**Scope:** [ADR 0008](0008-brokered-static-credentials.md) broker role, [ADR 0012](0012-released-static-secrets.md), [architecture §4, §7 and §8](../architecture.md), [testing design A-DB](../testing-design.md), runtime chapter 7 (`docs/technical/runtime-architecture/07-credentials-ccsd.md`).
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** None. Answers the open owner question of ADR 0012 (architecture open item 43).

## Context

Owner decisions, 6 November 2026, in the owner's words: "passwords always come from credential managers. ccsd is our inhouse one." and "ideally we always use brokers. CCSD users have the option of having an environment variable be set up in the container, but that is a lower security option."

ADR 0012 let CCSD release a stored password to the workload that consumes it, and set it as an environment variable as an explicit opt-in. Both put the plaintext in the workload, so both are the Tier 0 weak path of ADR 0008. ADR 0012 left the production path open: a typed database broker, or an amendment to ADR 0008. The second owner decision chooses the broker. The broker is the default. The environment variable stays the lower-security opt-in of ADR 0012.

## Decision

A database role password is a `static` credential. Its production path is the ADR 0008 static-key broker, typed for the Postgres wire protocol. Code: `ccsd/crates/core/src/pg_broker.rs` (the broker) and `ccsd/crates/core/src/db_ops.rs` (core's per-connection authorization).

1. **Role and isolation.** The broker is an instance of the trusted provider broker role. Each broker UID is configured for exactly one provider identity (`Config::brokers`), and that identity is configured as a Postgres provider (`Config::pg_providers`). A Postgres provider has no HTTP adapter, and an HTTP broker never authorizes for it. One broker instance serves one session, one role, one database and one upstream. It is the only process other than core that sees the password.
2. **The workload's endpoint.** The broker listens on a local Unix socket, `<dir>/.s.PGSQL.<n>`, so a libpq client connects with `host=<dir> port=<n>` and no password. No TCP port is opened. The broker reads the connecting process's kernel UID (`SO_PEERCRED`). It answers `N` to an SSL or GSS request. It refuses a startup packet that names another role or database, a replication connection, and every startup parameter outside a short allowlist (`PASSTHROUGH_PARAMS`), `options` included. Refusals name the parameter, never its value.
3. **Per-connection authorization by core.** For every workload connection the broker calls `Runtime::authorize_db_connection` before it opens any upstream socket. Core checks, before it opens the password: the broker UID and its provider kind; the session is bound, live, undenied, unexpired and at the current policy epoch; its principal owns the secret; the workload's peer UID is that principal; typed policy allows action `Authorize`, delivery `ccsd-proxy`, the exact path, the entry's tier and the upstream `host:port`. Core journals the use-intent (`DbConnect`, journal kind 3) with the SHA-256 of the connection descriptor in the signed audit record's `detail`, then opens the password. A refusal is audited too. The grant lasts at most `STREAM_REAUTH_SECS`.
4. **Upstream authentication.** The broker sends the startup message with the configured role and database, then runs SCRAM-SHA-256 through the `postgres-protocol` codec. It requires the server's SCRAM proof: a server that answers `AuthenticationOk` without it is refused. Cleartext, MD5 and every other method are refused, so an impostor upstream never receives the password or a replayable hash. The `BrokerSecret` is dropped and zeroized as soon as the codec has its copy. The codec does not zeroize its own copy of the password and salted password, which live until the exchange ends.
5. **Relay, revoke and expiry.** After the upstream's `AuthenticationOk` the broker sends the workload `AuthenticationOk` and relays bytes both ways. It reauthorizes with core every half `STREAM_REAUTH_SECS`, and the first refusal closes both sides. Local revoke, lease expiry, session end and emergency denial therefore refuse every new connection at step 3 and cut every open one within one window.
6. **Non-revocable copy exposure.** As ADR 0008 states for every static key: a password copied out of the broker or from the database's own systems stays valid until it is rotated under ADR 0007. The workload never holds one to copy.

**Buy versus build** (`docs/engineering-strategy.md` sections 3 and 8). The wire protocol and SCRAM-SHA-256 with SASLprep are spec-bound computation, so CCSD writes neither. It uses `postgres-protocol` 0.6.12, the rust-postgres project's codec under `tokio-postgres`, which `melt-pg` already bought (`melt/docs/deps.md`, step 1: already in the tree; step 5: a maintained library). It encodes every frontend message, parses every backend message and runs the SCRAM exchange. The codec has no parser for a client's startup packet, so the broker reads that one packet itself: a length, a version and NUL-terminated pairs, bounded at 10,000 bytes. After authentication the broker parses nothing: it copies bytes.

## Consequences and alternatives

A workload reaches its database with no password in its files, environment, argv, messages or memory. The broker is a second trusted parsing surface and holds the password during each handshake. Its compromise exposes every password released to it during its sessions, usable until rotated, as ADR 0008 states.

Alternatives rejected: amending ADR 0008 to allow the ADR 0012 release in production, which the owner's "ideally we always use brokers" rules out; a generic TCP forwarder that passes the client's own authentication, which needs the client to hold the password; hand-written SCRAM, which step 5 rules out; `tokio-postgres` as a whole client, which would terminate the protocol and re-encode every message instead of relaying bytes.

## Validation

In `ccsd/crates/core/src/pg_broker_tests.rs`, against a real Postgres from melt testpg with `scram-sha-256` host authentication: a workload process connects through the broker and runs a query as the role, and its environment, argv, open files, working directory, output and readable memory hold no password; core journaled one `DbConnect` with the descriptor hash, and no store file holds the password. A workload of another UID is refused and the refusal is audited. A destination policy does not name is refused. After a revoke a new connection is refused and the open one is cut. The defeat run turns off the per-connection authorization, and the revoked session then connects. An expired session connects no more. Another role, another database, a replication connection and `options` are refused before core is asked. An upstream that asks for cleartext or MD5, or skips SCRAM, receives no password. A non-loopback upstream is refused at bind. A provider without the Postgres kind authorizes nothing.

**Not implemented, so not supported:** a broker process with its own UID and a wire message to core (the tests call core in the same process), TLS to the upstream (a non-loopback upstream is refused), `CancelRequest` forwarding (the broker closes such a connection), a Melt client that connects through the endpoint, and the A-DB suite of the testing design.

## References

[ADR 0004](0004-policy.md), [ADR 0007](0007-rotation-and-releases.md), [ADR 0008](0008-brokered-static-credentials.md), [ADR 0010](0010-denial-durability-and-fencing.md), [ADR 0012](0012-released-static-secrets.md), [architecture](../architecture.md), [testing design](../testing-design.md).
