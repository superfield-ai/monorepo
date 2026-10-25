# 2. Measurements, bottlenecks, and uncertainty

[Contents](README.md) · [Previous](01-proposal.md) · [Next](03-planning-and-chunks.md)

The tables preserve the CI study of 24 October 2026, recorded at branch commit `e94c3061`. This synthesis did not re-run that study. Later fixes and coverage additions mean these numbers describe the observed window, not a forecast or a current performance baseline. [Chapter 9](09-tooling-and-plan.md) records the subsequently checked plan state.

## Method

Every `forgectl run-ci` writes one JSON-lines file to `~/.local/state/forgectl/monorepo/logs/ci/<year>/<month>/<day>/<run id>.jsonl`. The file holds a `run_start` record, `gate_start` and `gate_end` records per step, a `rustc_cache` record, a `run_end` record, a `ci_cost` record, and the stdout lines. [The measurement appendix](appendix-measurement-method.md) holds the scripts. The measurement pass ran them over the UTC day of 24 October 2026 (134 files) and over each earlier day from 18 to 23 October for the trend.

Since `ci-loop-measures-queue-wait-cpu-and-token-cost` the log carries four more facts. `run_start` has `enqueued_at`, the first time the run was submitted, so queue wait is `run_start.ts` minus `enqueued_at`. `run_end` and `ci_cost` have `cpu_time_usec`, the container's `cpu.stat` reading, which is `null` when it could not be read and never `0`. workctl writes `<plan store>.measures/<feature>.jsonl` with one `round` record per agent round (cost and tokens as the vendor reported them, `null` when it reported none), a `work_start` record, and a `first_commit` record. `forgectl show-feature` prints all of them. Every run logged before that change has an unknown queue wait and an unknown cpu time, and the study of 24 October 2026 below is unchanged by it.

Three further scripts use git. `scope_what_if.py` asks what the selector would do with each merged feature's diff. `stale_cause.py` asks whether the run after a green one was on a merge commit. `disjoint.py` asks whether the trunk delta touched anything the feature touched.

## The headline trace

| Measure                                                   | Value                      | Source                                 |
| --------------------------------------------------------- | -------------------------- | -------------------------------------- |
| Runs                                                      | 134                        | `measure_ci.py`                        |
| Features with at least one run                            | 45 (44 merged, 1 open)     | `measure_ci.py`                        |
| Runs per feature                                          | 2.98                       | `measure_ci.py`                        |
| Green / red / no `run_end`                                | 98 / 33 / 3                | `measure_ci.py`                        |
| CI hours                                                  | 35.1                       | `measure_ci.py`                        |
| CI hours on red or unfinished runs                        | 5.1                        | `measure_ci.py`                        |
| CI hours of the final green run of each feature           | 11.5 (43 runs)             | `measure_ci.py`                        |
| CI hours of every other run (rework)                      | 23.7 (68 percent)          | `measure_ci.py`                        |
| Green runs followed by another run of the same feature    | 55 runs, 18.6 hours        | `measure_ci.py`                        |
| Of those, followed by a trunk catch-up merge              | 50 runs, 17.8 hours        | `stale_cause.py`                       |
| Runs on a sha an earlier run had already tested           | 14 runs, 3.4 hours         | `stale_cause.py`, measurement appendix |
| Runs that printed a package selection                     | 115                        | `measure_ci.py`                        |
| Of those, scoped                                          | 0                          | `measure_ci.py`                        |
| Median green full run                                     | 1,400 s (23 min), n=69     | `measure_ci.py`                        |
| Median green `ctl` lane run                               | 334 s (5.6 min), n=23      | `measure_ci.py`                        |
| Median green `docs` / `blueprint` run                     | 108 s (n=2) / 99 s (n=4)   | `measure_ci.py`                        |
| `cargo test` median and p90 (runs that reached it)        | 1,103 s and 1,624 s, n=93  | `measure_ci.py`                        |
| Share of all CI hours spent in `cargo test`               | 73 percent (25.6 of 35.1)  | `measure_ci.py`                        |
| Rustc cache hit rate                                      | 97.1 percent over 125 runs | `measure_ci.py`                        |
| Median peak memory as a share of the 8 GB limit           | 0.91 (max 1.07), n=104     | `measure_ci.py`                        |
| Lane hours used / lane hours available in the 17.8 h span | 35.1 / 53.4 (66 percent)   | `measure_ci.py`                        |
| Share of time with 0 / 1 / 2 / 3 runs in flight           | 9 / 22 / 30 / 39 percent   | `measure_ci.py`                        |
| Merges per hour (44 in 17.8 h)                            | 2.5                        | `measure_ci.py`, git                   |

The coordinator's own count was 133 runs, 44 features, 37 red or unfinished, and 34.5 hours. The small gaps come from the window. The study used the UTC calendar day and counted the one open feature.

The historical trend shows substantial variation in runs per feature.

| Day (UTC)  | Runs | Features | Runs per feature | CI hours | Hours on red or unfinished |
| ---------- | ---- | -------- | ---------------- | -------- | -------------------------- |
| 19 October | 100  | 40       | 2.5              | 14.9     | 5.1                        |
| 20 October | 74   | 54       | 1.4              | 13.4     | 2.4                        |
| 21 October | 133  | 21       | 6.3              | 11.0     | 1.5                        |
| 22 October | 59   | 13       | 4.5              | 6.6      | 2.9                        |
| 23 October | 28   | 9        | 3.1              | 4.2      | 2.6                        |
| 24 October | 134  | 45       | 3.0              | 35.1     | 5.1                        |

21 October shows the docs reruns: 81 of 133 runs used the cheap `docs` profile. The 18 October row is left out. It holds 124 runs of four features that failed within seconds, and it distorts the average.

## Time per feature

The table shows the largest features of the day. "Span" is the time from the first run start to the last run end. "First commit to merge" comes from git.

| Feature                                       | Runs | Red | CI h | Span h | First commit to merge, h | CI share of that |
| --------------------------------------------- | ---- | --- | ---- | ------ | ------------------------ | ---------------- |
| `ci-selection-verified-and-shown-by-forgectl` | 10   | 4   | 3.8  | 5.0    | 5.1                      | 75 percent       |
| `ci-lane-memory-peak-near-limit`              | 8    | 2   | 3.0  | 3.9    | 3.9                      | 78 percent       |
| `export-live-ci-run`                          | 7    | 2   | 2.3  | 2.6    | 3.0                      | 77 percent       |
| `flaky-ci-tests-addrinuse-and-store-lock`     | 5    | 0   | 2.2  | 2.3    | 2.5                      | 88 percent       |
| `ctl-lane-coverage`                           | 4    | 1   | 2.1  | 2.2    | 2.6                      | 81 percent       |
| `ctl-docker-image-retention`                  | 7    | 2   | 2.0  | 2.0    | 2.0                      | 97 percent       |
| `ci-merge-runs-select-by-package-graph`       | 4    | 0   | 1.7  | 2.2    | 2.2                      | 79 percent       |
| `wham-text-style-layout`                      | 3    | 0   | 1.6  | 1.8    | 2.3                      | 71 percent       |
| `nexum-architecture-and-test-harness`         | 3    | 1   | 1.4  | 1.4    | not comparable           | not comparable   |

Two things need care. First, the "first commit to merge" figure starts at the agent's first commit. It leaves out the agent's work before that commit. So it is the tail of the feature. CI is 70 to 97 percent of that tail. Second, the CI share is run time. It leaves out queue time. The log has no enqueue record.

## Time inside a run

The `gate_end` records give the cost of each step.

| Step                         | Runs | Median s | p90 s | Total hours |
| ---------------------------- | ---- | -------- | ----- | ----------- |
| `cargo test`                 | 93   | 1,103    | 1,624 | 25.57       |
| `clippy`                     | 100  | 44       | 85    | 1.39        |
| `blueprint gates`            | 104  | 33       | 48    | 0.88        |
| `document format`            | 105  | 23       | 37    | 0.76        |
| `git round trip`             | 58   | 11       | 23    | 0.33        |
| `document conformance`       | 105  | 8        | 16    | 0.32        |
| `rustfmt`                    | 100  | 4        | 6     | 0.13        |
| `wham cdp-runner unit tests` | 58   | 8        | 11    | 0.12        |
| `superfield smoke`           | 58   | 5        | 16    | 0.10        |
| `fastenv manifest gate`      | 99   | 3        | 6     | 0.10        |
| `melt check`                 | 104  | 3        | 5     | 0.10        |

Interpretation of the historical trace:

- `cargo test` is 79 percent of a full green run (1,103 of 1,400 seconds). Compile time inside it is small: the per-binary test times sum to a median of 1,064 s (n=69). The tests themselves are the cost.
- Cargo runs test binaries one after another. One binary, `ui-core`'s `table_queue`, took a median 313 s in the 12 runs that show it in the log's "longest first" list. `stage3_acceptance` took 73 s, `forge_agent` 61 s, `onboarding_acceptance` 56 s. The list shows only the top few binaries, so the long tail is not measured here.
- The file checks that `fast` also runs add up to about 120 seconds per run (document format 21 s, clippy 37 s, `blueprint gates` 40 s, `document conformance` 8 s, the rest 15 s in the 160510Z run). With 2.98 runs per feature, that is about 4.5 CI hours on the measured day of repeated static checking. It is 13 percent of lane time. The agent also runs `fast` itself, at 2.5 to 4 minutes (the coordinator's figure, which I did not re-measure).
- `blueprint gates` costs 33 to 55 seconds a run and ran 125 times. It checks Blueprint rule files. Almost no feature changes them.
- The rustc cache works. 76,898 hits and 2,270 misses. Image builds and queue waits happen before `run_start` and do not appear in the log. The median gap from `run_start` to the first `gate_start` is 1 second.
- `ci_cost` has a `cpu_time_usec` field. It was empty in all 131 records. We do not know whether the 4-cpu container is CPU-bound or waits on timers, ports, and docker. That decides whether parallel test execution can help. Record it before reconsidering execution parallelism; the existing nextest experiment was negative.

## Lane occupancy and queue time

The lane is configured for 3 runs at once. Over the 17.8 hours between the first start and the last end:

| Runs in flight | Hours | Share |
| -------------- | ----- | ----- |
| 0              | 1.7   | 9.3   |
| 1              | 3.9   | 22.1  |
| 2              | 5.4   | 30.1  |
| 3              | 6.8   | 38.5  |

The lane was full 39 percent of the time and used 66 percent of its hours. Queueing therefore happened in bursts, not all day. The tool results of this session's transcripts hold 30 "capacity busy" events on 24 October. That count is partial, since background loops printed to their own files.

Queue time itself is not measured. The log has no enqueue time. The gap from a commit's time to the next run start is 33 s at the median and 692 s at the p90 (n=133). That gap is small because the coordinator held agents back before they committed or synced. The hold-and-queue scheme hides waiting from the log. It does not remove it.

## What the measurement does not show

- **Agent time before the first commit.** Not logged. The coordinator reports 40 to 130 tool calls in hours of wall time. I did not verify that.
- **Queue time and image build time.** Both come before `run_start`.
- **Token cost.** No data. The Claude Code JSON output has a cost field. `workctl` does not record it per feature.
- **Why a run was rerun.** The log shows that a green run was followed by a run on a merge commit. It does not say whether the merge was needed. Some of the 50 were real conflicts or real new code from trunk. I treat 17.8 hours as an upper bound on avoidable stale-green cost.
- **Red-run causes.** I read failing test names and step names. A human has not triaged them.

## Why integration creates rework

**Stale greens.** The rule "a CI run counts only if its base is current trunk at merge time" (the engineering strategy, section 4) is correct. A run on an old base proves nothing about the merge. The cost comes from combining that rule with a serial merge and long runs. Model, with the assumption that merges arrive at random: if trunk moves at rate L per hour and a run lasts T hours, the chance that a run is stale is 1 - e^(-L x T). With L = 2.5 (measured) and T = 0.26 hours (the measured 15.5-minute mean), that is 0.47. With T = 0.39 hours (a full run), it is 0.62. The narrow checked reuse rule `ci-green-survives-docs-only-trunk-merge` removes the full rerun when trunk's delta matches the docs profile; a docs run is still required. That was true for 1 of the 50 cases.

The measurement pass tested one cheap alternative. `disjoint.py` asks whether the trunk delta touched a different product from the feature. In 40 of the 50 cases `ci/`, `scripts/`, the lockfile, or `tests/` were in the feature's diff, the trunk delta, or both. Only 1 case was cleanly disjoint, and 8 touched the same product. So carrying a green across a disjoint trunk merge would not have helped on this day. A merge queue that tests the real combination does not depend on such a proof.

**Reds.** 36 runs were red or unfinished. Reading the failing step and test names:

| Cause                                                                                                                 | Runs | Lane hours | Note                                             |
| --------------------------------------------------------------------------------------------------------------------- | ---- | ---------- | ------------------------------------------------ |
| Matched to a plan flake (retarget ETXTBSY, AddrInUse, store lock, CDP timeout, collector prune race, workctl backoff) | 6    | 1.5        | named in the plan                                |
| Harness: stdout EAGAIN (`awk` and `write-test-report.py`)                                                             | 3    | 0.1        | fixed by `ci-gate-stdout-eagain-kills-full-runs` |
| ctl 0.14.0 report path: `blueprint gates` failed with the report file missing                                         | 4    | 0.2        | window 13:05 to 13:49 UTC for the workaround     |
| Cheap file-gate failures (`test build edges`, `integration test packages`, prettier, rule check)                      | 4    | 0.2        | an agent `fast` run should catch these           |
| No `run_end` (lost or cancelled)                                                                                      | 3    | 0.0        | recorded as unknown                              |
| Everything else: the feature's own tests, or causes I could not match                                                 | 16   | 3.1        | needs human triage                               |

The "everything else" row includes `real_docker_sleep_container_is_stopped_and_removed_without_flowd`, which failed two runs for two different features (1,668 s and 1,396 s). It may be a flake or an infrastructure fault. The measurement pass did not identify a plan feature for it; this is a historical classification gap, not a fresh live-plan finding.

A red run costs more than its minutes. Each starts another cycle of a full run, and a rerun is exposed to the same stale risk again.

## What the evidence supports

The largest opportunity is to validate the intended composition without repeatedly sending workers back through catch-up and sync. The configured rustc cache already had a high hit rate, so replacing the compiler cache is unlikely to remove the dominant execution cost. File-check reuse and smaller test selections require correct input modeling; counting them as waste before that modeling would overstate the savings.

The historical full-run fallback has since been repaired. The current plan also records a negative nextest experiment and added browser coverage. Re-measure at current trunk with equivalent required checks before changing runner concurrency or predicting a merge-latency target. Future scoped-run duration and agent-count targets require measured service demand rather than assumed speedups.

---

[Contents](README.md) · [Previous](01-proposal.md) · [Next](03-planning-and-chunks.md)
