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

## Resume conditions check, 14 November 2026

Checked by `loop-resume-conditions-checked` against the ctl build on `PATH`: `workctl 0.21.0 (bff23ee2)` and `forgectl 0.21.0 (bff23ee2)` (`workctl --version`, `forgectl --version`). Evidence is commands run read-only (no `workctl run`, `work` or `loop`, no `flowd`, no `forgectl run-ci`) and code read. Result: 2 of 7 met, 5 not met. The loop stays paused. Whether it resumes is the owner's decision, and no condition was changed to make a count come out.

`workctl queue` does exist in the installed build, contrary to an earlier note that 0.21.0 lacked it. `workctl queue --json` printed a queue of 5 entries, all unclaimed, ordered "bump, then priority_rank ascending, then downstream_value descending, then id". `workctl --help` lists `queue`.

| #   | Condition                                                                             | Status                                    | Evidence                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           | Closing feature (group `consumer-findings`)             |
| --- | ------------------------------------------------------------------------------------- | ----------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------- |
| 1   | CI gate under about 10 minutes                                                        | Not met                                   | `grep nextest ci/Dockerfile` finds nothing (exit 1). `time bash scripts/ci-gates.sh fast` took 2m31s (151s) for the `fast` gate alone, before any `cargo test`. No run of the `ci` gate on a typical change is recorded under 10 minutes.                                                                                                                                                                                                                                                                                                                                                                                                          | `workctl-resume-ci-gate-under-ten-minutes`              |
| 2   | Several features ready, or dependents start during a dependency's CI                  | Met                                       | `workctl run --help` shows `--stack-depth` "[default: 2]": a feature whose dependency "is coded, has passed its fast gate and is in CI may start in a worktree on that dependency's branch". `workctl queue --json` listed 5 unclaimed entries. Code: `DEFAULT_STACK_DEPTH` in `ctl/crates/core/src/lib.rs:80`, `ctl/workctl/src/continuous.rs:140-146`, `ctl/workctl/src/stacking.rs`. Defeat check: reverting `DEFAULT_STACK_DEPTH` (`ctl/crates/core/src/stacking.rs:29`) from 2 to 0 makes `workctl run --help` print `[default: 0]`, so the cited command no longer shows the condition. Not run, because it needs a ctl rebuild and install. | None needed                                             |
| 3   | A login or quota failure stops the loop and says so, never parks features             | Met in source, not in the installed build | A missing or expired login is refused by `forge_sandbox::check_login` (`ctl/crates/sandbox/src/lib.rs:1191`, "login has expired"). The loop has no halt for it: `classify_refusal` (`ctl/workctl/src/continuous_parking.rs:11-35`) has no login case, and a failed round returns `NoProgress` (`ctl/workctl/src/continuous.rs:490-497`), which can park as `Spin`. Quota has a `VendorExhausted` park reason, which parks with backoff and does not stop the loop.                                                                                                                                                                                 | `workctl-resume-login-failure-halts-loop`               |
| 4   | A coded feature with no passing CI on its head goes through CI without an agent round | Not met                                   | `RoundOutcome::NoNewCommit` does not earn sync (`ctl/workctl/src/round_outcome.rs:20-26`) and logs "no commit beyond ...; sync and CI skipped" (`:49-60`). That is the behaviour that parked `fastenv-network-relay`.                                                                                                                                                                                                                                                                                                                                                                                                                              | `workctl-resume-coded-feature-without-green-ci-runs-ci` |
| 5   | Test plans that need Docker or flowd are host-run, or the sandbox can run them        | Not met                                   | `forgectl set-test-surfaces` exists, but workctl only prints the field into the prompt (`ctl/workctl/src/prompt_context.rs:89`). Nothing in `ctl/workctl/src/queue.rs` or `continuous.rs` reads it to keep a feature from the sandboxed agent. `ci/not-run-in-ci.tsv` lists tests CI skips, which is not a host-run marker for features.                                                                                                                                                                                                                                                                                                           | `workctl-resume-host-run-test-plans`                    |
| 6   | One status command: running, in CI, parked, with reasons                              | Not met                                   | `workctl status` ran. It reports the build, the runner verdict, plan, execution-store, parking-store and reply-store as `ok`, and per-attempt parked reason and recovery condition (`ctl/workctl/src/status.rs:78`, `:414-415`). For CI it printed: "flowd not-queried: socket reachable, protocol has no status request, records not queried". It cannot say what is in CI.                                                                                                                                                                                                                                                                       | `workctl-resume-status-reports-ci-in-flight`            |
| 7   | No config key lands before the installed build reads it                               | Not met                                   | In a scratch repo, `.forgectl.yaml` with `ci: {bogus_key_zzz: true}` made `forgectl show` fail: "sets 'ci.bogus_key_zzz', which forgectl does not know". That is the 30 October failure. No step in `scripts/ci-gates.sh` or `ci/` runs the installed forgectl against a candidate `.forgectl.yaml`.                                                                                                                                                                                                                                                                                                                                               | `forgectl-resume-no-config-key-before-installed-build`  |

Dependency on `forgectl-gate-authority-not-caller-chosen`: it merged as `7bb7e896` on 14 November 2026. It makes the plan-only commands (`set-ci`, `adopt-merged`, `set-default-branch`, `import`) leave the flowd gate, so `adopt-merged` no longer starts flowd. It is not in the installed forgectl (0.21.0, `forgectl --version`) until the owner cuts a ctl 0.22.0 release, so every finding above was made against the build without it. It does not change conditions 1 to 5 as worded. Condition 6 recheck: the status command still reports flowd as not queried, so the merge does not close it, and a planner-only `adopt-merged` stops starting flowd only after the release. Condition 7 recheck: the merge does not add a guard against a config key the installed build rejects, so it stays not met. Both rechecks stand as not met at `7bb7e896`.

The six features above are specced, in `consumer-findings`, each with a defeat run. Each rechecks its own condition when it merges.

### Condition 7 recheck, 14 November 2026

Condition 7 is met. `scripts/check-forgectl-config-known.sh` runs the forgectl on `PATH` against a scratch copy of the committed `.forgectl.yaml`, and `scripts/ci-gates.sh fast` runs it with its self-test (`forgectl-resume-no-config-key-before-installed-build`). On a host with no forgectl it prints "not run" and passes, so the CI image does not enforce it. Evidence, with `forgectl 0.21.0 (bff23ee2)` on `PATH`:

```
$ bash scripts/check-forgectl-config-known.sh --selftest
forgectl config keys selftest: ok
$ bash scripts/check-forgectl-config-known.sh
forgectl config keys: ok (.../.forgectl.yaml)
```

The self-test adds `ci.bogus_key_zzz` to a copy and requires a failure that names `ci.bogus_key_zzz`. Defeat run: with the `rc` test replaced by `false`, the self-test printed "selftest: an unknown ci key passed" and exited 1.

Condition 3 rechecked by `workctl-resume-login-failure-halts-loop` (merged 14 November 2026). `run_continuous` now asks `vendor_login_refusal` (`ctl/workctl/src/continuous.rs`) at the top of every cycle and again before each claim. A missing or expired login stops the run with `=== stopped: vendor login ===`, the login's own message (`claude login has expired. Run `claude` on the host, sign in with /login, then retry.`) and the fix, exit `EXIT_REFUSED`, and parks and claims nothing. Command: `cargo test --offline -p workctl an_expired_login_stops_the_run_and_parks_no_feature`. Output: `test tests::an_expired_login_stops_the_run_and_parks_no_feature ... ok`, `1 passed; 0 failed`. Defeat run: with the check made to return no refusal, the same test fails and shows the old behaviour, `NoProgress` twice, then `NeedsOperator` and `Parked { reason: Spin }`. Quota is unchanged: it still pauses dispatch with `VendorExhausted` and parks nothing. A login held by a credential manager is not checked up front, because it is fetched into a confined run, and keeps its old refusal. The installed build (`workctl 0.21.0 (bff23ee2)`) does not have this until the owner cuts a ctl release, so the condition is met in source and not yet in the build on `PATH`.

Condition 4 rechecked by `workctl-resume-coded-feature-without-green-ci-runs-ci` (merged 14 November 2026). `dispatch_one_unit_at` (`ctl/workctl/src/continuous.rs`) now asks `round_outcome::ci_owed` before the claim and the round. A feature with a branch head, not a draft, whose CI is not green and has never run on that head (or whose run was lost) goes straight to sync and CI with no agent round, whatever the last reply said. It needs no vendor login and is not held by an exhausted vendor. A head CI already failed on still goes to the agent with the failing-test digest, so the 23 October rerun of a red head does not return. Command: `cargo test --offline -p workctl -- an_agent_replying_done_with_no_commit_on_a_head_without_green_ci_still_gets_ci a_coded_head_with_no_ci_on_it_is_owed_ci a_green_failed_draft_or_uncoded_head_is_not_owed_ci`. Output: `3 passed; 0 failed`. Defeat run: with `ci_owed` made to return false, the dispatch test fails with `sync-all must run for CI: NoProgress("the agent round did not complete cleanly")` and the owed-CI test fails. The installed build (`workctl 0.21.0 (bff23ee2)`) does not have this until the owner cuts a ctl release, so the condition is met in source and not yet in the build on `PATH`.

### Condition 6 recheck by the status feature, 14 November 2026

Condition 6 is met in the source, and not yet in the installed build. `workctl status` now lists each CI run in flight with its feature and age, read from the plan store (`ci_run_started_at` stamped and `ci_run_pid` still alive, `Feature::ci_run_active`). It says "cannot say" when the plan is unreadable (`ctl/workctl/src/status.rs`, the `ci_runs` field and the `ci-runs` source). No flowd protocol change was needed, so no wire version decision is open. The installed `workctl 0.21.0 (bff23ee2)` lacks this until the owner cuts a ctl release. Evidence from a workspace build of this change (`workctl 0.21.0 (b65abf80-dirty)`), run read-only against the real plan:

```
$ target/cli/debug/workctl status
Sources:
  ci-runs          ok — 0 in flight, read from the plan store
In CI: nothing
```

The test is `status_lists_each_ci_run_in_flight_with_its_feature_and_age` in `ctl/workctl/src/tests/status.rs`. A live run shows with its feature, id and age, a dead run does not, and an unreadable plan prints "In CI: cannot say". Defeat run: with the `ci_run_active` filter forced to false the test failed ("left: 0, right: 1"), and it passed again after the revert (`workctl-resume-status-reports-ci-in-flight`).

### Condition 5 recheck, 14 November 2026

Condition 5 is met in the source, and not yet in the installed build (it needs the next ctl release). A feature is host-run when its `test_surfaces` holds `host-run` (`forgectl set-test-surfaces <id> host-run`). `queue::build` (`ctl/workctl/src/queue.rs`, `is_host_run`) leaves it out of the dev queue with a reason that names host-run, so `workctl run` never dispatches it to the sandboxed agent, and `workctl queue` prints "LEFT OUT <id>: host-run: ...". The test is `a_host_run_feature_is_not_dispatched_to_the_sandbox_and_the_queue_says_why` in `ctl/workctl/src/tests/continuous.rs`.

```
$ cd ctl && cargo test --offline -p workctl host_run
test tests::a_host_run_feature_is_not_dispatched_to_the_sandbox_and_the_queue_says_why ... ok
test result: ok. 1 passed; 0 failed
```

Defeat run: with the host-run check forced off (`if false && ...`) the test failed at `ctl/workctl/src/tests/continuous.rs:708` (the host-run feature was picked), and it passed again after the revert.
