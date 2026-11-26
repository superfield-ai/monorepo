# ADR 0015: Database issuance and session termination

**Status:** Proposed. Written before any adapter code, as testing-design.md "Before enabling the relevant capability" requires. Evidence is a real Postgres from melt testpg and no real credential, host or provider (owner direction of 14 November 2026).
**Date:** 2026-11-15
**Scope:** [ADR 0002](0002-derivative-credentials.md) (provider adapter, ambiguous outcomes), [ADR 0008](0008-brokered-static-credentials.md) (weak path), [ADR 0013](0013-postgres-static-key-broker.md), [ADR 0014](0014-postgres-rotation-model.md) (admin credential, role tags), [testing design A-DB-03 to A-DB-05](../testing-design.md), plan feature `ccsd-m6-db-adapters`.
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** None. Answers the ADR 0014 section 6 pointer: session termination.

## Context

ADR 0013 never hands a database password to the workload. Some consumers cannot use the broker endpoint. For them an operator may choose a typed adapter that issues a short-lived database role to the consuming peer. The process then holds the credential and can copy it. That is the Tier 0 weak path of ADR 0008, so every such delivery says `weak_path=true`.

A database login has two separate things to revoke. A new authentication can be denied. An open session can be terminated. They are different controls with different proof. Postgres keeps a session open after its role loses `LOGIN`, after its password is removed and after `VALID UNTIL` passes. Claiming "revoked" from the first control alone is the false claim A-DB-04 and A-DB-05 forbid.

## Decision

### 1. Which databases are in scope

| Database | In this ADR | Issue | Deny new authentication | Terminate an open session |
|---|---|---|---|---|
| Postgres | Built and tested (`pg_issue.rs`, local Postgres 16 fixture) | `CREATE ROLE ... LOGIN PASSWORD <verifier> VALID UNTIL <t> IN ROLE <group>` | `ALTER ROLE ... NOLOGIN PASSWORD NULL`, read back `rolcanlogin = false` | `pg_terminate_backend(pid)` per backend of the role, then a recount of `pg_stat_activity` that must be zero |
| MySQL, MariaDB | Decided, not built. No second engine fixture is added. | `CREATE USER ... IDENTIFIED BY ... PASSWORD EXPIRE INTERVAL` | `ALTER USER ... ACCOUNT LOCK` | `KILL CONNECTION <id>` for each row of `PROCESSLIST` of the user. Needs its own fixture before any claim. |
| Redis (ACL) | Decided, not built | `ACL SETUSER <u> on ><password> ~<keys> +<cmds>` | `ACL SETUSER <u> off` | `CLIENT KILL USER <u>` |
| MongoDB | Decided, not built | `createUser` with a role | `dropUser` | None promised. Dropping a user does not end its open sessions. Residual access is reported. |

An engine with no server-side termination control never claims termination. Only Postgres is built, so only Postgres can be claimed.

### 2. Issuance

`PgIssueAdapter` (in `ccsd-pg-broker`'s process family, never in core) implements `ProviderAdapter::mint`. It is typed: the only statements it builds are the constants of `pg_issue.rs` with validated role names and a SCRAM-SHA-256 verifier. It never relays SQL from a peer and it is not generic HTTP injection.

* A scope names one pre-provisioned `NOLOGIN` group role. The operator configures the map `scope -> group role`. A scope not in the map is refused, so the issued role never exceeds the groups the operator named (A-DB-02, A-DB-03).
* The issued role is named `ccsdi_<operation id hex>`. It is created `LOGIN`, `CONNECTION LIMIT` of the configured size, `VALID UNTIL` the expiry, and a member of exactly the mapped groups. The role is tagged in its comment with the operation id, so `inspect` finds it after a lost reply.
* Its lifetime is the requested one, bounded by the configured minimum and maximum. `VALID UNTIL` is the upstream expiry core records.
* The password is 32 random bytes as 64 hex characters. Postgres receives a SCRAM-SHA-256 verifier only. The plaintext goes once into the vault-style secret `<role>:<password>` that the grant returns.
* After the statement the adapter reads back the granted roles and the expiry. Scope assurance is `Verified` only when the read-back matches. A mismatch drops the role and reports `NotIssued`.
* The delivery is `weak_path=true` always, because the consuming process receives the credential. The issuance result carries the weak-path marker and the audit outcome `OUTCOME_ALLOWED_WEAK_PATH`. No issuance path is `allowed` without it.
* The admin credential is the ADR 0014 section 2 one, obtained through the `AdminSource` seam (core's vault in the broker process). Every admin login sends `search_path=pg_catalog` as a startup parameter, so an object an issued role or a database owner plants neither runs as the admin nor hides a session ([ADR 0014](0014-postgres-rotation-model.md) section 2, 25 November 2026).

### 3. Revocation is two controls

`deny_new_auth` (also the trait's `revoke`): `ALTER ROLE ... NOLOGIN PASSWORD NULL`, then a read back of `rolcanlogin`. `Confirmed` means only that **new authentication is denied**. It never means a session ended.

`terminate_sessions`: refuses unless the role is already denied, so a terminated client cannot log in again. It grants the admin an inheriting membership of the role for the call (the server lets a role signal only backends of roles it has the privileges of) and revokes it afterwards. It signals each backend of the role, waits up to the configured bound, recounts `pg_stat_activity` and answers:

* `Terminated` only when the recount is zero after at least one backend was signalled,
* `NoSessions` when there was none,
* `Residual` with the count still open (no claim),
* `NotDenied`, `Failed` or `Unreachable` otherwise.

The claim is always a read of the server's own state. It is never inferred from the call having been sent. On Postgres 16 the temporary inheriting membership is enough, `pg_signal_backend` is not needed (observed in the test). If the server refuses a control (for example `42501`), the answer is `Failed` and the session is reported as residual access.

Expiry by `VALID UNTIL` denies new authentication only. It terminates nothing. The consumer or the supervisor calls `terminate_sessions` after expiry to close the residual window.

### 4. Not logged, not stored

No password or verifier is in a log line, argv, the environment, or an audit record. The adapter prints no SQL. Core's audit records digests of handles only. The verifier appears only in the statement sent to Postgres.

## Consequences and alternatives

* A consumer that copies the credential keeps a working login until `VALID UNTIL` or `deny_new_auth`, and an open session until `terminate_sessions`. That is the weak path of ADR 0008 and is audited as such.
* Alternatives rejected. (a) Claim revoke from `NOLOGIN` alone: false for open sessions. (b) `pg_terminate_backend` without denying first: the client reconnects. (c) A role per scope: more roles, no least-privilege gain over groups.
* Residual risk: the admin role can alter issued roles and signal their backends. The admin's temporary membership of an issued role is revoked on success and on a refused statement. A lost connection can leave it granted until the next `terminate_sessions` call for that role. Core's policy and audit cover the admin credential's use, not the statements.

## Validation

`ccsd/crates/core/tests/pg_issue_adapter.rs` (advisory, development host): a real Postgres. Scope, expiry (`VALID UNTIL` in the past refuses a new login), revoke with an open session (the session still answers, new logins are refused, no termination is claimed), termination (the session dies and the recount is zero), no password in the logs or the audit outcome, a weak-path tag on every issuance, objects an issued role plants in a database of its own (a better `count` and an empty `pg_stat_activity` put first by the database's search path), and defeat runs for a termination that is a no-op and a claim made without a recount.

Not proven: any engine but Postgres 16, a second host UID, a real application, TLS to the upstream (the connection code is shared with ADR 0014), a connection pool, delivery of the issued secret through core's socket to a workload (the adapter returns the grant, the wire path is the provider broker's and is not extended here).

## References

[ADR 0002](0002-derivative-credentials.md), [ADR 0008](0008-brokered-static-credentials.md), [ADR 0013](0013-postgres-static-key-broker.md), [ADR 0014](0014-postgres-rotation-model.md), `ccsd/crates/core/src/pg_issue.rs`.
