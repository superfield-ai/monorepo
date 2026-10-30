# Postmortem: dogfooding workctl, 29 to 30 October 2026

Status: loop stopped by the owner on 30 October 2026. Written the same day.

## Summary

We tried to make development progress on the monorepo by running `workctl run`
against the plan for about six and a half hours (20:00 on 29 October to about
02:30 on 30 October UTC). Four features merged. No feature merged in the last
three hours. The owner stopped the loop and decided workctl is not ready to
drive development yet.

The loop did not fail in one place. Seven separate limits stacked. Each one
alone would have cost hours. Together they kept the host at about 5% use
(load average 0.6 on 16 cpus) while the plan stood still.

## Impact

- Plan went from 923 to 927 of 964 features done.
- Merges in the window: `platform-blueprint-engine-baseline` (20:36),
  `workctl-run-parallel-dispatch` (22:03), `platform-surface-publication`
  (22:28), `platform-ci-request-executor` (23:14). One of the four is a fix to
  workctl itself.
- The runner that was already up for 16 hours before the window had merged
  about a dozen features, so the rate did not improve: roughly 0.7 per hour
  before and after.
- Zero merges from 23:14 until the stop. About 3.25 hours.
- Four features were wrongly parked as "needs an operator" until the owner
  logged in again and they were released (up to about an hour; the exact time
  is not confirmed).

## What went wrong

### 1. One feature at a time

`workctl run` handled one unit per cycle. It blocked on `run_with_timeout`
before picking the next (`ctl/workctl/src/continuous.rs:1441-1445`). Agent
round, then forge CI, then merge, all in a line.

Fixed in v0.16.0 (`--workers N`, merged as `60be08af`). The fix did not help
the same day, because of limit 2.

### 2. The plan had almost nothing ready

A feature starts only when every dependency is merged
(`ctl/crates/core/src/dag.rs:53-58`, `feature_deps_closed`). At the end the
planner showed 1 ready feature. 33 of the 37 open features were `specced` and
waiting on dependencies. With `--workers 3` there was nothing to run beside
the one ready feature.

A ticket exists to start dependents on a stacked branch while a dependency's
CI runs (`workctl-run-develop-dependents-during-dep-ci`). It is not built.

### 3. The CI gate is slow and uses a fraction of its cpus

The `cargo test` gate took 16 to 33 minutes per run. Evidence from the
`platform-ci-request-executor` run:

- 468 test binaries ran one after another. Their times sum to 1606 seconds.
  The gate took 1737 seconds.
- The run used 1.7 of its 4 allowed cpus on average.
- One binary, `wham/crates/ui-core/tests/table_queue.rs`, took 290 seconds for
  3 tests.
- A platform change selected about 14 packages.

A feature needed 2 to 5 CI runs. `fastenv-grant-host-tests-fail-on-trunk`
needed 5.

Not fixed. Candidate fixes were looked at (nextest, sharding, fixing
`table_queue`). None was changed. nextest is not in the CI image, and the
report parsers read cargo's own output.

### 4. The agent step repeated the CI test run

`develop-feature` step 6 told the agent to run `cargo test -p` on every
selected package. Forge CI ran the same tests again afterward. This cost 5 to
20 minutes per feature.

Fixed: the step now runs only the tests the feature adds, plus the defeat run
(commit `cd97b19b`, flow version 3).

### 5. An expired login looked like a feature problem

The Claude login expired during the run (about midnight; the exact time is not
confirmed). The runner logged "claude login has expired" 27 times. Each skipped
round counted as "no progress". After two, a feature was parked as "needs an
operator". Four features were parked this way:
`fastenv-native-containment-prototype`,
`forgectl-dynamic-lanes-and-pending-batches`, `fastenv-network-relay`, and
`platform-ci-protected-flowd-dispatch`.

Nothing alerted. The log kept growing, so the "stuck" check passed. A
`/login` by the owner at 00:51 fixed it, and `workctl unpark` released the
four. The park reason was the generic "Spin".

Related and unresolved: the first runner (up 16 hours) had
`CLAUDE_CONFIG_DIR` set to the `.claude-sd` login. The docs say workctl uses
the `.claude-lg` login. We did not confirm which one its agents used.

### 6. The agent sandbox cannot run what some test plans need

Agents run in a container with no network, no Docker client, no flowd, and no
`node_modules`. Features whose test plans need those came back BLOCKED or
unverifiable:

- `platform-ci-protected-flowd-dispatch`: BLOCKED four times. It needs a real
  protected flowd. The agent also claimed flowd's gRPC API cannot carry a
  commit or return logs. We did not verify that claim.
- `fastenv-network-relay`: the agent could not run Docker conformance and
  replied DONE with no new commit.

### 7. The runner skipped CI when the agent added no commit

For `fastenv-network-relay` the agent kept replying "the fix is already at
HEAD". The runner then logged "sync and CI skipped" and parked the feature. The
one CI run on that head (`38c7238a`) had been killed (exit 143) when the old
runner was stopped. Nothing ran it again until it was started by hand. A
`coded` feature with no passing CI on its head should get CI regardless of
what the agent says.

### 8. A hard-coded review gate

`check_merge_ready` always demanded a review verdict (`review-missing`,
`review-fail`, `review-stale`). The `develop-feature` flow produced it by
running a second model as reviewer. The owner decided on 30 October that
review is not a forgectl type: a review belongs in the acceptance criteria and
another process decides what to do with it.

Interim step taken: a `ci.waive_review` key (commit `9cac9ea8`). It was
superseded the same day. The real removal was started and stopped (see Open
state).

## What we got wrong

- **The old runner was stopped with a CI run in flight.** That killed the
  `fastenv-network-relay` run on its fix commit (limit 7).
- **`ci.waive_review` was committed to `.forgectl.yaml` before the build that
  reads it was installed.** The installed forgectl rejects unknown `ci` keys.
  Every forgectl call that read the config failed until the key was removed
  (commit `7f4f029d`). It was out for a few minutes. We do not know whether a
  runner step was hit.
- **Status reports were wrong or noisy.**
  - The dashboard "In progress" count showed claims, not running work: 4
    claimed, 1 running.
  - A supervisor report said the host had no Docker. That was the agent's
    sandbox.
  - A 5-minute and then 15-minute cron plus a supervisor produced dozens of
    near-identical "alive, log growing" reports and caught none of limits 5 and 7.
- **Too much was built while the loop was running.** Config, flow, and docs
  were edited on `main` while the runner was merging into it.
- **A subagent worktree landed inside the repo** (`.claude/worktrees/`), against
  the worktree rule. It was moved afterward.

## What worked

- The sandbox and egress rules held. No agent ran unconfined.
- Four features merged with passing CI.
- The release process cut `v0.16.0` (tagged and pushed) and the sandboxed
  end-to-end gate passed.
- Every failure above was found from logs, plan state, and process state. None
  needed a guess.

## Open state (nothing was cleaned up)

- `main` is 4 commits ahead of `origin/main`, not pushed: `cd97b19b`
  (`develop-feature` step 6), `9cac9ea8` (`waive_review` code, review steps
  removed from the repo flow file), `c519e2b7` (version bump to 0.16.1), and
  `7f4f029d` (key removed from `.forgectl.yaml`).
- Source says version 0.16.1. Installed binaries are 0.16.0. There is no
  `v0.16.1` tag.
- The registered `develop-feature` flow in workctl is version 3. It still has
  the review steps. The repo file does not.
- `main` contains `waive_review` code, but no config sets it.
- An unfinished removal of the review type sits in
  `~/tmp/superfield-worktrees/monorepo/remove-review-primitive` (branch
  `feature/forgectl-remove-review-primitive`, 86 uncommitted edits, builds not
  verified).
- Plan tickets: `workctl-run-develop-dependents-during-dep-ci` (an agent had
  started it), `forgectl-remove-review-primitive` (specced).
- Four features still hold claims from the stopped runner: the four in limit 5.
  `fastenv-network-relay` has no passing CI on its head.
- Worktree `waive-review` (merged) can be removed.

## Conditions to resume

These are the gaps that made the loop unusable. They are not a plan.

1. A CI gate under about 10 minutes for a typical change.
2. Several independent features ready at once, or dependents that start while a
   dependency is in CI.
3. A login or quota failure stops the loop and says so. It never parks
   features.
4. A coded feature with no passing CI on its head is run through CI without an
   agent round.
5. Features whose test plans need Docker or flowd are marked as host-run, or
   the sandbox can run them.
6. One status command that says what is running, what is in CI, and what is
   parked, with reasons.
7. No config key lands before the installed build reads it.
