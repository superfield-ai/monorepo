# ADR 0014: Postgres role password rotation model

**Status:** Proposed. Written before any adapter code, as testing-design.md "Before enabling the relevant capability" requires. Evidence is a real Postgres, with the real `ccsd`, `ccsd-pg-broker` and `ccsd-ctl` as processes.
**Date:** 2026-11-15
**Scope:** [ADR 0007](0007-rotation-and-releases.md) (rotation job, adapter methods `stage_rotation`, `canary`, `retire`), [ADR 0013](0013-postgres-static-key-broker.md) (the broker), [ADR 0002](0002-derivative-credentials.md) (ambiguous outcomes, inspect), [architecture §4 and §7](../architecture.md), plan feature `ccsd-m4-pg-rotation-adapter`.
**Reviewers / acceptance evidence:** Pending
**Supersedes / superseded by:** None. Extends ADR 0013 with a rotation mode and answers the open point of the feature handoff.

## Context

The manual rotation job (ADR 0007) rotates only fixtures. No adapter implements `stage_rotation`, `canary` or `retire`. A Postgres role has exactly one password, so "create a candidate while the old password keeps working" cannot be done on one role. The broker (ADR 0013) has no admin credential and no rotation poll loop. A workload names one role at its endpoint, and the broker today logs in upstream as that same role.

## Decision

### 1. The model: a group role and a blue/green pair of login roles

The operator provisions, once, with the database owner's own tools (a documented ceremony, not part of rotation):

* a **group role** `G` (`NOLOGIN`) that holds every privilege of the application, and
* two **login roles**, the pair `B` and `N` (blue and green, names chosen by the operator), both members of `G` and both `INHERIT`. At rest exactly one of them is the active login (`LOGIN`, with the password in core's vault). The other is `NOLOGIN` with no password.

Privileges are never granted to `B` or `N` directly, so a candidate has the same privileges as the old login by membership in `G`. Stage re-asserts the membership (`GRANT G TO candidate`, idempotent).

Each login role carries a **tag** in its role comment: `ccsd v<N> <what> <operation id hex>`, where `N` is the vault version the role serves and `what` is `stage`, `active`, `retiring`, `retired` or `cleaned`. The tag is not secret. It is how the adapter finds the old and the candidate role from the versions in core's order, with no state of its own and nothing to lose in a crash:

* the **old** role is the one tagged `v<old_version>`,
* the **candidate** slot is the other one of the pair,
* after stage the candidate slot is tagged `v<new_version>`.

The workload still names the logical role (`--role`, as ADR 0013 step 2). The broker logs in upstream as the **active login**, which is not the logical role, see section 3.

### 2. The admin credential

`CREATE`, `ALTER` and `COMMENT ON ROLE` need an administrator. That credential is a **vault entry of core**, never argv, environment or a file. The adapter obtains it by the same path every broker password takes: an ADR 0013 `AuthorizeDbConnection` call to core over core's socket for the admin vault path (`--rotation-admin-path`), with the admin role name (`--rotation-admin-role`), as the session's owner. Core's rules are unchanged and decide: the entry exists, is held for this broker's provider, is owned by the session owner, the session is live, and typed policy has an `Authorize` rule for that exact path, destination, scope and delivery mode. The call is journaled and audited like any other connection. The broker names the owner UID with `--rotation-admin-owner-uid`. A wrong value is refused by core, which compares it with the session's owner. A workload cannot use the path, because the broker never requests it for a workload.

The recommended admin role is not a superuser: `CREATEROLE`, `LOGIN`, and `ADMIN OPTION` on the pair roles and on `G` (it creates the pair, which grants that in Postgres 16 and later). The adapter holds the admin password only as `Zeroizing` bytes inside one SCRAM handshake, and ends the core request afterwards (`EndDbConnection`).

New passwords never travel in plaintext inside SQL. The adapter computes the SCRAM-SHA-256 verifier itself (`postgres_protocol::password::scram_sha_256`) and sends `ALTER ROLE ... PASSWORD 'SCRAM-SHA-256$...'`. A Postgres statement log then holds a verifier, never the password. The plaintext reaches only core, once, in the type 111 candidate message.

**Search path (25 November 2026).** The application is not trusted with the names the admin runs. Its group may own the database or hold `CREATE` on a schema, so it can plant a function that matches a call better than the built-in one, or a view named like a system view and put it first with `ALTER DATABASE ... SET search_path`. Either way it could run code as the admin or show a false count of zero sessions. Every login of this client (stage, canary, retire, inspect and the [ADR 0015](0015-database-issuance-and-session-termination.md) adapter) therefore sends `search_path=pg_catalog` as a startup parameter, which outranks the database's and the role's settings. Every name the client's statements use is in `pg_catalog`. A statement added later must qualify any other name. A pooler that refuses the parameter makes the login fail. This pins name lookup only: a database owner can still set other options that make an admin call fail. The `melt deploy` provisioning ceremony uses another client. Since 26 November 2026 (`pg-rotation-retire-followups-and-qualified-admin-sql`) its admin session sends `set search_path = pg_catalog` before any statement, and its statements name every other object with a schema. The Platform seed's admin statements name `pg_catalog` objects and operators explicitly.

### 3. How the broker learns the active login name

The login name travels **in the vault entry**, beside the password: the secret's bytes are `<login>:<password>` (the first `:` splits, role names cannot contain `:`). One entry, one version, one atomic flip: core's activation (ADR 0007) switches login and password together, so there is no window in which the broker has the new login with the old password. The broker starts with `--login-from-secret` (implied by the rotation flags). For each connection it takes the user name from the grant and uses the rest as the SCRAM password. The workload sees neither. A secret with no `:` or an unknown shape is refused as an upstream authentication failure.

Rejected: a role name derived from the version number (breaks when any other writer bumps a version), and a separate non-secret name entry (two entries cannot flip atomically).

### 4. The three adapter methods

All three run in `ccsd-pg-broker`, on a separate thread with a blocking poll of core (`RotationCarrier`, the type 102 to 111 orders) and its own short-lived admin connection per call, bounded by `--rotation-timeout-ms`.

* **`stage_rotation`**: find the old role (tag `v<old>`). Choose the other one. Generate 32 random bytes as 64 hex characters. In one simple-query transaction: `ALTER ROLE cand LOGIN PASSWORD '<verifier>'`, `COMMENT ON ROLE cand IS 'ccsd v<new> stage <op>'`, `GRANT G TO cand`. Return `Staged { candidate = digest of the handle, secret = "<cand>:<password>" }`. The **handle** is `pg-role:<cand>:<op hex>`, which is not secret. The broker keeps `<cand>:<password>` in memory, as `Zeroizing`, under the digest, only for the canary. A refused statement is `Failed` (nothing staged, the transaction rolled back). A connection cut after the statement was sent, or a timeout, is `Ambiguous`.
* **`canary`**: log in as the candidate with the password held in memory, run `SELECT 1`, and compare the answer. The statement is a constant in reviewed code. An authentication refusal (SQLSTATE class 28) is `Failed`. Any other failure is `Ambiguous`. A candidate not in memory (the broker restarted) is `Failed`, which is safe: the job fails and the candidate is retired.
* **`retire`**:
  * `target Old` (after activation): `ALTER ROLE old NOLOGIN PASSWORD NULL` and `COMMENT ... 'ccsd v<old> retiring <op>'` (section 6 writes `retired`), then read the role back from `pg_roles`, end its open sessions (section 6) and answer `Confirmed` only if `rolcanlogin` is false and the server lists no session of the role. The adapter does not know the old password (core does), so the read-back of the server's own attribute is its verification. The test, which does know it, also logs in directly with the old password and requires a refusal.
  * `target Candidate` (after a failed canary or an abort): the same for the role tagged `v<new>`, and, if the candidate's password is still in memory, a login attempt that must be refused. A candidate role that does not exist is `Confirmed` (nothing to retire).
  * Outside the termination step of section 6, a statement refused by Postgres is `Failed` and a cut connection is `Pending` (not confirmed, a human retries). This covers the denial, its read back and, after a count of zero, the final tag. A termination step that does not count zero is `Residual`. Every retire is idempotent.

`inspect(operation_id)` reads both roles' tags and answers `Issued` when a tag names that finished operation (a stage or a retire, never a `retiring` tag), `NotIssued` when none does, `Unknown` when Postgres cannot be reached. `candidate_secret` returns none: the password of a lost stage cannot be recovered. Core then fails the job and the broker retires the candidate, as ADR 0007 already decides for a candidate with no bytes. A reconcile never repeats an effect.

### 4a. The broker's session bounds the admin credential

The admin credential is released against the broker's own bound session (ADR 0013). A session lasts at most 60 seconds and core refuses it as unknown after a core restart. Then the admin call is refused (refusal 13) and an adapter call answers `Failed`, `Ambiguous`, `Pending` or `Unknown` by its rules, never a success. The broker supervisor must bind a new session and start a new broker. The test does that after each kill. A new broker has lost any in-memory candidate, so a canary after a restart fails safe. For a broker that `melt deploy` starts, a supervisor renews the session and does this rebind itself ([ADR 0035](0035-melt-deploy-broker-session-supervisor.md)).

### 5. Crash behaviour

At every step either the old or the new password logs in:

* A crash of core at stage leaves the old role active and untouched, and at worst a candidate role whose password nobody holds. The job restarts `outcome_unknown` or staged, and reconcile retires the candidate.
* A crash at canary changes nothing. A crash at activation is core's journal rule (ADR 0007): the vault flip is atomic with its record.
* A crash at retire leaves the old role `LOGIN` or `NOLOGIN`. The new role was already active in the vault, so the workload path works either way. Retire is idempotent.
* The broker is not the owner of state. A broker restart loses only the in-memory candidate, which makes a canary fail safe.

### 6. What retire claims

Changed 25 November 2026 (`ccsd-pg-rotation-retire-ends-old-sessions`). Until then retire denied new logins only, and a session opened with the old password outlived a rotation reported `complete`.

Retire of the old role claims two things, in this order: **new logins** as the old role are refused, and the **server showed zero sessions** of it. A retire of a candidate (a failed canary or an abort) denies only, because the candidate's password was never issued to a workload.

**The termination step** runs on the same admin connection, with the code of [ADR 0015](0015-database-issuance-and-session-termination.md) section 3 (`terminate_role_sessions` in `pg_issue.rs`):

1. `ALTER ROLE old NOLOGIN PASSWORD NULL`, the tag `ccsd v<old> retiring <op>`, and the read back of `rolcanlogin`. Denial comes first, so a terminated client cannot log in again.
2. `pg_terminate_backend(pid)` for each backend of the role in `pg_stat_activity` (every `usesysid` match, no filter on `backend_type`).
3. A recount of that list, repeated for at most half of `--rotation-timeout-ms`.
4. Only a count of zero writes the tag `ccsd v<old> retired <op>` and answers `Confirmed`.

**Privilege.** The server lets a role signal only backends of roles whose privileges it holds. For the call the admin runs `GRANT old TO CURRENT_USER WITH INHERIT TRUE, SET FALSE` and then `REVOKE old FROM CURRENT_USER`. This temporary inheriting membership is what ADR 0015 found sufficient on Postgres 16. `pg_signal_backend` and superuser are not needed, and the admin's `ADMIN OPTION` on the pair is enough to grant it. The revoke runs on success and on every refused statement. A lost connection or a dead broker can leave the membership granted, so **every admin connection first revokes** the admin's own grant of both pair roles: a lost connection opens such a connection at once, and after a restart the next stage, retire or inspect does it. Until that next connection the membership stays. The issuance adapter ([ADR 0015](0015-database-issuance-and-session-termination.md)) does the same sweep (26 November 2026): every admin connection first revokes each membership of a `ccsdi_` role that the admin granted to itself with `INHERIT` and without `SET`, and reports the roles to its audit sink (`PgIssueAdapter::with_sweep_audit`). The admin must therefore not rely on a membership of a pair role that it granted to itself.

**Residual.** The termination step is the work of items 2 and 3, with the temporary grant and its revoke. Any other end of that step (a session still listed, a refused grant, signal or revoke, a connection lost during it) answers `Residual`. The job stays `retiring` with `provider_status residual`. A connection lost or a statement refused outside the step (the read back of item 1, the final tag of item 4) answers `Pending` or `Failed` instead (section 4). In every one of these cases `rotated` is false and the job is never `complete`. A person may ask for the retire again, within the five attempts of [ADR 0007](0007-rotation-and-releases.md), and a schedule retries it within its own bound. A fifth attempt that does not finish ends the job in the terminal state `retire_exhausted` (26 November 2026): no sixth retire is asked, the old role stays `NOLOGIN` or `LOGIN` as the last attempt left it, `rotated` stays false and `old_retiring` stays true. `ccsd-ctl rotation exhausted` lists such jobs and `ccsd-ctl rotation clear JOB` moves one to `retire_cleared`. Both changes are journaled and audited like every step. A retire whose outcome core lost is reconciled by `inspect`: a `retiring` tag names no finished retire, so the job returns to `retiring`.

**What an application sees.** A session on the old login is ended by the server: SQLSTATE `57P01`, "terminating connection due to administrator command", and the connection closes. An open transaction is rolled back. This happens to idle and busy sessions alike, at retire and not at activation. A session through the broker ends the same way. A new connection through the broker logs in as the new login. A new connection with the old password is refused (class 28). An application must reconnect and retry its transaction. A connection pool must drop the dead connection.

**Limit.** A backend that passed the login check before `NOLOGIN` committed and is not yet listed with its role when the recount runs is not counted. A prepared transaction is not a session and is not ended.

### 7. Not logged, not stored

No password (old, candidate or admin) appears in argv, the environment, a file, a log line, a journal record or an audit record. Core logs digests only. The adapter never prints SQL. The verifier appears only in the statement sent to Postgres. A debug defeat flag exists only behind test features (section 8).

### 8. Coverage list for scheduled rotation (`ccsd-m6-scheduled-rotation`)

| Adapter | `stage_rotation` | `canary` | `retire` | Notes |
|---|---|---|---|---|
| Postgres role password (this ADR, `ccsd-pg-broker`) | yes | yes (`SELECT 1` as the candidate) | yes (`NOLOGIN`, password removed, open sessions terminated and recounted, else `Residual`) | needs a provisioned group role, blue/green pair and an admin vault entry |
| GitHub App private key | no | no | no | GitHub exposes no API to rotate an App key. A person creates a new key in GitHub, and the old one is deleted there. `stage_rotation` stays `Unsupported`. |
| Fixture provider (tests) | yes | yes | yes | proves the job, not any provider |

The same list is in code as `ccsd_core::pg_rotation::ROTATION_COVERAGE`, and a test asserts the two agree. Scheduled rotation reads it through `adapter_coverage` (ADR 0007, "Scheduled rotation").

## Consequences and alternatives

* Rotation is done with a pair of roles, so the application sees a stable `current_user` only through `G`. `current_user` is the login role, which changes at each rotation. An application that stores objects under `current_user` must own them through `G`. That is stated to operators.
* Alternatives rejected. (a) Change the one role's password in place: no candidate, no canary, a lost password locks the workload out. (b) Create and drop roles with fresh names: needs `CREATEROLE` plus ownership reassignment for every object, and a crash leaves orphans. (c) A password file or an environment variable for the admin: forbidden by the owner decisions of 6 November 2026.
* Residual risk: the admin role can alter the pair and `G` membership. Core's policy and audit cover only its use, not the statements. One broker holds the admin password during a handshake.

## Validation

`ccsd/crates/core/tests/rotation_pg_process.rs` (M4, advisory, development-host): real `ccsd`, `ccsd-pg-broker`, `ccsd-ctl` and a real Postgres from melt testpg. Rotation end to end, a failed canary, an ambiguous answer and its reconcile, a SIGKILL of core at each step, a secret scan of argv, environment, files, logs, journal and audit with a positive control, and four defeat runs (a retire that skips `NOLOGIN`, a termination that does nothing, a canary that always passes, a stage that reuses the old password). Session termination (25 November 2026): a held session on the old login is ended with `57P01` and the job completes; a refused signal and a connection cut after the grant are `residual` and leave no temporary membership; a broker killed while terminating leaves the membership, and the reconcile after the restart removes it and does not complete the job. Planted names (section 2): with a better `count` and `shobj_description` in `public`, nothing the old login wrote runs as the admin; with an empty `pg_stat_activity` put first by the database's and the role's search path, a refused signal stays `residual` while the session lives. Both failed on the client without the startup setting.

Not proven: one host UID (broker, core, workload and test are one account), one Postgres version, plaintext loopback upstream only in the test (the TLS path is the same code as the workload path but is not exercised by this test), no real application, no session caught while still logging in, no second admin role separation beyond core's policy.

## References

[ADR 0007](0007-rotation-and-releases.md), [ADR 0013](0013-postgres-static-key-broker.md), [ADR 0002](0002-derivative-credentials.md), [ADR 0015](0015-database-issuance-and-session-termination.md), `ccsd/crates/core/src/pg_rotation.rs`, `ccsd/crates/core/src/rotation_client.rs`.
