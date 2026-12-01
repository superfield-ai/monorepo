# ADR 0035: the melt deploy broker session supervisor

**Status:** Proposed. Built and run as real `ccsd`, `ccsd-pg-broker` and `melt` processes with a real Postgres, on one machine and one UID. No real infrastructure.
**Date:** 2026-11-15
**Scope:** [ADR 0013](0013-postgres-broker.md) (broker session, "Not implemented"), [ADR 0014](0014-postgres-rotation-model.md) (section 4a, the broker's session bounds the admin credential), `melt/crates/melt-cli/src/deploy/pg_session.rs`, `ccsd/crates/protocol/src/renewal.rs`, `ccsd/crates/core/src/session_keep.rs`.
**Reviewers / acceptance evidence:** `melt/crates/melt-cli/tests/deploy_pg_rotation.rs` (the tests of the session supervisor, a host restart, a held deployment, a denial and the runbook steps), the unit tests in `pg_session.rs`, `ccsd/crates/core/tests/session_keep_process.rs`, advisory, local.
**Supersedes / superseded by:** None. It closes the gap recorded in the runbook, "Secret rotation", step 5.

## Context

A broker that `melt deploy` starts in rotation mode holds a session that lasts 60 seconds. Only CCSD's fastenv watcher renews a session, and a deploy-started broker has none. So it stopped serving after about a minute. Core also invalidates sessions on an unclean restart, and a clean restart keeps them only until they expire.

## Decision

1. **A supervisor per declaration, started by `melt deploy`.** `melt deploy pg-supervise <spec> <role>` runs detached, in its own process group, as the deploying UID. A later deploy ends it and starts it again, and `melt deploy stop` ends it before the broker.
2. **Renew, then rebind.** Every 20 seconds it sends `SessionRenew` (wire type 44, already in the protocol) as the session's owner. Core's too-early refusals (8 and 9) are not failures. A session that is over (item 11), such as one a crash restart closed, makes it bind a new session as the administrator and start the broker again on it. The old broker is ended only after the bind succeeds, so a refused bind leaves it alone.
3. **Fail visibly.** When the renewal or rebind cannot succeed and the session is past its 60 second bound, the supervisor ends the broker and records `failed` with the reason. Before that bound it records `degraded`. It keeps retrying, so a core that returns serves again with no manual step. A denial is the exception (item 11).
4. **Status names it.** `melt deploy status` prints one `pg_rotation <role>` line: `broker serving`, `DEGRADED`, or `FAILED` with the reason. A missing supervisor, a stale report and a broker that does not listen are each `FAILED` by name.
5. **No secret.** The supervisor holds the session id and the binding the deploy derived. The broker still gets every password from core.
6. **Numbers.** No wire type, refusal code, audit action or journal record type. The client call `CcsdClient::session_renew` sends the existing type 44.
7. **Melt restarts it after a host restart, 25 November 2026** (feature `melt-pg-supervisor-survives-reboot`). `melt deploy resume <spec>` is melt's startup path. For each declaration whose session record the deploy state still holds, it starts the supervisor again, and the supervisor starts the broker, on a new session when the old broker is gone. It provisions and deploys nothing. It starts nothing when a supervisor runs, and a lock file keeps two commands from starting two. `melt deploy stop` removes the record, so a stopped broker stays stopped. No systemd unit and no Docker restart policy is added.
8. **A restart is named.** Status says `DEGRADED` while the restart is in progress. It says `FAILED` when the supervisor cannot start (the command exits 1) or has no serving broker within the 60 second bound, and the supervisor keeps retrying.
9. **A recorded pid is checked.** After a reboot a recorded pid may name any process. A supervisor counts only when its command line is `pg-supervise <spec> <role>` and its standard error is that declaration's log. A broker counts only when it was started with the recorded session.
10. **The record is read again under the lock, 28 November 2026** (feature `ccsd-power-loss-recovery-completes`). The supervisor waits for the deploy lock before it binds a new session, and that wait has no bound. Once it holds the lock it reads the session record again. A newer session whose broker runs is kept and renewed. A record that is gone, as `melt deploy stop` leaves it, ends the supervisor with nothing bound or started.

11. **What a refused renewal means, 30 November 2026** (feature `ccsd-hand-bound-db-session-renewal`, decided from canon, the most conservative option). The supervisor took every refusal but "too early" as a lost session. So a renewal that reached core late, refused 17 because its observation was over 5 seconds old, or refused for a journal fault, bound a new session and restarted the broker. A denial did the same, and a denial of one session does not cover the next one, so the rebind gave back what the responder took away. `ccsd_protocol::renewal::judge` now reads the code for every renewal loop:
    - **Alive:** 8 and 9.
    - **Over:** 12, 14 and 16. Core holds no such session, it expired, or its policy epoch passed. A new session may be bound, and core checks it against today's policy and denials.
    - **Denied:** 13. The broker is ended, the failure is recorded and nothing is bound or started again. `melt deploy resume` asks core for the recorded session and gets the same answer. A person who runs `melt deploy` again binds a new session.
    - **Later:** every other answer, an unreachable core included. The same session is asked again each second, and the broker is ended only past the session's bound.

    A broker that stopped is started on a new session only after core has answered for the old one as alive or over. To make this possible core answers a **renewal** of a session an unclean restart invalidated, with no denial on its ID, its principal or the store, as `UnknownSession` (12). It answered `Denied` (13), which no caller could tell from a revocation. Every use of that session is still refused `Denied`, it is never extended, and a reconcile is still confirmed only by a responder. A denial the journal missed but the latch holds still answers `Denied` after the restart. No wire type, refusal code, audit action or journal record is added.

    The supervisor's wait for the deploy lock has no bound, so under the lock it asks core for the session again, and binds only when that answer is alive or over. `session keep` has no such wait: it binds straight after the answer that says the session is over. A rebind or bind core refuses is tried again after 1 second, then twice as long each time up to 30 seconds, because core audits every try and the journal is bounded. `session keep` starts a broker that keeps ending, or does not start, no sooner than 5 seconds after its last start, then twice as long each time up to 30 seconds.
12. **`ccsd-ctl session keep`, 30 November 2026.** The shipped command for a broker the operator starts by hand. It binds as `session bind` does, runs the broker command as its child with the two session flags added, renews every 20 seconds and follows item 11, so it survives a core restart while core's journal has room ("Consequences and limits"). After a denial it stops the broker and stays up doing nothing, so a service manager that restarts failed commands does not bind again by itself. The command is bounded by its own life: stop it and the session ends within 60 seconds. It adds no authority: the administrator binds and the owner renews, so its `--uid` must be its own UID. When core answers a renewal as too early after a reply was lost, it counts the session as extended no earlier than that lost renewal. The operator order and the runbook use it.

## Alternatives rejected

- The daemon's `--pg-workload` supervision: it starts a broker only on a bind and does not renew an operator-bound session.
- Letting an administrator renew another UID's session, so `session keep` could serve a workload under its own UID: it widens renewal authority, which is the owner's alone.
- A `session keep` that renews and leaves the broker to another UID: a rebind makes a new session, and the command cannot restart another account's broker on it. So the scaffold's new-host order runs the operator, the brokers and the workloads as one account, at the cost melt records (`melt/docs/design/deploy.md`, "Operator order for a new host", "One account").
- A new refusal code for a restart-invalidated session: `UnknownSession` already says what the caller needs, and melt's client already documented it so.
- A rebind after any `Denied` answer, with core telling the two apart elsewhere: a caller that does not know the difference would bind.
- A longer session: the 60 second bound is policy (runtime chapter 7, step 2).
- A broker that renews itself: the broker is not the session's binder and holds no administrator authority.
- A systemd unit or a Docker restart policy to restart the supervisor: Melt replaces Docker and Kubernetes, so Melt restarts its own processes.
- A redeploy as the recovery step: it needs the Postgres administrator's broker and can change workloads.

## Consequences and limits

One host UID is expected: the deploy, the supervisor, the broker, the workload and the test are one account. Core answers a UID that does not own a session `UnknownSession` whether or not it is denied. So `melt deploy` and `melt deploy plan` refuse a `pg_rotation` entry whose `owner_uid` is not the deploying UID, and a supervisor that finds one renews and rebinds nothing: the broker ends at the session's bound and the status says why. Until 30 November 2026 such an entry was rebound every 20 seconds. A denial of one session covers that session only. One that arrives after core answered the supervisor and before the new bind does not stop the new session, and a responder who must stop a UID denies the principal. A denial core could not latch (`NotDurable`) is lost by a restart, as before.

**No session is served without limit.** Every renewal is a journal record with its audit, and core's journal is bounded and never compacted (architecture, "Single-writer journal": 64 MiB, which is 67,108,864 bytes, and 1,048,576 records). The figure for how long a host serves is an estimate from one measurement:

- **Measured**, 30 November 2026, one development host, debug build: with one `session keep` and nothing else writing, the journal grew by exactly 270 bytes at each of six renewals.
- **Arithmetic**: a renewal each 20 seconds is 4,320 a day, so 1,166,400 bytes a day for each renewal loop. 67,108,864 bytes last about 57 days with one loop, 28 with two and 19 with three. The record bound would take about 80 days with three, so the byte bound comes first.
- **Not counted**: binds, database connections and their reauthorizations, and every other audited call add records, so a real host has less time.

At the bound core refuses every call as `JournalFault` (25), as for any journal write it cannot make (ADR 0010, "Journal faults"). Read in the code, not run by any test. The runbook says what the operator sees and can do ("The CCSD journal is bounded"). This limit holds for every renewal loop, the daemon's watcher and the deploy supervisor of this ADR included, and is not lifted here. No plan feature covers compaction. A reboot ends the supervisor, and `melt deploy status` names that as a missing supervisor until `melt deploy resume` runs. Nothing in this tree runs that command at boot: the host's start-up does, after it starts core. `resume` restores the broker only, not the spec's workloads. A separate broker UID is not built. A broker started by hand, with no session record, is not renewed, and the deploy says so. Restarting the broker on a rebind drops open workload connections, which reconnect.

## Validation

In `deploy_pg_rotation.rs`: the broker serves after 75 seconds, survives a crash restart of core (with a responder confirming the reconcile) and serves past the new session's bound. Core stopped for longer than the bound leaves status `FAILED` with the broker stopped, and recovers when core returns. Defeat run: the supervisor is killed, the workload login fails after the bound, and status names the missing supervisor.

The host restart is simulated: the supervisor, the broker, the deploy's service, the administrator's broker and core are killed with SIGKILL, core starts again, and `melt deploy resume` runs. The workload connects again with no redeploy. A second test shows `DEGRADED` during a restart and `FAILED` by name for a supervisor that cannot start and for core that stays down. Defeat run: with `MELT_TEST_NO_PG_RESUME=1` the status says `FAILED` and the workload login fails.

`a_deployment_held_for_three_session_lifetimes_keeps_serving_and_rebinds_after_a_core_restart` holds the supervised broker and the administrator's `session keep` broker for 180 seconds, then crashes core and confirms the reconcile. `a_denied_session_is_not_rebound_by_the_supervisor_or_by_resume` denies the rotation session on the real core. The late and undecided answers are scripted by a stand-in core in `pg_session.rs`, with a defeat run that reads them as before. `defeat_run_an_admin_broker_nothing_renews_refuses_the_login_and_the_deploy_after_the_bound` starts that broker with `session bind` alone, and the login and a deploy then fail. `session_keep_process.rs` runs `session keep`, a lost renewal reply included.

Not proven: a separate broker UID, a real host reboot, a TLS upstream, a policy refusal on rebind (only an unreachable core is run), and a real late answer from a real core.
