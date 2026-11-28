# ADR 0035: the melt deploy broker session supervisor

**Status:** Proposed. Built and run as real `ccsd`, `ccsd-pg-broker` and `melt` processes with a real Postgres, on one machine and one UID. No real infrastructure.
**Date:** 2026-11-15
**Scope:** [ADR 0013](0013-postgres-broker.md) (broker session, "Not implemented"), [ADR 0014](0014-postgres-rotation-model.md) (section 4a, the broker's session bounds the admin credential), `melt/crates/melt-cli/src/deploy/pg_session.rs`.
**Reviewers / acceptance evidence:** `melt/crates/melt-cli/tests/deploy_pg_rotation.rs` (three tests named for the session supervisor and three for a host restart), advisory, local.
**Supersedes / superseded by:** None. It closes the gap recorded in the runbook, "Secret rotation", step 5.

## Context

A broker that `melt deploy` starts in rotation mode holds a session that lasts 60 seconds. Only CCSD's fastenv watcher renews a session, and a deploy-started broker has none. So it stopped serving after about a minute. Core also invalidates sessions on an unclean restart, and a clean restart keeps them only until they expire.

## Decision

1. **A supervisor per declaration, started by `melt deploy`.** `melt deploy pg-supervise <spec> <role>` runs detached, in its own process group, as the deploying UID. A later deploy ends it and starts it again, and `melt deploy stop` ends it before the broker.
2. **Renew, then rebind.** Every 20 seconds it sends `SessionRenew` (wire type 44, already in the protocol) as the session's owner. Core's too-early refusals (8 and 9) are not failures. Any other refusal from core, such as an unknown session after a crash restart, makes it bind a new session as the administrator and start the broker again on it. The old broker is ended only after the bind succeeds, so a refused bind leaves it alone.
3. **Fail visibly.** When the renewal or rebind cannot succeed and the session is past its 60 second bound, the supervisor ends the broker and records `failed` with the reason. Before that bound it records `degraded`. It keeps retrying, so a core that returns serves again with no manual step.
4. **Status names it.** `melt deploy status` prints one `pg_rotation <role>` line: `broker serving`, `DEGRADED`, or `FAILED` with the reason. A missing supervisor, a stale report and a broker that does not listen are each `FAILED` by name.
5. **No secret.** The supervisor holds the session id and the binding the deploy derived. The broker still gets every password from core.
6. **Numbers.** No wire type, refusal code, audit action or journal record type. The client call `CcsdClient::session_renew` sends the existing type 44.
7. **Melt restarts it after a host restart, 25 November 2026** (feature `melt-pg-supervisor-survives-reboot`). `melt deploy resume <spec>` is melt's startup path. For each declaration whose session record the deploy state still holds, it starts the supervisor again, and the supervisor starts the broker, on a new session when the old broker is gone. It provisions and deploys nothing. It starts nothing when a supervisor runs, and a lock file keeps two commands from starting two. `melt deploy stop` removes the record, so a stopped broker stays stopped. No systemd unit and no Docker restart policy is added.
8. **A restart is named.** Status says `DEGRADED` while the restart is in progress. It says `FAILED` when the supervisor cannot start (the command exits 1) or has no serving broker within the 60 second bound, and the supervisor keeps retrying.
9. **A recorded pid is checked.** After a reboot a recorded pid may name any process. A supervisor counts only when its command line is `pg-supervise <spec> <role>` and its standard error is that declaration's log. A broker counts only when it was started with the recorded session.
10. **The record is read again under the lock, 28 November 2026** (feature `ccsd-power-loss-recovery-completes`). The supervisor waits for the deploy lock before it binds a new session, and that wait has no bound. Once it holds the lock it reads the session record again. A newer session whose broker runs is kept and renewed. A record that is gone, as `melt deploy stop` leaves it, ends the supervisor with nothing bound or started.

## Alternatives rejected

- The daemon's `--pg-workload` supervision: it starts a broker only on a bind and does not renew an operator-bound session.
- A longer session: the 60 second bound is policy (runtime chapter 7, step 2).
- A broker that renews itself: the broker is not the session's binder and holds no administrator authority.
- A systemd unit or a Docker restart policy to restart the supervisor: Melt replaces Docker and Kubernetes, so Melt restarts its own processes.
- A redeploy as the recovery step: it needs the Postgres administrator's broker and can change workloads.

## Consequences and limits

One host UID is expected: the deploy, the supervisor, the broker, the workload and the test are one account. A reboot ends the supervisor, and `melt deploy status` names that as a missing supervisor until `melt deploy resume` runs. Nothing in this tree runs that command at boot: the host's start-up does, after it starts core. `resume` restores the broker only, not the spec's workloads. A separate broker UID is not built. A broker started by hand, with no session record, is not renewed, and the deploy says so. Restarting the broker on a rebind drops open workload connections, which reconnect.

## Validation

In `deploy_pg_rotation.rs`: the broker serves after 75 seconds, survives a crash restart of core (with a responder confirming the reconcile) and serves past the new session's bound. Core stopped for longer than the bound leaves status `FAILED` with the broker stopped, and recovers when core returns. Defeat run: the supervisor is killed, the workload login fails after the bound, and status names the missing supervisor.

The host restart is simulated: the supervisor, the broker, the deploy's service, the administrator's broker and core are killed with SIGKILL, core starts again, and `melt deploy resume` runs. The workload connects again with no redeploy. A second test shows `DEGRADED` during a restart and `FAILED` by name for a supervisor that cannot start and for core that stays down. Defeat run: with `MELT_TEST_NO_PG_RESUME=1` the status says `FAILED` and the workload login fails.

Not proven: a separate broker UID, a real host reboot, a TLS upstream, and a policy refusal on rebind (only an unreachable core is run).
