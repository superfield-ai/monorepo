# The Superfield agentic development paradigm: a report on speed, breakage, and assurance

Status: proposal, written 24 October 2026 for the owner. Feature: `superfield-agentic-development-paradigm-report`.

**Nothing in this report is a decision.** A proposal becomes a decision only when the owner records it in [docs/engineering-strategy.md](../engineering-strategy.md). Section 11 lists the exact edits that would record each proposal. This report makes none of them.

## 1. Summary

The loop is slow because it waits for CI, and most of that CI is rework. The agents are not the bottleneck. This section gives the five findings that matter and the recommendation.

**Finding 1. Two thirds of CI time is rework.** On 24 October 2026 the lane ran 134 CI runs for 45 features. That is 2.98 runs per feature. The runs used 35.1 lane hours. The one final green run of each feature used 11.5 hours. The other 23.7 hours (68 percent) were runs that did not end in a merge.

**Finding 2. The largest cause is a green run going stale.** 55 green runs were followed by another run of the same feature. 50 of them (17.8 lane hours, 51 percent of all CI time) were followed by a catch-up merge of trunk. The rule is that a run counts only if its base is current trunk at merge time. Merges are serial. A full run takes 23 minutes. Trunk moved 2.5 times an hour. So a run was more likely than not to be stale before it ended.

**Finding 3. Scoped CI has not engaged, and it will help less than hoped.** None of 115 runs that printed a package selection was scoped. 27 failed to find trunk inside flowd's private clone. 81 ran the older gate script, which printed the pre-selector message. A fix is in CI. Even with the fix, 18 of the 44 features merged that day touched `ci/`, `scripts/`, `.forgectl.yaml`, or the lockfile, so the selector must run every package. Only 8 of 44 could run a scoped set.

**Finding 4. Flakes and harness defects each cost a whole run.** 36 runs (27 percent) ended red or unfinished. At least 13 of them trace to a named flake, the stdout EAGAIN defect, or the 0.14.0 report-path defect. Red runs cost 5.1 lane hours. They cost more in delay, because each one starts a fresh 23-minute cycle.

**Finding 5. The loop has no queue, no independent review, and no running assurance lane.** The coordinator is the merge queue. Review verdicts come from the same agent that wrote the code, or are derived from CI facts. The `nightly-full` backstop is configured and has never run. The 0.14.0 release went onto `PATH` with no canary run and broke the lane for 44 minutes (93 minutes until the root cause landed).

**Recommendation.** Build two lanes.

- A **fast lane** merges a feature in under 20 minutes of wall time after the agent says done. It tests a speculative merge of the feature on top of trunk and the queue ahead of it. It runs only the packages the change reaches. It runs the file checks once. It retries and mutes known flakes. An independent reviewer agent runs in parallel with CI.
- An **assurance lane** runs the full suite on trunk after merge and every night. On red it bisects, reverts or files a feature, and pauses the queue if the culprit stays unknown.

The model in section 6 predicts that runs per feature fall from 2.98 to about 1.2, and that merge latency falls from about 45 minutes to about 20 (16 minutes of runs plus 3 of queue wait). These are modelled numbers. The inputs are marked as measured or assumed. The first steps need little ctl work (section 10, week one). The merge queue is the large item.

In one sentence: stop re-running whole suites on stale branches, test the real merge once in a queue, and move full-suite assurance to trunk.

## 2. How time is spent today

### 2.1 Method

Every `forgectl run-ci` writes one JSON-lines file to `~/.local/state/forgectl/monorepo/logs/ci/<year>/<month>/<day>/<run id>.jsonl`. The file holds a `run_start` record, `gate_start` and `gate_end` records per step, a `rustc_cache` record, a `run_end` record, a `ci_cost` record, and the stdout lines. Appendix A holds the scripts. I ran them over the UTC day of 24 October 2026 (134 files) and over each earlier day from 18 to 23 October for the trend.

Three further scripts use git. `scope_what_if.py` asks what the selector would do with each merged feature's diff. `stale_cause.py` asks whether the run after a green one was on a merge commit. `disjoint.py` asks whether the trunk delta touched anything the feature touched.

### 2.2 The headline trace

| Measure                                                   | Value                      | Source                |
| --------------------------------------------------------- | -------------------------- | --------------------- |
| Runs                                                      | 134                        | `measure_ci.py`       |
| Features with at least one run                            | 45 (44 merged, 1 open)     | `measure_ci.py`       |
| Runs per feature                                          | 2.98                       | `measure_ci.py`       |
| Green / red / no `run_end`                                | 98 / 33 / 3                | `measure_ci.py`       |
| CI hours                                                  | 35.1                       | `measure_ci.py`       |
| CI hours on red or unfinished runs                        | 5.1                        | `measure_ci.py`       |
| CI hours of the final green run of each feature           | 11.5 (43 runs)             | `measure_ci.py`       |
| CI hours of every other run (rework)                      | 23.7 (68 percent)          | `measure_ci.py`       |
| Green runs followed by another run of the same feature    | 55 runs, 18.6 hours        | `measure_ci.py`       |
| Of those, followed by a trunk catch-up merge              | 50 runs, 17.8 hours        | `stale_cause.py`      |
| Runs on a sha an earlier run had already tested           | 14 runs, 3.4 hours         | `stale_cause.py`, A.3 |
| Runs that printed a package selection                     | 115                        | `measure_ci.py`       |
| Of those, scoped                                          | 0                          | `measure_ci.py`       |
| Median green full run                                     | 1,400 s (23 min), n=69     | `measure_ci.py`       |
| Median green `ctl` lane run                               | 334 s (5.6 min), n=23      | `measure_ci.py`       |
| Median green `docs` / `blueprint` run                     | 108 s (n=2) / 99 s (n=4)   | `measure_ci.py`       |
| `cargo test` median and p90 (runs that reached it)        | 1,103 s and 1,624 s, n=93  | `measure_ci.py`       |
| Share of all CI hours spent in `cargo test`               | 73 percent (25.6 of 35.1)  | `measure_ci.py`       |
| Rustc cache hit rate                                      | 97.1 percent over 125 runs | `measure_ci.py`       |
| Median peak memory as a share of the 8 GB limit           | 0.91 (max 1.07), n=104     | `measure_ci.py`       |
| Lane hours used / lane hours available in the 17.8 h span | 35.1 / 53.4 (66 percent)   | `measure_ci.py`       |
| Share of time with 0 / 1 / 2 / 3 runs in flight           | 9 / 22 / 30 / 39 percent   | `measure_ci.py`       |
| Merges per hour (44 in 17.8 h)                            | 2.5                        | `measure_ci.py`, git  |

The coordinator's own count was 133 runs, 44 features, 37 red or unfinished, and 34.5 hours. The small gaps come from the window. I used the UTC calendar day, and I count the one open feature.

The trend over the week shows the loop is not stable.

| Day (UTC)  | Runs | Features | Runs per feature | CI hours | Hours on red or unfinished |
| ---------- | ---- | -------- | ---------------- | -------- | -------------------------- |
| 19 October | 100  | 40       | 2.5              | 14.9     | 5.1                        |
| 20 October | 74   | 54       | 1.4              | 13.4     | 2.4                        |
| 21 October | 133  | 21       | 6.3              | 11.0     | 1.5                        |
| 22 October | 59   | 13       | 4.5              | 6.6      | 2.9                        |
| 23 October | 28   | 9        | 3.1              | 4.2      | 2.6                        |
| 24 October | 134  | 45       | 3.0              | 35.1     | 5.1                        |

21 October shows the docs reruns: 81 of 133 runs used the cheap `docs` profile. The 18 October row is left out. It holds 124 runs of four features that failed within seconds, and it distorts the average.

### 2.3 Time per feature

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

### 2.4 Time inside a run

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

What this says:

- `cargo test` is 79 percent of a full green run (1,103 of 1,400 seconds). Compile time inside it is small: the per-binary test times sum to a median of 1,064 s (n=69). The tests themselves are the cost.
- Cargo runs test binaries one after another. One binary, `ui-core`'s `table_queue`, took a median 313 s in the 12 runs that show it in the log's "longest first" list. `stage3_acceptance` took 73 s, `forge_agent` 61 s, `onboarding_acceptance` 56 s. The list shows only the top few binaries, so the long tail is not measured here.
- The file checks that `fast` also runs add up to about 120 seconds per run (document format 21 s, clippy 37 s, `blueprint gates` 40 s, `document conformance` 8 s, the rest 15 s in the 160510Z run). With 2.98 runs per feature, that is about 4.5 CI hours a day of repeated static checking. It is 13 percent of lane time. The agent also runs `fast` itself, at 2.5 to 4 minutes (the coordinator's figure, which I did not re-measure).
- `blueprint gates` costs 33 to 55 seconds a run and ran 125 times. It checks Blueprint rule files. Almost no feature changes them.
- The rustc cache works. 76,898 hits and 2,270 misses. Image builds and queue waits happen before `run_start` and do not appear in the log. The median gap from `run_start` to the first `gate_start` is 1 second.
- `ci_cost` has a `cpu_time_usec` field. It was empty in all 131 records. We do not know whether the 4-cpu container is CPU-bound or waits on timers, ports, and docker. That decides whether parallel test execution can help. It is the first thing to measure (improvement 10, section 8).

### 2.5 Lane occupancy and queue time

The lane is configured for 3 runs at once. Over the 17.8 hours between the first start and the last end:

| Runs in flight | Hours | Share |
| -------------- | ----- | ----- |
| 0              | 1.7   | 9.3   |
| 1              | 3.9   | 22.1  |
| 2              | 5.4   | 30.1  |
| 3              | 6.8   | 38.5  |

The lane was full 39 percent of the time and used 66 percent of its hours. Queueing therefore happened in bursts, not all day. The tool results of this session's transcripts hold 30 "capacity busy" events on 24 October. That count is partial, since background loops printed to their own files.

Queue time itself is not measured. The log has no enqueue time. The gap from a commit's time to the next run start is 33 s at the median and 692 s at the p90 (n=133). That gap is small because the coordinator held agents back before they committed or synced. The hold-and-queue scheme hides waiting from the log. It does not remove it.

### 2.6 What the measurement does not show

- **Agent time before the first commit.** Not logged. The coordinator reports 40 to 130 tool calls in hours of wall time. I did not verify that.
- **Queue time and image build time.** Both come before `run_start`.
- **Token cost.** No data. The Claude Code JSON output has a cost field. `workctl` does not record it per feature.
- **Why a run was rerun.** The log shows that a green run was followed by a run on a merge commit. It does not say whether the merge was needed. Some of the 50 were real conflicts or real new code from trunk. I treat 17.8 hours as an upper bound on avoidable stale-green cost.
- **Red-run causes.** I read failing test names and step names. A human has not triaged them.

## 3. Every slowdown

The costs below are in lane hours on the measured day unless marked. Lane hours are not wall hours for a person. A rerun costs the feature its whole run time again, which is why the delay is larger than the lane cost. "Owner" names the component that should fix it.

### 3.1 Summary table

| Id  | Slowdown                                              | Evidence                             | Cost, lane hours on 24 October     | Owner                                |
| --- | ----------------------------------------------------- | ------------------------------------ | ---------------------------------- | ------------------------------------ |
| S1  | Green runs voided by trunk catch-up merges            | 50 runs                              | 17.8                               | forgectl (merge queue)               |
| S2  | Full run where a scoped run would do                  | 0 of 115 scoped                      | about 6 (assumed, see 3.2)         | scripts and ci selectors, forgectl   |
| S3  | Forced-full rule for `ci/`, `scripts/` changes        | 18 of 44 features                    | not separable from S2              | `ci/select-packages.sh`, owner rule  |
| S4  | Flaky tests                                           | 6 runs matched to plan features      | 1.5, plus delay                    | flake registry (forgectl), test code |
| S5  | Harness defects                                       | EAGAIN 3 runs, report path 4 runs    | 0.3, plus about 44 min lane outage | flowd, ci scripts, release process   |
| S6  | Cheap-gate failures found only in the lane            | 4 runs at 0.5 to 2.5 minutes         | 0.2, plus a full requeue each      | workctl flow, agent prompt           |
| S7  | `fast` repeated in every run                          | about 120 s in 134 runs              | 4.5                                | scripts, forgectl                    |
| S8  | Serial `cargo test` over many binaries                | 1,103 s median                       | not measured                       | scripts, ci image                    |
| S9  | Lane width 3 with 4 agents                            | 39 percent of time at 3 in flight    | queue time not measured            | owner, workctl                       |
| S10 | Serial merge through the main checkout                | 44 merges, one at a time             | not measured                       | forgectl                             |
| S11 | No independent review                                 | 0 independent verdicts               | quality, not time                  | workctl flow, forgectl               |
| S12 | Agents idle between steps                             | coordinator notes                    | not measured                       | workctl                              |
| S13 | Retry rounds that learn nothing                       | `develop-feature` binds no CI output | not measured                       | flow YAML                            |
| S14 | Plan hygiene: duplicates, resets, owner-decision rank | coordinator notes                    | not measured                       | plan, coordinator                    |
| S15 | Assurance lane absent                                 | `nightly-full` never ran             | risk, not time                     | flowd, forgectl                      |

### 3.2 CI cost per run

**S2 and S3: full runs.** `scripts/ci-gates.sh ci` tests every package unless the selector narrows it. The selector reads `main`. Inside flowd's private clone (live since ctl 0.14.0) there is no local `main`. `merge-base HEAD main` fails and the script prints "full run: no trunk ref (main) to compare with". 27 of 115 runs show that line. 81 more show the message of the older gate script, from before the selector merged. 4 show "trunk's selector failed", which is the older selector rejecting the `--nodes` flag. 2 are forced by a change under `ci/`. The fix is `ci-selection-finds-trunk-in-private-clone`, in CI as this report was written.

The fix will not carry the whole gain. `scope_what_if.py` classifies the 44 features merged on 24 October by their diffs:

| What the diff touches                                           | Features | Gate they would get                        |
| --------------------------------------------------------------- | -------- | ------------------------------------------ |
| `ci/`, `scripts/`, `.forgectl.yaml`, `Cargo.lock`, `Cargo.toml` | 18       | forced full run (23 min)                   |
| only `ctl/**`                                                   | 12       | `ctl` lane (5.6 min)                       |
| only `blueprint/**`                                             | 4        | `blueprint` lane (1.6 min)                 |
| only documents                                                  | 2        | `docs` lane (1.8 min)                      |
| other: one or more products                                     | 8        | package-scoped run (time not yet measured) |

18 forced-full features is a feature of that day. Much of the work was on the CI tooling itself. A steady stream of product features would force fewer full runs. I have not measured a normal day. The rule in `ci/select-packages.sh` that any change under `ci/` or `scripts/` selects every package is deliberate ("belt and braces"). Two examples: `wham-font-registry` and `wham-shape-primitives` each changed `Cargo.lock` in addition to wham files, so each ran every package. A lockfile change can alter any crate's dependencies, so that rule is sound. A narrower rule would need the selector to read which packages the lockfile diff touches.

Assumed gain: if the 8 scoped features run 8 minutes instead of 23, and each runs 3 times, the saving is 8 x 3 x 15 minutes = 6 lane hours. This is an assumption. The 8 minutes is a guess based on the `ctl` lane (5.6 minutes for 26 packages).

**S7: repeated static checks.** The `ci` mode runs everything `fast` runs, then tests. A feature pays for it at least twice: once in the agent's `fast`, once per CI run. The cost is small per run. It adds up because a feature has about three runs.

**S8: serial test binaries.** `scripts/ci-gates.sh` calls `cargo test -p a -p b ...` for the non-ctl packages. It then calls `cargo test` again for the ctl packages, after the first finishes. Cargo runs the test binaries one after another. The container has 4 cpus. Whether a different runner would be faster is unknown (section 2.4). The research found one source that sees about 40 percent from nextest in CI, and another that sees 30 to 40 seconds saved when compile dominates (section 5). Here compile does not dominate.

### 3.3 Rework runs

**S1: stale greens.** The rule "a CI run counts only if its base is current trunk at merge time" (docs/engineering-strategy.md, section 4) is correct. A run on an old base proves nothing about the merge. The cost comes from combining that rule with a serial merge and long runs. Model, with the assumption that merges arrive at random: if trunk moves at rate L per hour and a run lasts T hours, the chance that a run is stale is 1 - e^(-L x T). With L = 2.5 (measured) and T = 0.26 hours (the measured 15.5-minute mean), that is 0.47. With T = 0.39 hours (a full run), it is 0.62. The rule `ci-green-survives-docs-only-trunk-merge` removes the rerun only when trunk's delta is documents. That was true for 1 of the 50 cases.

I tested one cheap alternative. `disjoint.py` asks whether the trunk delta touched a different product from the feature. In 40 of the 50 cases `ci/`, `scripts/`, the lockfile, or `tests/` were in the feature's diff, the trunk delta, or both. Only 1 case was cleanly disjoint, and 8 touched the same product. So carrying a green across a disjoint trunk merge would not have helped on this day. A merge queue that tests the real combination does not depend on such a proof.

**Reds.** 36 runs were red or unfinished. Reading the failing step and test names:

| Cause                                                                                                                 | Runs | Lane hours | Note                                             |
| --------------------------------------------------------------------------------------------------------------------- | ---- | ---------- | ------------------------------------------------ |
| Matched to a plan flake (retarget ETXTBSY, AddrInUse, store lock, CDP timeout, collector prune race, workctl backoff) | 6    | 1.5        | named in the plan                                |
| Harness: stdout EAGAIN (`awk` and `write-test-report.py`)                                                             | 3    | 0.1        | fixed by `ci-gate-stdout-eagain-kills-full-runs` |
| ctl 0.14.0 report path: `blueprint gates` failed with the report file missing                                         | 4    | 0.2        | window 13:05 to 13:49 UTC for the workaround     |
| Cheap file-gate failures (`test build edges`, `integration test packages`, prettier, rule check)                      | 4    | 0.2        | an agent `fast` run should catch these           |
| No `run_end` (lost or cancelled)                                                                                      | 3    | 0.0        | recorded as unknown                              |
| Everything else: the feature's own tests, or causes I could not match                                                 | 16   | 3.1        | needs human triage                               |

The "everything else" row includes `real_docker_sleep_container_is_stopped_and_removed_without_flowd`, which failed two runs for two different features (1,668 s and 1,396 s). It may be a flake or an infrastructure fault. No plan feature names it. That is a gap.

A red run costs more than its minutes. Each starts another cycle of a full run, and a rerun is exposed to the same stale risk again.

### 3.4 Flakes

The coordinator found at least eight distinct flaky tests in the week: melt retarget ETXTBSY, platform `stage3_acceptance` AddrInUse, contextctl store lock, melt-ui CDP timeout, flowd-watchdog docker timing, the melt-telemetry collector prune race, workctl `a_transient_forge_failure_backs_off_and_then_succeeds`, and an "integration test packages" not-run-list failure. The last one is a defect in a gate, not a flaky test. 14 runs on 24 October were on a sha an earlier run had tested already (3.4 lane hours). Those are reruns with no code change: flake, infrastructure, or a lost run.

The current process files one plan feature per flake and fixes it. That works. It does not scale, because each flake still costs a whole run before anyone knows. The test that failed in 160510Z (`a_transient_forge_failure_backs_off_and_then_succeeds`) had passed on the same head twice before. A retry of that one test would have saved a 29-minute run. Nothing in forgectl does that today.

### 3.5 Queueing and concurrency

The lane runs 3 jobs (`ci.max_concurrent: 3`). The host has 16 cpus and 62 GB, and each run takes 4 cpus and 8 GB. Four agents plus the coordinator mean one is always waiting. Waiting agents hold their place by polling ("capacity busy" retries, `sleep 30` loops). A poll loop that dies silently leaves a feature stuck. The coordinator reports dozens of those.

Whether to add agents is a question about the run count per feature. The 35.1 lane hours over a 17.8-hour span mean 1.97 lanes were busy on average. With four agents that is 0.49 lane per agent. Peaks reach 3. More agents only lengthen the queue. Fewer agents is not the answer either: the fix is fewer runs per feature.

### 3.6 Merge protocol

Merging is serial through one main checkout: `forgectl merge-feature <id> --no-push`, then `git push origin main` by hand when the network allows. `flowd`'s push key does not load on this host. There is no queue, so every merge invalidates every other agent's green run (S1). A merge also needs the coordinator to be awake. `merge-feature` itself is sound. It checks the merged tree and never discards a dirty worktree.

### 3.7 Review protocol

The strategy says the owner does not review work and the forgectl gate decides (docs/engineering-strategy.md, "Roles"). The forgectl review verdict is derived from recorded CI facts (`ctl/AGENTS.md`, "What forgectl does not do"). No `workctl work` run sets a review verdict from a reading of the diff. The coordinator reports that in practice subagents run `forgectl sync-review` themselves and merge their own work. The trunk-based development site says an AI co-author reviewing its own work is not a review (section 5). The system therefore has no independent check that criteria are met. `workctl-merges-features-its-agent-reports-incomplete` shows the risk: a feature merged on green CI while the agent said it was not ready.

### 3.8 Agent idle time and coordination overhead

Evidence is from the coordinator's notes, not from logs: dozens of "waiting on its own background work" notices, retry loops that died silently, stale monitors, and nudges. Two structural causes show in the code.

- `develop-feature` is one prompt step. Everything after it (`--sync`, CI, review, merge) happens outside the flow and the flow cannot see it. A retry renders the same prompt as the first pass. `workctl-round-outcomes-honest` added a CI digest for later rounds. The flow YAML still binds none of `{{feature.ci_status}}`, `{{feature.ci_output}}`, `{{feature.blockers}}`, which `workctl` already supports (`ctl/workctl/src/governance.rs`, `resolve_feature_key`). Binding them is a YAML-only change.
- The only wait primitive is polling. The flow schema has no event wait.

### 3.9 Tooling defects

| Defect                                                    | Effect                                            | Status                                                                                                   |
| --------------------------------------------------------- | ------------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| Private clone has no `main`                               | selection never engaged                           | `ci-selection-finds-trunk-in-private-clone`, in CI                                                       |
| `FORGECTL_CI_REPORT` untranslated under the private clone | `blueprint gates` red in every run for 44 minutes | fixed twice (`ci-report-path-outside-private-clone`, `flowd-translates-report-path-under-private-clone`) |
| bun's prettier left stdout non-blocking                   | EAGAIN, low `collected=15/33` counts              | merged                                                                                                   |
| `ci_cost` has no cpu time                                 | cannot tell CPU-bound from wait-bound             | no feature                                                                                               |
| `docker stats` counted page cache                         | `memory=HIGH` at 7.5 to 10 GB                     | guard added; measurement fix open                                                                        |
| Failure text limited to the first 4,000 characters        | failure at the end of a cargo log not visible     | digest added in `ci_digest.rs`                                                                           |
| The self-test prints `FAIL` lines inside a green log      | an agent read them as a trunk failure             | labelled `[selftest, regressed copy]`                                                                    |

The 0.14.0 window needs correction. The coordinator estimated two hours. The measured data say: the binaries were installed at 13:05 UTC, the first broken run started at 13:08, the workaround (`ci-gates` writing the report under the checkout) landed at 13:16 and merged at 13:49, and the flowd root-cause fix merged at 14:38. So the lane was broken for 44 minutes by the first measure and 93 minutes by the second. Both are short in lane hours (the broken runs failed in 2 to 3 minutes). The cost was the interruption to four agents and the diagnosis.

### 3.10 Plan hygiene

From the coordinator's notes, not measured: two features filed for the same flaky test; a reset branch that discarded another session's unpushed commit; `run-ci-report-out-of-repo-root`, whose criteria another feature already satisfied; and owner-decision features at rank 10 that the loop must skip. The plan also holds 813 archived features and 69 active ones. That is healthy. The hygiene problem is duplication of effort, which shows in the review of tasks (section 9).

### 3.11 The process, criticised

The coordinator's own process is part of the cost. Four points.

1. **Hold-and-queue hides waiting without removing it.** Agents wait before commit or sync, so the log shows a 33-second gap. The real wait is in the agent's idle time. A queue in the tool would make it visible.
2. **Reruns are a default, not a decision.** Every catch-up merge triggers a full run. Nobody asked whether the trunk delta could touch the feature.
3. **Four agents for three lanes was a wrong ratio at 3 runs per feature.** It saturated the lane and bought queue time.
4. **0.14.0 went onto `PATH` with no canary.** The private clone was live for the first time in the installed flowd, and the release had no run under it. The cost was small because the failures were fast. A slower failure mode would have cost more.

Self-set reviews are the fifth point (section 3.7).

## 4. Holistic review of the current system

This section describes what exists, what each piece does and does not do, and what to keep. It is based on the files named in each subsection. Where I could not confirm behaviour from code or logs, I say so.

### 4.1 The `develop-feature` flow

`ci/workctl-flows/develop-feature.yaml` is one step, `build`, with `expect: text`. The prompt tells the agent to do six things: read the criteria, test plan, handoff and touchpoints; read strategy sections 3 and 7; implement only what the criteria require; write the tests the plan names; run `bash scripts/ci-gates.sh fast`; and commit without pushing. It must reply `DONE` with a commit hash, or `BLOCKED` with a reason.

| Does                                                  | Does not                                                                             |
| ----------------------------------------------------- | ------------------------------------------------------------------------------------ |
| Gives the agent the feature text through placeholders | Bind `{{feature.ci_status}}`, `{{feature.ci_output}}`, `{{feature.blockers}}`        |
| Asks for `fast` before the commit                     | Run `fast` itself: the agent may skip it, and nothing records whether it ran         |
| Names `BLOCKED` as a way out                          | Parse `BLOCKED`: the reply is free text, and no step branches on it                  |
| Keeps selection, claim, sync, CI, and merge outside   | Declare an `output:`, so no report reaches the store and the report hold never fires |
| Runs in the sandbox with a pinned image               | Set a per-step time budget, a model, an effort level, or a read-only mode            |

Parts of the flow engine that already exist and are not used by this flow (`ctl/docs/architecture.md`, "Flow YAML schema", and `ctl/crates/flow-model/src/types.rs`):

- `run:` steps: deterministic shell commands, confined like CI, with `env`, `timeout_minutes`, `working_directory`, `capabilities`, `secrets`, and `cache`.
- `expect: json`, `branches`, `default`, `goto`, and `if:` conditions over the previous step (`success()`, `failure()`, `always()`).
- `needs:` scheduled mode, a DAG with parallel fan-out. It cannot be mixed with `goto` in one flow.
- `@skill:<id>` nested flows, `--budget-tokens`, `--budget-usd`, and a spin-check vendor that judges whether a flow is stuck.
- `runs-on:` labels, flow versioning (`flow approve`, `rollback`), and `meta-improve`, a flow that rewrites another flow from recorded human feedback.

What the engine lacks: waiting for an event (a CI result, a queue turn) without polling; a per-step retry limit; a per-step vendor, model, or read-only flag; and a way to bind one step's output into a later prompt other than the `{{feature.*}}` set. Section 7 turns these into concrete requests.

**Keep:** the sandbox, the pinned image, the "do not push" rule, the `BLOCKED` exit, and the rule that the flow never selects, claims, syncs, or merges. Those are the right invariants.

### 4.2 `workctl work`, `run`, and `loop`

| Command        | What it does                                                                                                                           | Notes for this report                                                                                                                   |
| -------------- | -------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `workctl work` | Selects or takes one feature, makes the worktree, drives the flow, optionally `--sync` (CI and verdicts)                               | One attempt. `--timeout` and `--max-steps` bound it.                                                                                    |
| `workctl loop` | Selects, runs, syncs, repeats                                                                                                          | Autonomous.                                                                                                                             |
| `workctl run`  | Supervises the loop. Waits on no ready work. Retries transient infra failures with capped backoff. Isolates a stuck feature. `--merge` | Has `--limit`, `--max-idle`, `--stall-timeout`, `--cooldown`, backoff flags. `--merge` needs the `gate` capability from flowd's policy. |

Good: claims with a 4-hour lease and a process id (`workctl-restart-reclaims-dead-instance-claims`), clean stop (`workctl-clean-stop-and-cleanup`), parked features, vendor failover, a merge hold when the agent says it is not done or a checklist item is open, and a CI digest for later rounds. The loop is the right unit. The gaps are in what the flow can express, not in the loop.

### 4.3 forgectl CI configuration

`.forgectl.yaml` sets the following.

| Setting                                   | Value                                                            | Effect                                                     |
| ----------------------------------------- | ---------------------------------------------------------------- | ---------------------------------------------------------- |
| `ci.command`                              | `bash scripts/ci-gates.sh ci`                                    | The default gate for any diff that matches no profile      |
| `ci.profiles`: `ctl`, `blueprint`, `docs` | `when_only` globs; first profile that covers the whole diff wins | Cheap lanes: 5.6, 1.6, and 1.8 minutes at the median       |
| `ci.profiles`: `nightly-full`             | `schedule: daily 03:00`, `CI_FULL=1 ... ci`                      | The backstop for scoped runs. Never run yet (section 4.6). |
| `ci.max_concurrent`                       | 3                                                                | Owner decision of 14 October 2026                          |
| `docker_args`                             | `--cpus=4 --memory=8g`, `CARGO_BUILD_JOBS=4`                     | 3 runs use 12 of 16 cpus                                   |
| `ci.rustc_cache`                          | true                                                             | 97.1 percent hit rate. Keep.                               |
| `ci.cache` `target`                       | `per-${{ checkout }}`                                            | Each new worktree starts cold. Correct for safety.         |
| `ci.require_test_evidence`                | true                                                             | A green with no executed tests is refused. Keep.           |
| `ci.sandbox`, `capabilities`              | `docker`, `network`, `docker_api`                                | Unprivileged job through a policy proxy. Keep.             |

forgectl reads the profile list from trunk, so a branch cannot lighten its own gate. `scripts/check-ci-config.py` guards the file. These are good and should stay. The profile model (first match wins, whole diff must match) is simple and has worked: the `ctl` lane is the best result of the week.

forgectl also has a pull-based CI queue that the monorepo does not use: `ci-enqueue` publishes a step to the plan store and `ci-worker` claims and runs one (`forgectl --help`, `docs/technical/multimaster-forge.md` section 6). It is built for a fleet of nodes. It is the nearest existing piece to a merge queue and the place to look first (section 8).

### 4.4 `scripts/ci-gates.sh` modes

| Mode        | Runs                                                                                                                                                                                                                                        | Median green time                                                                                 |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| `fast`      | About 20 file checks and self-tests, `rustfmt`, `clippy --workspace --all-targets`, `test build edges`, the fastenv gate, melt check, `blueprint gates`. No `cargo test`.                                                                   | about 2 minutes in a CI run (sum of non-test steps); 2.5 to 4 minutes per agent run (coordinator) |
| `ci`        | Everything in `fast`, then `cheap tests`, the integration-test package list, `affected packages`, `cargo test` for the selected packages, the cdp unit tests, `git round trip`, `superfield smoke`, the test report, the run-time skip gate | 1,400 s                                                                                           |
| `ctl`       | `fast` plus `cargo test` for ctl's 26 packages                                                                                                                                                                                              | 334 s                                                                                             |
| `blueprint` | File checks plus Blueprint's gate and report                                                                                                                                                                                                | 99 s                                                                                              |
| `docs`      | File checks, `melt check`, `cargo test` for the crates that embed documents, test report                                                                                                                                                    | 108 s                                                                                             |
| `full`      | `cargo test --workspace` on a developer host                                                                                                                                                                                                | not in CI                                                                                         |

Good: the gate order is cheapest first (`forgectl-ci-shows-progress-cheapest-first`), every step prints `::forge-gate::` markers that forgectl turns into `gate_start` and `gate_end` records, and each mode ends with a timing table. A run stops at the first failing test binary unless `--no-fail-fast` is set. That is why this report can measure gates at all.

Weak: `ci` re-runs all of `fast` (S7). The `cargo test` step is two serial `cargo test` calls. The "belt and braces" rule selects every package for any change to `ci/` or `scripts/`. There is no per-test retry and no flake list.

### 4.5 Selectors

`ci/select-packages.sh` calls `ci/affected-packages.py`, which computes changed packages plus reverse dependencies from `cargo metadata`, bun packages from `package.json`, and documents from the `docs` profile globs. It reads the selector and `.forgectl.yaml` from trunk's commit, so a branch cannot weaken it. It writes a `selection` record into the test report. `ci-selection-verified-and-shown-by-forgectl` makes `check-merge-ready` recompute the choice from trunk and refuse a record that omits a package. The design is sound and follows a principle I use in section 7: the script computes, the binary verifies.

Weak: it fails safe to "every package" on any trouble, which is right, but it fails silently. For 27 runs the fallback fired and nobody saw it until the log was read. A fallback that fires should be a warning on the result line.

### 4.6 flowd

flowd is a daemon under the developer's uid. It starts on demand, exits when idle, and a stale daemon is refused by the client. It owns:

- the confined run (since 0.14.0, in a private clone of the repository, so that two runs in one worktree no longer share files);
- the per-run Docker API proxy that lets unprivileged tests start containers;
- the node OCI registry for test images;
- the clock for scheduled and tag-triggered profiles;
- capacity and custody of slots.

`~/.local/state/flowd/log/trigger-state.json` shows `monorepo/nightly-full` registered with `daily 03:00`. No `nightly-full` run exists in any CI log, because the profile merged on 24 October. When flowd starts it walks missed slots up to 7 days back (`crates/flowd/src/triggers.rs`, `MAX_WALK_MINUTES`), so a missed 03:00 slot should fire when the daemon next starts. I could not verify that a nightly run works end to end. The first one is a test of the lane's docker proxy for a triggered path, as the strategy notes.

flowd's log reports "max concurrent attempts 7 (by cpu 7, by memory 15, by storage 132)" for `ci-small`. `ci.max_concurrent: 3` is the owner's cap. The agents' sandboxes allow 8 cpus and 16 GB each, and run on the same 16-cpu host. I did not measure CPU contention between agents and CI. The coordinator's note that wall-clock waits fail "when three CI runs share the host" suggests it matters.

### 4.7 Claims and the plan store

The plan is a git repository of one YAML file per feature (`~/superfield/monorepo.plan`). Every mutating command makes one commit. Claims name an agent id and have a 4-hour lease that only a new claim renews. `release-claim` and `merge-feature` give it back. `FORGECTL_CAPS` gates plan edits, and `gate` comes only from flowd's policy. Keep all of it. The plan as the single tracker is a good decision, and it made this report's feature lookups cheap. The one weakness: durable facts about runs (queue position, flake history, enqueue time) have no home yet.

### 4.8 The release cycle

`ctl/AGENTS.md` ("The release cycle") says: bump, build, install, restart flowd, tag, push. It refuses a tag for a commit the sandboxed end-to-end gate (`scripts/sandbox-gate.sh`) has not passed. That gate came out of the 22 October nine-hour stall and it is good. It has one gap. It tests the agent-container path, not the CI path. Nothing runs a real `forgectl run-ci` under the newly built flowd before `install-release.sh` copies it to `PATH`. That is how 0.14.0 reached the lane untested.

### 4.9 What is good and must be kept

- One plan, one gate, no PR workflow.
- CI evidence that counts only on the branch's caught-up commit, with executed tests required.
- Trunk-pinned selection and config, and the binary's re-check of what the script claims.
- Unprivileged CI behind a policy proxy. The sandbox for agents.
- The profile lanes, the rustc cache, and the cheapest-first gate order with per-step markers.
- Named skips (`ci/not-run-in-ci.tsv`, `ci/skips.tsv`). No silent skip.
- Defeat runs in test plans.

## 5. Research: patterns and prior art

I used two research passes on 24 October 2026. Each entry says whether I read the page (verified) or only saw a search snippet (unverified). Where a number comes from a vendor, I say so. Appendix B lists every URL with an access date.

### 5.1 Claude Code workflows, subagents, hooks, and `ultracode`

| Source                                                                                                                            | What it says                                                                                                                                                                                                                                                                                                                                                        | Applies here                                                                                                                                                                                                                                                  | Status   |
| --------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------- |
| Claude Code, dynamic workflows. <https://code.claude.com/docs/en/workflows>                                                       | A workflow is a JavaScript script. The script, not the model, decides what runs next. `agent()`, `pipeline()`, `parallel()` exist. Defaults: 16 concurrent agents, 1,000 agents per run. Runs are resumable in a session: completed agents return cached results until the first changed prompt. No mid-run user input. Saved scripts live in `.claude/workflows/`. | Close to a YAML flow engine with durable replay. It runs inside one Claude Code session. Our flows are in the plan store, outlive sessions, and run in a sandbox. Do not replace `workctl` with it. Use it inside one step if a step needs a bounded fan-out. | verified |
| Same page, "Let Claude decide with ultracode"                                                                                     | `ultracode` is a session setting (`/effort ultracode` or `claude --effort ultracode`). Claude then plans a workflow for every substantive task. The keyword in a prompt opts in for one task. It does not trigger under `-p`, scheduled tasks, or webhooks. It costs more tokens and time.                                                                          | `workctl` drives `claude -p`, so the keyword never triggers. To use a workflow, a step must ask for one explicitly or run a saved script. Do not adopt it as the orchestrator.                                                                                | verified |
| Anthropic blog, workflow patterns. <https://claude.dev/blog/a-harness-for-every-task-dynamic-workflows-in-claude-code/>           | Six patterns: pipeline, fan-out and synthesize, adversarial verification, loop until done, generate and filter, tournament. Example runs: 14 agents, 482k tokens, 6 minutes; 22 agents, 1.1M tokens, 11 minutes. Says most ordinary coding does not need a panel of reviewers.                                                                                      | Adversarial verification maps to the independent reviewer (section 6). Cost warning applies: use one reviewer, not a panel.                                                                                                                                   | verified |
| Subagents. <https://code.claude.com/docs/en/sub-agents>                                                                           | Subagents set their own model, tools, hooks, and `isolation: worktree`. The worktree branches from the default branch. Default limit 20 concurrent. Nesting depth 3.                                                                                                                                                                                                | A reviewer can be a read-only subagent on a cheaper model. Worktree isolation matches the repository's worktree rule.                                                                                                                                         | verified |
| Hooks. <https://code.claude.com/docs/en/hooks>                                                                                    | `Stop`, `SubagentStop`, `TaskCompleted`, `PreToolUse`, and `WorktreeCreate` hooks. Exit 2 blocks. A `Stop` hook can refuse to let the agent finish.                                                                                                                                                                                                                 | A `Stop` hook can refuse `DONE` until `forgectl` reports the commit exists. The repository already uses a `Stop` hook for claims.                                                                                                                             | verified |
| Agent teams. <https://code.claude.com/docs/en/agent-teams>                                                                        | Experimental. "Two teammates editing the same file leads to overwrites." Recommends 3 to 5 teammates. Cost scales roughly linearly with teammates. `TaskCompleted` hooks can block.                                                                                                                                                                                 | Supports a cap of about 4 to 6 agents and file-disjoint work. Not a replacement for worktrees plus a queue.                                                                                                                                                   | verified |
| Headless mode and the Agent SDK. <https://code.claude.com/docs/en/headless>, <https://code.claude.com/docs/en/agent-sdk/overview> | `claude -p` has `--output-format json`, `--json-schema`, `--resume`, and `--max-budget-usd`. JSON output carries `total_cost_usd`. SIGTERM exits 143.                                                                                                                                                                                                               | `workctl` can record per-feature cost and cap it, and can resume a session for the fix round instead of starting cold.                                                                                                                                        | verified |

Conclusion: Claude Code's Workflow tool is the same idea as `workctl` flows, with in-session durability and no plan-store integration. Keep `workctl` as the orchestrator. Borrow two ideas: deterministic script control with intermediate results kept out of the model's context, and adversarial verification as a named step.

### 5.2 Anthropic on agent design

| Source                                                                                                                           | What it says                                                                                                                                                                                                                                                                                              | Applies here                                                                                                                                           | Status   |
| -------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------ | -------- |
| Building effective agents. <https://www.anthropic.com/engineering/building-effective-agents>                                     | Five workflows: prompt chaining, routing, parallelization (sectioning, voting), orchestrator-workers, evaluator-optimizer. Start simple. Evaluator-optimizer needs clear criteria.                                                                                                                        | Our loop is a chain with an objective evaluator (`check-merge-ready`). The reviewer adds a second, subjective evaluator. Routing fits the lane choice. | verified |
| Multi-agent research system. <https://www.anthropic.com/engineering/multi-agent-research-system>                                 | Multi-agent beat single-agent by 90.2 percent on an internal research eval. About 15 times the tokens of chat. Token use explained 80 percent of variance on BrowseComp. Vague delegation caused duplicated work. Coding, with shared context and many dependencies, is named a poor fit for many agents. | Do not add agents to add speed. Brief workers narrowly. Cost grows with agents.                                                                        | verified |
| Effective harnesses for long-running agents. <https://www.anthropic.com/engineering/effective-harnesses-for-long-running-agents> | Agents marked features done after unit tests alone. A JSON feature list where the agent may flip only `passes`. One feature per session. End each session in a clean, mergeable state.                                                                                                                    | Matches the plan's criteria and defeat runs. Supports a verifier that is not the author.                                                               | verified |

### 5.3 Durable execution

| Source                                                                   | What it says                                                                                                                                                           | Applies here                                                                                               | Status                                       |
| ------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------- | -------------------------------------------- |
| Temporal workflows. <https://docs.temporal.io/workflows>                 | An event history is replayed against deterministic workflow code. Side effects live in activities whose results are recorded. Timers are events.                       | The plan store plus `flow_executions` already record step results. A step should be replay-safe.           | verified (signals and retry policy not read) |
| Restate. <https://docs.restate.dev/concepts/durable_execution>           | A journal records each step. Completed steps are skipped on replay. An idempotency key deduplicates requests. Failed actions retry with backoff.                       | An idempotency key on `queue-add` and `merge-feature` stops a double merge after a crash.                  | verified                                     |
| Inngest. <https://www.inngest.com/docs/learn/how-functions-are-executed> | `step.run()` is memoised by step id. `waitForEvent` pauses with no compute until an event or a timeout. Only the failed step retries. Side effects must be idempotent. | `waitForEvent` with a timeout is the model for "wait for the CI result or the queue turn" without polling. | verified                                     |

What a YAML engine can borrow: a wait-for-event step with a timeout, per-step retry limits, and idempotent side effects keyed by feature and sha. These three remove most of the polling and silent loop deaths the coordinator reports.

### 5.4 Agent frameworks

| Source                                                                                                                                                            | What it says                                                                                                                                                        | Applies here                                                                           | Status                             |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------- | ---------------------------------- |
| LangGraph persistence and interrupts. <https://docs.langchain.com/oss/python/langgraph/persistence>, <https://docs.langchain.com/oss/python/langgraph/interrupts> | Checkpoints per `thread_id`. `interrupt()` saves state and waits. A node restarts from its start on resume, so side effects before an interrupt must be idempotent. | A feature id is the thread id. A `BLOCKED` owner decision is an interrupt.             | verified                           |
| OpenAI Agents SDK. <https://openai.github.io/openai-agents-python/human_in_the_loop/>                                                                             | `needs_approval` pauses a run. State serialises to JSON, and approve or reject resumes. The snapshot is not authenticated.                                          | A serialised, resumable owner-decision state fits the rank-10 owner-decision features. | verified                           |
| AutoGen / AG2. <https://microsoft.github.io/autogen/stable/index.html>                                                                                            | Overview only. State save and human-in-the-loop details not read.                                                                                                   | Nothing concrete.                                                                      | overview verified, rest unverified |

Nothing here needs a framework. The pattern that matters is the checkpoint-and-interrupt model, which the plan store already provides.

### 5.5 Merge queues and speculative merging

| Source                                                                                                                                                                  | What it says                                                                                                                                                                                                                                       | Applies here                                                                                                                                      | Status                                               |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------- |
| GitHub merge queue. <https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue> | Each queued PR gets a temporary branch with the latest target plus the PRs ahead. Checks run on the combination. A failure ejects the PR and rebuilds those behind. Settings for build concurrency, group size, wait time, timeout.                | The standard answer to "every merge makes other green runs stale". Test the combination, not the branch.                                          | verified                                             |
| Zuul dependent pipeline. <https://zuul-ci.org/docs/zuul/latest/gating.html>                                                                                             | Changes queue in approval order. Each is tested with those ahead, in parallel. A failure drops the change and restarts those behind. The window starts at 20, grows by 1 per merge, halves per failure.                                            | An adaptive window is a ready policy. A flaky project shrinks only its own window.                                                                | verified                                             |
| bors-ng. <https://github.com/bors-ng/bors-ng>                                                                                                                           | Batches approved PRs into a staging branch. If the batch fails it splits in half and retries. Cost O(E log N) for E failing PRs. The project is archived.                                                                                          | Batch plus bisect lowers runs when most changes pass. Historical reference only.                                                                  | verified                                             |
| Mergify. <https://docs.mergify.com/merge-queue/>                                                                                                                        | Parallel speculative checks, batching, "two-step CI": fast tests on every PR and heavy tests at merge. Vendor claims 3 to 5 times throughput and 60 to 90 percent lower CI spend.                                                                  | Two-step CI is our two lanes. The throughput figures are vendor marketing.                                                                        | verified (claims are the vendor's)                   |
| Aviator queue modes. <https://docs.aviator.co/mergequeue/concepts/queue-modes>, <https://docs.aviator.co/mergequeue/concepts/parallel-mode>                             | Sequential mode caps at one merge per full check run: about 48 a day for a 30-minute suite. Parallel mode stacks each bot PR on all PRs ahead. A failure resets the queue and wastes the CI of those behind.                                       | At 23 minutes a sequential queue caps near 60 merges a day, and we merge 44. A flake in parallel mode wastes runs, so flake handling comes first. | verified                                             |
| Graphite merge queue. <https://graphite.com/docs/graphite-merge-queue>                                                                                                  | Stack-aware. Fast-forwards stacked PRs that were already tested. No numbers.                                                                                                                                                                       | Stacking suits dependent plan features. Thin source.                                                                                              | verified (thin)                                      |
| Uber, "Keeping Master Green at Scale" (EuroSys 2019). Summary: <https://blog.acolyer.org/2019/04/18/keeping-master-green-at-scale/>                                     | Mainline was green 52 percent of the time before SubmitQueue. A speculation tree with per-build success probabilities. A conflict analyser on build targets lets independent changes land in parallel.                                             | Conflict analysis on the Cargo package graph is the cheap form. Our `affected-packages.py` already has the graph.                                 | summary read; paper not reachable (ACM returned 403) |
| Uber, "Slashing CI costs". <https://www.uber.com/us/en/blog/slashing-ci-costs-at-uber/>                                                                                 | Over 21 weeks, builds per change fell 45 to 64 percent. CPU hours fell 35 to 52 percent. P95 wait fell 32 to 45 percent. 40 to 65 percent of builds were aborted early by newer changes. A small change can land ahead of a large conflicting one. | Shortest-job-first at the queue: let ctl-lane and docs changes jump ahead of full runs.                                                           | verified                                             |

### 5.6 Test impact analysis and selection

| Source                                                                                                                                                  | What it says                                                                                                                                                                                                                                                                 | Applies here                                                                                                 | Status                                      |
| ------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------ | ------------------------------------------- |
| Bazel remote caching. <https://bazel.build/remote/caching>                                                                                              | An action cache maps action hashes to results. A hit needs declared inputs and a controlled environment. Restrict cache writes to CI.                                                                                                                                        | The rustc cache is the same idea at crate level. Hermeticity is the precondition.                            | verified                                    |
| Nx affected. <https://nx.dev/ci/features/affected>                                                                                                      | Affected tasks come from a base and head and from task inputs. A lockfile change affects everything. Widely shared projects can still select most tasks.                                                                                                                     | Same result as our forced-full rule. Pair selection with caching.                                            | verified                                    |
| Turborepo `--affected`. <https://turborepo.dev/docs/reference/run>                                                                                      | Package granularity. A shallow checkout marks everything changed.                                                                                                                                                                                                            | Our private clone lacked `main`, which is the same failure mode.                                             | verified                                    |
| cargo-nextest filtersets. <https://nexte.st/docs/filtersets/>                                                                                           | `rdeps()` and `deps()` select tests. Retries via `--retries`, flaky if a later attempt passes (<https://nexte.st/docs/features/retries/>). Archives and hash partitions (<https://nexte.st/docs/ci-features/archiving/>, <https://nexte.st/docs/ci-features/partitioning/>). | Retry-with-attribution comes free, and JUnit output marks `flakyFailure`. Build once and fan out an archive. | verified                                    |
| Meta, predictive test selection. <https://arxiv.org/abs/1810.05286>, <https://engineering.fb.com/2018/11/21/developer-tools/predictive-test-selection/> | Roughly halves test infrastructure cost. Reports over 95 percent of individual failures and over 99.9 percent of faulty changes caught. Gradient-boosted trees on history.                                                                                                   | Needs flake labels first. Our run history is the training set, later.                                        | verified                                    |
| Google, "Taming Google-scale continuous testing". <https://research.google/pubs/taming-google-scale-continuous-testing/>                                | Very few tests ever fail. Code touched by more than three developers breaks more often. Demand grows with submission rate times test pool size (that claim is from a snippet).                                                                                               | Argues for selection, not for more lanes.                                                                    | abstract verified; scale numbers unverified |
| Launchable. <https://help.launchableinc.com/features/predictive-test-selection/>                                                                        | A per-workspace model ranks tests by failure likelihood.                                                                                                                                                                                                                     | Commercial form of the Meta work. We have no history store. Not needed now.                                  | overview verified                           |

### 5.7 Flaky tests

| Source                                                                                                                                                                                                            | What it says                                                                                                                                                                                                                                       | Applies here                                                                              | Status                                    |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------- | ----------------------------------------- |
| Google, "Flaky tests at Google and how we mitigate them". <https://testing.googleblog.com/2016/05/flaky-tests-at-google-and-how-we.html>                                                                          | Snippets quote about 1.5 percent of runs flaky and almost 16 percent of tests with some flakiness. The comments say reruns apply only to tests marked flaky or on request.                                                                         | Cite the numbers as reported, not read. Rerun only the marked tests.                      | post body unverified                      |
| Google, flake-aware culprit finding (ICST 2023). <https://hackthology.com/flake-aware-culprit-finding.html>                                                                                                       | About 13,600 breakages. Culprit accuracy about 96.1 percent for bisect and 97.5 percent for the flake-aware method. Plain bisect with one run per step is cheapest.                                                                                | Bisect on a flaky test misattributes. Rerun before you revert.                            | verified (secondary summary)              |
| Google, SafeRevert. <https://research.google/pubs/saferevert-when-can-breaking-changes-be-automatically-reverted/>, <https://hackthology.com/saferevert-when-can-breaking-changes-be-automatically-reverted.html> | Asks when CI has enough evidence to auto-revert. A summary gives per-test culprit accuracy 99.54 percent but per-change accuracy 77.37 percent, and a bad-revert bar under 1 percent. The sources disagree on the dataset size (34,000 or 25,137). | Auto-revert needs a measured safety bar. Start with auto-issue and a pause, not a revert. | abstract verified; numbers from a summary |
| Buildkite Test Engine. <https://buildkite.com/docs/test-engine/test-suites/test-state-and-quarantine>                                                                                                             | States: enabled, muted, skipped. Muting keeps the test running so recovery is visible. Skipping gives no data.                                                                                                                                     | Mute, never skip.                                                                         | verified                                  |
| Datadog flaky management. <https://docs.datadoghq.com/tests/flaky_management/>                                                                                                                                    | States: active, quarantined, disabled, fixed. Quarantine by failure rate over 7 days. "Attempt to fix" retries a test 20 times on the fix commit.                                                                                                  | A concrete lifecycle and thresholds for a registry.                                       | verified                                  |

### 5.8 Trunk-based development, pre-merge and post-merge lanes

| Source                                                                                                                                                    | What it says                                                                                                                                            | Applies here                                                                 | Status                                                                         |
| --------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------- | ------------------------------------------------------------------------------ |
| Trunk-based development, continuous review. <https://trunkbaseddevelopment.com/continuous-review/>                                                        | Reviews should take minutes. An AI co-author reviewing its own work is not a review.                                                                    | Supports an independent reviewer in the fast lane.                           | verified                                                                       |
| Chromium commit queue. <https://www.chromium.org/developers/testing/commit-queue/design/>                                                                 | Presubmit and try jobs, then commit on the author's behalf. A sheriff handles breakage after the fact.                                                  | The classic fast lane plus human triage. Our triage is an agent.             | unverified (snippet)                                                           |
| Meta, diff time versus post-land testing. <https://arxiv.org/pdf/2402.09171>, <https://engineering.fb.com/2017/08/31/web/rapid-release-at-massive-scale/> | A snippet says diff-time delivery is more effective. Another says diffs landing in master are pushed to staff with push-blocking alerts on regressions. | Weak support for "relevant checks before land, the rest after, with alerts". | unverified (snippets); I found no primary source on Meta bisect or auto-revert |

### 5.9 Caching and incremental builds

| Source                                                              | What it says                                                                                                                                                                                     | Applies here                                                                                        | Status             |
| ------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------- | ------------------ |
| sccache. <https://github.com/mozilla/sccache>                       | A compiler wrapper. It cannot cache incrementally compiled crates or crates that invoke the linker (bin, dylib, cdylib, proc-macro). Absolute paths must match unless `SCCACHE_BASEDIRS` is set. | Our `forge-rustc-cache` is content-keyed and already at 97.1 percent. Do not switch.                | verified           |
| Rust CI tips. <https://corrode.dev/blog/tips-for-faster-ci-builds/> | Recommends `CARGO_INCREMENTAL=0` and low test debug info. Nextest "3x" is the nextest claim. The author sees about 40 percent in CI.                                                             | Our profile already trims debug info (`line-tables-only`). Measure CPU use before adopting nextest. | verified (opinion) |

### 5.10 Parallel coding agents, conflicts, and verification

| Source                                                                                                                                                                                                                   | What it says                                                                                                                                                                                                      | Applies here                                                                                                                | Status                      |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------- | --------------------------- |
| Cursor, scaling long-running agents. <https://cursor.com/blog/scaling-agents>                                                                                                                                            | Agents holding locks made 20 agents perform like 2 or 3. Planner, worker, and judge worked better than flat teams. An integrator role became a bottleneck. Workers resolved their own conflicts.                  | Do not make the coordinator a single integrator. Let a deterministic queue do it, with the worker resolving its own rebase. | verified                    |
| Merge conflicts among agent PRs (Xu et al., 2026), via a blog summary. <https://codex.danielvaughan.com/2026/07/28/agent-pr-merge-conflicts-concurrent-coding-agents-codex-cli-worktree-isolation-coordination-defence/> | 33,596 agent PRs. Textual conflict rates 19.8 percent (same agent) and 41.7 percent (different agents). About 79 percent of agent PRs overlapped in time with another. Semantic and build conflicts not measured. | Expect stale greens to be common, as measured here. I did not open the papers.                                              | summary read; papers unread |
| Bernstein, ten agents one release. <https://docs.bernstein.run/en/latest/blog/ten-agents-one-release/>                                                                                                                   | 10 agents: 25 minutes to open PRs, about 70 minutes to merge all, including CI reruns. Three conflicted, all in one registration block.                                                                           | Anecdote from one author. Convergence points cause most conflicts.                                                          | verified (anecdote)         |
| CircleCI, 2026 State of Software Delivery. <https://circleci.com/blog/five-takeaways-2026-software-delivery-report>                                                                                                      | Snippets say main-branch success rate fell to 70.8 percent while branch throughput rose. A critic disputes how the 59 percent figure mixes branches.                                                              | Same shape as our stale-green problem. Weak source.                                                                         | unverified (snippets)       |
| Devin, OpenHands, SWE-agent                                                                                                                                                                                              | I read the Devin session-tools page: it says nothing on parallel sessions or CI. OpenHands snippets describe Docker, process, and remote sandboxes. I found nothing on SWE-agent.                                 | No evidence from these systems about merge conflicts or verification.                                                       | not found / unverified      |

### 5.11 What the research implies

1. A merge queue that tests the combination is the established fix for the stale-green problem. All the queue products agree on it.
2. A queue only pays if flakes are handled first. Aviator, Zuul, and bors all say a spurious failure ejects a change or resets the queue.
3. Fast and slow lanes are standard. Mergify names it two-step CI.
4. Retry-with-attribution and mute-not-skip are the common flake practice.
5. An independent verifier is better than self-review, and one verifier is better than a panel.
6. Workflow engines for agents converge on checkpoints, event waits, and idempotent steps. `workctl` has the checkpoints. It lacks event waits.
7. Adding agents does not add speed once verification is the bottleneck.

I could not verify: the Uber paper itself, the body of Google's flaky-test post, Meta's post-land practice, Cursor background agents, SWE-agent, and Launchable's confidence options.

## 6. The ideal agentic graph

### 6.1 Design rules

1. **Test the real merge, once.** A run counts if it tested the tree that will land. The queue builds that tree. A feature is never asked to rerun because trunk moved.
2. **Spend lane time where risk is.** The fast lane tests what the change reaches. The assurance lane tests everything, on trunk, after merge.
3. **A failure is classified before it is a verdict.** Infrastructure failure, known flake, and product failure take three different paths. Only a product failure goes back to the developer agent.
4. **Machines merge, agents propose.** A deterministic queue merges. An independent agent reviews. The coordinator watches metrics and takes owner decisions.
5. **Nothing waits by polling.** Waits are events with timeouts.
6. **Assurance has teeth.** A red trunk changes what the queue admits.

### 6.2 The graph

```text
 PLAN                      FAST LANE (pre-merge, target < 20 min from DONE to merged)
 ----                      ------------------------------------------------------------------------
 planner/owner             developer agent                      independent reviewer agent
   |                          |                                    ^
   v                          v                                    |
 [P1 ready feature] --> [D1 build + targeted tests] --DONE--> [D2 precheck: fast gate, run: step]
        ^                     ^                                    |
        |                     | failure text (feature.ci_output)   |  pass
        |                     |                                    v
        |              [D3 fix round, max 3] <---red/ejected--- [Q1 queue-add (idempotent key: feature+sha)]
        |                                                           |
        |                                    +----------------------+----------------------+
        |                                    v                                             v
        |                      [Q2 speculative tree = trunk + queue ahead + branch]   [V1 review (read-only)]
        |                      [Q3 scoped checks: affected packages, verified by       |
        |                          forgectl against trunk's selector]                  |
        |                                    |                                         |
        |                         red? --> [Q4 attribute: rerun failed tests x2;       |
        |                                      infra class? auto-rerun once;           |
        |                                      flake? record + mute, pass with note]   |
        |                                    |                                         |
        |                                    +-------------- green AND review pass ----+
        |                                                      |
        |                                                      v
        |                                         [Q5 fast-forward trunk, push]
        |                                                      |
        +---- next feature <-----------------------------------+
                                                               |
 ASSURANCE LANE (post-merge)                                   v
 ---------------------------                       [A1 full CI on trunk head: continuous, 1 lane,
                                                        plus nightly-full at 03:00]
                                                               |
                                      green -> [A2 mark trunk green, tag candidates, release gates]
                                      red   -> [A3 attribute (rerun failing tests alone) ]
                                                    |-- flake --> registry entry, no pause
                                                    '-- real  --> [A4 bisect on the failing test only]
                                                                      |
                                              culprit found --> [A5 revert or P0 feature; queue yellow]
                                              unknown > 60 min --> [A6 queue pauses except fixes; owner paged]
 RELEASE: [R1 bump] -> [R2 build] -> [R3 canary run under the new flowd] -> [R4 sandbox gate] -> [R5 install, restart, tag]
```

### 6.3 Nodes

| Node | Does                                                        | Inputs                            | Outputs                                     | Owner               | Time budget  | Failure edge                                                                |
| ---- | ----------------------------------------------------------- | --------------------------------- | ------------------------------------------- | ------------------- | ------------ | --------------------------------------------------------------------------- |
| P1   | Picks the next ready feature                                | plan DAG, rank                    | claim, worktree                             | forgectl            | seconds      | none ready: wait on event                                                   |
| D1   | Implements, runs targeted tests for the packages it touched | feature text                      | commit, JSON report with touched packages   | developer agent     | 60 min       | `BLOCKED`: park and notify owner                                            |
| D2   | Runs `scripts/ci-gates.sh fast` once, as a harness step     | commit                            | pass or failure text                        | workctl `run:` step | 4 min        | to D3 with the failure text                                                 |
| D3   | Fixes what D2, Q4 or V1 reported                            | `{{feature.ci_output}}`, findings | new commit                                  | developer agent     | 30 min       | after 3 visits: park, notify owner                                          |
| Q1   | Adds the branch to the queue                                | feature id, sha                   | queue entry with position and enqueue time  | forgectl            | seconds      | duplicate key returns the existing entry                                    |
| Q2   | Builds the speculative tree                                 | trunk tip, entries ahead, branch  | a tree hash                                 | forgectl            | 1 min        | conflict: eject to D3 with the paths                                        |
| Q3   | Runs the scoped gate on that tree in the lane               | tree, selection                   | report with `selection` verified            | flowd, ci-gates     | 8 min target | red to Q4                                                                   |
| Q4   | Classifies and retries                                      | failing tests, log                | pass with note, or a product failure        | forgectl            | 5 min        | product failure to D3                                                       |
| V1   | Reviews the diff against the criteria                       | diff, criteria, test plan         | JSON verdict `pass` or `fail` with findings | reviewer agent      | 8 min        | `fail` to D3. Timeout means no verdict, queue waits 15 min, then escalates. |
| Q5   | Fast-forwards trunk when Q3 passed and V1 passed            | green, verdict                    | merge commit, push (or pending push)        | forgectl            | seconds      | push failure never blocks (existing rule)                                   |
| A1   | Full CI on trunk's head                                     | trunk                             | green or red                                | flowd               | 25 min       | red to A3                                                                   |
| A3   | Reruns failing tests alone on the same sha                  | red report                        | flake or real                               | forgectl            | 10 min       | real to A4                                                                  |
| A4   | Bisects the merges since the last green                     | range, failing test               | culprit sha with two passes and two fails   | forgectl            | 15 min       | no culprit to A6                                                            |
| A5   | Reverts the culprit or files a P0 feature                   | culprit                           | revert through the queue, or a plan feature | forgectl, planner   | 20 min       | revert red: P0 feature                                                      |
| A6   | Pauses the queue except fixes                               | unresolved red > 60 min           | queue state `paused`                        | forgectl            | n/a          | owner resumes                                                               |
| R3   | Runs a golden branch under the candidate flowd              | built binaries                    | pass, or no install                         | release flow        | 10 min       | no install                                                                  |

The fast lane target is 20 minutes from `DONE` to merged. Budget at the modelled values: D2 4 min, Q2 1 min, Q3 8 min, Q4 0 to 5 min, queue wait 3 min, Q5 under 1 min. That sums to 16 to 21 minutes. V1 runs in parallel with Q3.

### 6.4 Fast lane policy

**What runs.** The scoped gate (`affected packages`, verified by forgectl against trunk's selector), the file checks once, and the targeted tests. It does not run the full suite.

**When a rerun is required.**

| Event                                                                           | Rerun?                                | Why                                                                            |
| ------------------------------------------------------------------------------- | ------------------------------------- | ------------------------------------------------------------------------------ |
| Trunk moved while the run was in flight                                         | No                                    | The queue's tree already included the entries ahead. Trunk moved only by them. |
| The branch has a new commit                                                     | Yes                                   | The tree changed.                                                              |
| A change ahead in the queue was ejected                                         | Yes, automatically, without the agent | The tree under test changed. The queue rebuilds.                               |
| A test failed and passed on a retry of that test                                | No                                    | Flake. Recorded and counted.                                                   |
| Infrastructure failure (EAGAIN, OOM kill, lost run, report missing, proxy down) | Yes, once, automatically              | Not the feature's fault. Counted in an infrastructure metric.                  |
| A test failed twice                                                             | No: red                               | Product failure. Goes to D3.                                                   |
| A test that is also red on trunk's last assurance run                           | No: inherited                         | The feature is not blamed. Assurance owns it.                                  |

**Flake quarantine with attribution.** A registry in the plan store holds one record per test: first seen, last seen, counts of flaky passes, state `active`, `muted`, `fixed`, and the feature that fixes it. Policy (borrowed from Buildkite and Datadog, section 5.7): a test that fails then passes on retry is `active`. A test with 3 flaky passes in 7 days is `muted`: it still runs, a failure does not fail the lane, and a plan feature is filed once. A muted test that passes 20 times in a row on a fix commit becomes `fixed`. Muting never skips. The existing rule "never `#[ignore]` a failing test unless a feature tracks it" stays: the registry entry is that feature's anchor.

**Auto-rebase.** The queue merges trunk into the speculative tree, not into the branch. If git cannot merge cleanly, the queue ejects the entry and sends the conflicting paths to D3. The developer agent resolves and pushes a new commit. This replaces `workctl-merges-trunk-before-sync` and the `branch-behind` step for the normal case.

**Rest of the checks.** The agent's own run of `fast` becomes the harness step D2. It runs once per commit and the harness records it. A `run:` step goes through flowd in the CI image, so D2 takes a short lane slot (about 2 minutes). The alternative is to keep running `fast` inside the agent's sandbox, which uses no lane but leaves no receipt. I recommend the flowd step. The lane run then repeats the static checks on the speculative tree. That repeat is kept on purpose: the tree differs, and the cost is 2 minutes.

### 6.5 Assurance lane policy

- **A1** runs the full `ci` command on trunk's head. Continuous: when a run ends, the next starts on the latest head if the head moved. It uses one of the three lanes. The existing `nightly-full` profile stays as the floor at 03:00.
- **Why continuous:** the full suite takes 23 minutes. At 2.5 merges an hour about one merge lands per run. A red run then points at one or two merges, and a bisect is short.
- **A3 and A4** rerun only the failing tests. Bisecting with the failing test alone takes minutes, not 23 per step. The evidence rule follows the Google study: rerun before blaming (section 5.7).
- **A5** starts as "file a P0 feature and mark the queue yellow". Auto-revert follows after four weeks of recorded culprit accuracy. The bar is the one SafeRevert uses: fewer than 1 in 100 reverts wrong. I do not have our own accuracy numbers, so the revert step stays off until we do.
- **Yellow** means the queue refuses entries whose selection reaches the failing package's closure, except the fix. **Paused** (A6) means the queue admits only fixes and reverts. Pause starts when a real red has no culprit after 60 minutes. These thresholds are assumptions to tune.
- **Nightly evals** and the 22 browser tests (`ci/not-run-in-ci.tsv`) run here. They need a larger image. They do not belong in the fast lane.
- **Release gates** (R1 to R5) sit on trunk's green: no tag without an assurance green at that commit, the canary run, and the sandbox gate.

### 6.6 Roles

| Role            | Kind                                                              | Trigger                  | Output                                  | Authority                                           |
| --------------- | ----------------------------------------------------------------- | ------------------------ | --------------------------------------- | --------------------------------------------------- |
| Planner         | owner and replan skill                                            | new need, red trunk      | features with criteria and a scope hint | plan edits (`spec`, `plan`, `replan`)               |
| Developer agent | `workctl` prompt steps D1, D3                                     | claim                    | commits, JSON report                    | its worktree only                                   |
| Reviewer agent  | `workctl` prompt step V1, separate session, read-only             | DONE and D2 pass         | JSON verdict, findings                  | blocks merge with a cited criterion                 |
| Merge queue     | forgectl, no model                                                | Q1                       | merge, ejection, notice                 | merges when Q3 and V1 pass                          |
| CI triage       | deterministic first, an agent only when classification is unknown | red with unknown class   | classification, draft feature           | files features in `consumer-findings`; cannot merge |
| Flake triage    | `workctl` flow on a registry entry                                | entry reaches `muted`    | a fix feature developed as usual        | same as developer                                   |
| Release agent   | `workctl` flow `release`                                          | group complete           | tagged release after canary and gate    | needs `release-tag` in flowd's policy               |
| Coordinator     | the owner's session                                               | metrics, owner decisions | decisions recorded in the strategy      | no hand merging                                     |

The reviewer must be independent in three ways. It runs in its own session without the developer's transcript. It gets a read-only checkout. It is told to cite the criterion for any `fail`. Using a different model family is better still. I could not verify which vendors `workctl` can register beyond the `claude` preset, so this is a recommendation, not a plan.

### 6.7 Work in progress, batching, and what to do when the lane is the bottleneck

**WIP limit.** The agent count N is limited by lane capacity. Each agent needs `R x T` lane time per cycle of length `A + R x T + q`. Section 6.8 computes it. Summary: keep N = 4 until the measured runs per feature fall below 1.5. Then go to 6. The lane then has 2 pre-merge slots and 1 assurance slot. At N = 8 the S3 model gives 7.1 features per hour against a capacity of 7.5, so the queue would grow. Cost also grows with agents (section 5.2). The number is derived from assumptions and must be re-measured.

**Backpressure.** `workctl run` stops claiming new features when the queue holds more than L_pre + 1 entries. Fixes and reverts skip the check.

**Priority when the lane is the bottleneck.**

1. Reverts and fixes for a red trunk.
2. Short-lane entries (docs, `ctl`, `blueprint`). Shortest job first, as Uber found (section 5.5).
3. Everything else by plan rank.

**Batching.** When the queue holds more than L_pre entries, test up to 3 as one speculative batch (bors-style). On failure split the batch in half. I propose this for phase 2. Batching complicates attribution and is not needed at the modelled load.

**Stacking.** A feature that depends on another in the plan DAG waits today for the merge. With stacking, the dependent entry's base is the earlier entry in the queue. It saves the wait. It also needs the queue to eject both on failure. Phase 3.

### 6.8 Quantitative model

**Variables.**

| Symbol | Meaning                                         | Value today | Source                                          |
| ------ | ----------------------------------------------- | ----------- | ----------------------------------------------- |
| N      | agents                                          | 4           | coordinator (not measured)                      |
| L      | lanes                                           | 3           | `.forgectl.yaml`                                |
| T      | mean run time per attempt                       | 15.5 min    | measured (mixture of lanes)                     |
| lambda | merges to trunk per hour                        | 2.5         | measured                                        |
| r      | probability a run is red for a non-stale reason | 0.27        | measured (36 of 134)                            |
| p      | probability a run is stale: 1 - e^(-lambda x T) | 0.47        | modelled, assumes random arrivals               |
| R      | runs per feature                                | 2.98        | measured; model gives 2.6                       |
| q      | queue wait per attempt                          | unknown     | not measured                                    |
| A      | agent work and hand-off per feature             | 49 min      | derived: 96-minute cycle minus 47 minutes of CI |

**Equations.** Success per attempt `s = (1 - p) x (1 - r)`. Runs per feature `R = 1 / s`. Lane time per feature `R x T`. Merge latency `R x T + q`. Throughput with N agents `N / (A + latency)`. The cycle today is `4 / 2.5 per hour = 96 minutes`, which is measured if N is 4. The CI part is `2.98 x 15.7 = 47 minutes`. The remainder, A = 49 minutes, includes both agent work and unlogged waiting.

**Scenarios.** Rows S1 to S4 add one change each. The mean run time T uses the measured lane mixture: 18 forced-full features at 23.3 minutes, 12 at 5.6, 4 at 1.6, 2 at 1.8, and 8 scoped at 8 minutes (assumed) after the trunk fix.

| Scenario                                                            | T min | p    | r    | R (model) | Latency min  | Lane-hours per feature | Throughput, N=4 | Max throughput on 2 pre-merge lanes |
| ------------------------------------------------------------------- | ----- | ---- | ---- | --------- | ------------ | ---------------------- | --------------- | ----------------------------------- |
| S0 today (R measured 2.98)                                          | 15.5  | 0.47 | 0.27 | 2.6       | 40 to 47     | 0.67 to 0.78           | 2.5 per hour    | 3 lanes: 3.8 to 4.5 per hour        |
| S1 trunk-ref fix                                                    | 12.7  | 0.41 | 0.27 | 2.3       | 30           | 0.49                   | 3.0             | 4.1                                 |
| S2 + flake retry and mute, infra auto-rerun, precheck               | 12.7  | 0.41 | 0.14 | 2.0       | 25           | 0.42                   | 3.2             | 4.8                                 |
| S3 + merge queue (no stale; ejection from a change ahead 7 percent) | 12.7  | 0    | 0.14 | 1.25      | 16 + 3 queue | 0.26                   | 3.5             | 7.5                                 |
| S4 + risk-tiered gate for tooling changes, scoped fast lane         | 8     | 0    | 0.14 | 1.25      | 10 + 3 queue | 0.17                   | 3.9             | 12                                  |

With N = 6 in S3 the model gives 5.3 features per hour. In S4 with N = 6 it gives 5.8 per hour and uses 1.0 lane-hour per hour plus the assurance lane. That fits inside three lanes.

**What is measured and what is assumed.**

| Number                                              | Status                                                                                                             |
| --------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------ |
| lambda 2.5, T 15.5, r 0.27, R 2.98, lane hours 35.1 | measured                                                                                                           |
| N = 4                                               | the coordinator's figure                                                                                           |
| Poisson arrival of merges                           | assumed (merges cluster, so p is probably a little lower)                                                          |
| p = 0.47 and R = 2.6 from the model                 | modelled. Measured R is 2.98. The gap of 0.4 runs is unexplained (same-sha reruns, lost runs, and correlated reds) |
| r after flake and infra fixes = 0.14                | assumed: removes the 13 flake, EAGAIN and report-path reds and 4 cheap-gate reds, 17 of 134                        |
| 8-minute scoped run                                 | assumed from the `ctl` lane's 5.6 minutes for 26 packages                                                          |
| 7 percent ejection rate in the queue                | assumed: r times the 0.5 entries expected ahead, rounded up                                                        |
| A = 49 minutes constant                             | derived, not measured. If A shrinks, throughput rises more.                                                        |
| Reviewer cost                                       | not modelled. It runs in parallel with Q3 and adds tokens, not latency.                                            |

**What the model says.** The queue is the largest single step. It takes R from 2.0 to 1.25 and removes the stale term. The trunk-ref fix and flake handling are prerequisites. They are cheap. The scoped lane (S4) halves latency again, but it depends on an owner decision about the forced-full rule (section 11). Throughput with four agents rises only 56 percent from S0 to S4, because the agent's own work (A) becomes the larger part. So the benefit shows first as shorter latency and fewer wasted lane hours. More throughput then needs more agents.

## 7. Responsibility split

### 7.1 Principle

- **The YAML declares what and in which order.** Step order, prompts, which steps are agent work and which are shell, branch conditions, retry limits, and which event a step waits on.
- **The binaries enforce invariants and own state.** workctl owns the loop and the agent. forgectl owns the plan, the queue, verdicts, and merges. flowd owns confinement, capacity, and the clock.
- **Scripts compute, binaries verify.** `ci/select-packages.sh` computes the selection. forgectl recomputes it from trunk and refuses a short record. The same rule applies to flake classification: the gate script reports a failing test, forgectl decides flaky or red.
- **An LLM decides only what a rule cannot.** Review and fix rounds are LLM work. Queueing, merging, retry counts, and classification of known failure classes are not.
- **The plan store is the only durable truth.** Queue entries, flake records, and verdicts live there. A process that dies loses nothing.

### 7.2 Split by concern

| Concern            | Workflow YAML (`ci/workctl-flows/*.yaml`) | workctl                                             | forgectl                                           | flowd                                     | `ci-gates.sh` and `ci/` selectors                     | Plan store                     |
| ------------------ | ----------------------------------------- | --------------------------------------------------- | -------------------------------------------------- | ----------------------------------------- | ----------------------------------------------------- | ------------------------------ |
| Step order         | Owns: steps, `goto`, `needs`              | Executes it                                         |                                                    |                                           |                                                       | Records executions             |
| Retries            | Declares `max_visits` per step            | Enforces the count, parks on exhaustion             | Owns CI retry classes (infra, flake)               |                                           | Reports failing tests in a stable format              |                                |
| Prompts            | Owns the text                             | Binds `{{feature.*}}`, CI digest                    |                                                    |                                           |                                                       |                                |
| CI selection       | Names the lane in the verify flow         |                                                     | Verifies the selection against trunk's selector    | Gives the run a trunk ref                 | Computes the selection                                | Stores the verified record     |
| Queueing           | Calls `queue-add --wait`                  | Waits on the event                                  | Owns the queue, the speculative tree, ejection     | Runs the lane jobs, enforces capacity     |                                                       | Holds entries, position, times |
| Merge protocol     |                                           |                                                     | Owns `merge-feature`, auto-rebase, push-pending    |                                           |                                                       | Records merge commit           |
| Review verdicts    | Declares the reviewer step and its vendor | Runs the reviewer, writes the verdict from its JSON | Stores the verdict, checks it against the sha      |                                           |                                                       | Holds verdict                  |
| Flake handling     |                                           |                                                     | Owns the registry, retry, mute, attribution        |                                           | Emits failing test ids; runs a single test on request | Holds registry records         |
| Claims             | Names no claim                            | Claims through forgectl                             | Owns leases                                        |                                           |                                                       | Holds claims                   |
| Timeouts           | Declares `timeout_minutes` per step       | Enforces per step                                   | Owns the queue timeout and lease                   | Enforces per job                          | Per-step timings, `::forge-gate::` markers            |                                |
| Assurance schedule | Defines `assure-trunk` flow               | Runs it                                             | Owns bisect, culprit evidence, queue yellow/paused | Owns the clock and the continuous trigger | `CI_FULL=1`                                           | Holds trunk status             |
| Release            | Defines `release` flow                    | Runs it                                             | `release-tag`, canary run command                  | Candidate instance for the canary         | `scripts/sandbox-gate.sh`, `check-release.sh`         | Holds tags and receipts        |
| Metrics            |                                           | Per-feature cost from the vendor JSON               | Run, queue, and lane metrics in `show-plan`        | Capacity and CPU time                     |                                                       | Stores them                    |

### 7.3 Illustrative flows

These are illustrative. They are not wired in. Keys marked `(new)` do not exist in ctl today. Section 8 lists the ctl work they need.

```yaml
# ci/workctl-flows/develop-feature.yaml (illustrative, routed)
name: develop-feature
steps:
  - id: build
    timeout_minutes: 60 # exists
    expect: json # exists
    output: report # exists, binds the report so the merge hold can fire
    prompt: |
      Feature {{feature.id}} on branch {{feature.branch}}.
      Problem: {{feature.problem}}
      Criteria: {{feature.criteria}}
      Test plan: {{feature.test_plan}}
      Touchpoints: {{feature.touchpoints}}
      CI status: {{feature.ci_status}}
      Blockers: {{feature.blockers}}
      Last CI failure, if any:
      {{feature.ci_output}}
      Implement only what the criteria require. Run the tests of the packages you touched.
      Do not run the full gate: the harness runs it. Commit. Do not push.
      Reply JSON: {"status": "DONE" or "BLOCKED", "commit": "...", "packages": [...], "unmet": [...], "reason": "..."}
    branches:
      - condition: .status == BLOCKED
        goto: blocked
    default: precheck

  - id: precheck
    run: ["bash scripts/ci-gates.sh fast"] # exists, sandboxed run step
    timeout_minutes: 10
    branches:
      - condition: failure()
        goto: fix
    default: verify

  - id: fix
    max_visits: 3 # (new) park the feature after three visits
    expect: json
    output: report
    prompt: |
      The last gate failed. Fix only what failed.
      {{feature.ci_output}}
      Blockers: {{feature.blockers}}
      Reply the same JSON as before.
    goto: precheck

  - id: verify
    prompt: "@skill:verify-feature" # exists: a routed flow may call a scheduled flow
    branches:
      - condition: .outcome == ejected # (new) outcome from the nested flow
        goto: fix
    default: done

  - id: blocked
    run: ["forgectl park {{feature.id}} --reason owner-decision"] # (new) command
  - id: done
    run: ["forgectl release-claim {{feature.id}}"]
```

```yaml
# ci/workctl-flows/verify-feature.yaml (illustrative, scheduled: needs, fan-out)
name: verify-feature
steps:
  - id: review
    vendor: reviewer # (new) per-step vendor
    readonly: true # (new) read-only checkout
    expect: json
    timeout_minutes: 10
    prompt: |
      You did not write this code. Judge the diff of {{feature.branch}} against the criteria
      and the test plan. Cite the criterion for any failure.
      Reply JSON: {"verdict": "pass" or "fail", "findings": [{"criterion": "...", "evidence": "..."}]}
    output: review
  - id: queue
    run: ["forgectl queue-add {{feature.id}} --wait --timeout 45m"] # (new) command and event wait
    timeout_minutes: 50
  - id: record
    needs: [review, queue]
    run: ["forgectl set-review {{feature.id}} --from-step review"] # (new) harness writes the verdict
```

```yaml
# ci/workctl-flows/assure-trunk.yaml (illustrative, scheduled by flowd; the A1 run itself is a CI profile)
name: assure-trunk
steps:
  - id: attribute
    run: ["forgectl ci-attribute --last-red trunk"] # (new)
  - id: bisect
    needs: [attribute]
    if: .class == real # (new binding)
    run: ["forgectl ci-bisect --last-red trunk --test-only"]
  - id: act
    needs: [bisect]
    run: ["forgectl ci-act --culprit-from bisect --mode issue"] # (new) 'issue' first, 'revert' later
```

Four YAML-only changes need no ctl work and can be done in week one: bind `{{feature.ci_status}}`, `{{feature.ci_output}}`, and `{{feature.blockers}}`; declare `output: report`; ask for a JSON reply; and add a `fix` step so that a failed `fast` gate goes back to the agent. The `run:` precheck exists today. The rest of the flows needs ctl work.

## 8. Proposed ctl improvements

Ranked by lane-hours saved per unit of effort. Effort is in agent-days of work in this loop: S is at most 2, M is about 5, L is 10 to 15. These sizes are my assumptions. The roadmap order in section 10 differs from this rank where a dependency requires it.

| Rank | Improvement                                                 | Lane hours saved per day (24 October)                     | Size   | Dependencies |
| ---- | ----------------------------------------------------------- | --------------------------------------------------------- | ------ | ------------ |
| 1    | I1 Selection that engages, and a loud fallback              | about 6 (assumed)                                         | S      | none         |
| 2    | I6 Merge queue with speculative trunk-tip builds            | up to 17.8                                                | L      | I1, I3, I4   |
| 3    | I5 Canary run before install                                | prevents 44 to 93 minute outages                          | S to M | none         |
| 4    | I3 Flake registry, per-test retry, mute                     | about 3 (assumed), plus delay                             | M      | I4           |
| 5    | I4 Infrastructure failure classes and auto-rerun            | about 0.5, plus coordinator time                          | S      | none         |
| 6    | I7 Independent review step                                  | none; quality                                             | M      | I8           |
| 7    | I8 Event waits, `max_visits`, step output binding           | idle time, unmeasured                                     | M      | none         |
| 8    | I9 Assurance lane: continuous trunk run, bisect, auto-issue | none pre-merge; protects trunk                            | M to L | I3, I6       |
| 9    | I10 Measure: CPU time, enqueue time, per-feature cost       | none directly; enables I11                                | S      | none         |
| 10   | I11 Parallel test execution (decide after I10)              | unknown; up to 11 minutes of 23 per full run if CPU-bound | M      | I10          |
| 11   | I12 Queue priority and shortest job first                   | small                                                     | S      | I6           |

### I1. Selection that engages, and a loud fallback

**Problem.** 0 of 115 runs were scoped. 27 hit "no trunk ref". Each fallback is silent in the result.
**Design.** Land `ci-selection-finds-trunk-in-private-clone` (resolve `origin/main`). Add: forgectl hands the trunk ref to the job as `CI_TRUNK`, not by script guess. When the selector falls back to every package, the report carries `selection.fallback: <reason>` and the `run-ci` result line says `selection=FALLBACK`.
**Owner.** The ref: flowd (private clone) and the script. The warning: forgectl.
**Acceptance.** A run in the private clone prints `testing N of M packages` with N < M for a one-crate change. A run with no trunk ref prints `selection=FALLBACK`. A defeat run removes the ref and expects the warning.
**Risk.** Low. A wrong ref narrows too far, which the existing verification catches.
**Size and dependencies.** S. None.

### I2. (YAML only) Bind CI output and a fix round

This is a change to `ci/workctl-flows/develop-feature.yaml`, not to ctl. It belongs in week one. Section 7.3 shows the shape.

### I3. Flake registry, per-test retry, and mute

**Problem.** 6 plan-matched flakes cost 1.5 lane hours, and 14 reruns on an already-tested sha cost 3.4. The fix today is one feature per flake after the run is lost. At least 8 distinct flakes in one week.
**Design.** `ci/write-test-report.py` already parses cargo's summaries. It adds the ids of failed tests. forgectl reruns each failed test alone, twice, in the same job (`cargo test <id> -- --exact`), before it calls the run red. A pass on rerun records a flaky pass in a registry in the plan store (`refs/forge/flakes/<test id>`), keyed by test id. The result line says `flaky: <ids>`. Policy from section 6.4 applies. A muted test's failure does not fail the lane and does not block merge. A report lists muted tests that failed.
**Owner.** forgectl (registry, policy, verdict). `ci-gates.sh` (emit ids, run one test). The plan store (records).
**Acceptance.** A test that fails once and passes on retry yields a green run with a `flaky` note and one registry record. Three flaky passes in 7 days mute it and file one plan feature. A defeat run with a test that always fails stays red. A muted test never counts as `executed` less than it should: `collected` and `executed` still count it.
**Risk.** Medium. Muting can hide a real regression that looks like a flake. Mitigation: a muted test still runs and the assurance lane fails on it (muted applies to the fast lane only).
**Size and dependencies.** M. I4.

### I4. Infrastructure failure classes and auto-rerun

**Problem.** EAGAIN (3 runs), report path (4), lost runs (3), OOM unrecorded. Each needed a human to read a log and decide. `ci-run-records-oom-kill-as-infrastructure-failure` covers OOM only.
**Design.** forgectl recognises a fixed set of classes from markers the gate already prints (`infrastructure failure: memory:`) and from conditions it observes (no `run_end`, no report, exit 137). It records `infra:<class>` on the result and reruns once without agent involvement. A second infra failure parks the run for the coordinator. This generalises the OOM feature.
**Owner.** forgectl.
**Acceptance.** Each class has a fixture log and a test. A defeat run with an unknown class stays a normal red.
**Risk.** Low. A class too broad would rerun real failures once. Cost: one run.
**Size and dependencies.** S. None.

### I5. Canary run before install

**Problem.** `install-release.sh` copies binaries onto `PATH` with no run under the new flowd. 0.14.0 broke every run for 44 minutes (93 to the root cause). There were seven ctl tags in five days (v0.9.0 to v0.14.0).
**Design.** A command `forgectl canary --bin-dir <dir>` starts a second flowd from `<dir>` on its own socket and state directory, runs one golden-branch CI run (a small fixed set: the `ctl` lane, the `blueprint` gate, one scoped crate, the report path) against trunk's head, and compares the verdict and the report with the installed flowd's run of the same sha. `scripts/install-release.sh` refuses without a canary receipt for the built commit, like the sandbox gate's receipt. The release flow's step R3 runs it.
**Owner.** forgectl (command, receipt). flowd (second instance, existing config flag). `ctl/scripts/` (refusal).
**Acceptance.** A binary with the 0.14.0 report-path defect fails the canary. A good binary passes. A defeat run skips the canary and install refuses.
**Risk.** Medium. It must not start a flowd by hand outside the tool, and must not remove live containers (the 10 October incident). The second flowd needs its own container labels.
**Size and dependencies.** S to M. None.

### I6. Merge queue with speculative trunk-tip builds

**Problem.** 50 green runs (17.8 lane hours) voided by catch-up merges. Merging is serial and manual.
**Design.** forgectl gains `queue-add <id> [--wait --timeout]`, `queue-show`, and `queue-remove`. An entry is the feature and its sha. A daemon thread inside flowd (or the existing `ci-enqueue` plan-store queue, which already publishes steps with ordered pushes) builds a speculative tree per entry: trunk plus the entries ahead plus this branch, as a merge commit under `refs/forge/queue/<n>`. The lane runs the scoped gate on that tree. Green and review `pass` means fast-forward trunk to that tree. A failure ejects the entry, rebuilds those behind, and notifies the entry's workctl with the failure digest. A change to the branch removes the entry. `queue-add` is idempotent on feature and sha. The window starts at 2 (the pre-merge lanes), as in Zuul's adaptive window, and grows after merges. `merge-feature` remains the single place that moves trunk. The push stays pending when the key fails.
**Owner.** forgectl (queue state, tree building, merge). flowd (capacity and run). workctl (waits on the event).
**Acceptance.** Three entries with independent changes merge in the time of the slowest. If entry 1 fails, entries 2 and 3 rebuild and merge without agent action. A trunk move outside the queue ejects the affected entries. `check-merge-ready` accepts a queue run as evidence for the sha it tested, so the "base is current trunk" rule holds by construction. A defeat run merges directly and is refused.
**Risk.** High. It changes the central rule of section 4. The speculative tree must be exactly what lands. Flaky failures eject entries and waste runs, which is why I3 comes first. Needs an owner decision (section 11).
**Size and dependencies.** L. I1, I3, I4.

### I7. Independent review step

**Problem.** No `workctl work` run sets a review verdict from a reading of the diff. The forgectl review is derived from CI facts. Subagents set it themselves.
**Design.** A per-step `vendor:` and `readonly: true` in the flow schema. workctl runs the reviewer in a separate sandbox with a read-only mount of the branch and no developer transcript, parses its JSON, and calls `forgectl set-review` itself (never the agent). forgectl refuses a `pass` set by the same agent id that claimed the feature.
**Owner.** workctl (step options, writing the verdict). forgectl (identity check).
**Acceptance.** A flow with a reviewer step yields a stored verdict whose agent id differs from the developer's. A reviewer `fail` with no cited criterion is treated as `pass` with a note, so noise cannot block. A defeat run where the developer sets its own verdict is refused.
**Risk.** Medium. Token cost and false failures. Start with advisory mode for two weeks and compare to human judgement.
**Size and dependencies.** M. I8.

### I8. Event waits, `max_visits`, and step output binding

**Problem.** Polling loops die silently. `develop-feature` cannot see CI results. There is no per-step visit limit.
**Design.** Add step keys: `wait: {event: queue|ci, timeout: 45m}`, `max_visits: N`, and `{{steps.<id>.output}}` bindings. A wait step resolves from a plan-store event (queue entry state). The implementation can poll the store inside workctl at 5-second intervals. The point is that the flow does not hold a shell loop, so a restart resumes at the wait. Timeouts end the step with `timed_out`, which exists as a conclusion.
**Owner.** workctl and the `flow` crate (schema, registration checks).
**Acceptance.** A killed workctl resumes at the wait. A step visited three times parks the feature. A defeat run with an unknown event is refused at `flow register`.
**Risk.** Low to medium. A schema change needs the registration checks and the docs.
**Size and dependencies.** M. None.

### I9. Assurance lane

**Problem.** `nightly-full` is the only backstop and has not run. Scoped fast-lane runs and muted flakes both need a net.
**Design.** A `trunk-full` profile that flowd triggers when trunk's head moves and no run is in flight. forgectl owns `ci-attribute`, `ci-bisect --test-only`, and `ci-act --mode issue|revert`. The queue states `yellow` and `paused` live in the plan store. The `act` step files a `consumer-findings` feature with the culprit.
**Owner.** flowd (trigger), forgectl (attribution, bisect, state), workflow YAML (`assure-trunk`).
**Acceptance.** An injected failing test on trunk produces a feature naming the culprit within one run plus the bisect. An injected flake produces a registry entry and no feature. A defeat run that never fixes the red pauses the queue after 60 minutes.
**Risk.** Medium. False culprits. `--mode revert` stays off until accuracy is known.
**Size and dependencies.** M to L. I3, I6.

### I10. Measure what we do not know

**Problem.** `cpu_time_usec` was empty in 131 of 131 records. No enqueue time. No tokens per feature.
**Design.** Read `cpu.stat` from the job's cgroup at the end of the run and write it to `ci_cost`. Write an `enqueue` record when forgectl accepts a run and when flowd starts it. workctl records `total_cost_usd` from the vendor JSON per feature.
**Owner.** flowd (cgroup), forgectl (records), workctl (cost).
**Acceptance.** `ci_cost.cpu_time_usec` is set. `forgectl ci` prints median queue wait.
**Risk.** Low.
**Size and dependencies.** S. None.

### I11. Parallel test execution

**Problem.** `cargo test` takes 1,103 s median and runs binaries serially. I do not know if the job is CPU-bound.
**Design.** Do nothing until I10 reports average CPU. If the average is under 2 of 4 cpus, tests wait on timers, ports, and docker, and a runner with process-level parallelism (nextest) or per-package sharding could help. If it is near 4, there is nothing to win without more cpus. The nextest archive-and-partition recipe needs `cargo-nextest` in the CI image and a report adapter in `ci/write-test-report.py`. The research gives no number I can trust for our case (section 5.9).
**Owner.** `ci/` scripts and the CI image. forgectl for the report.
**Acceptance.** A measured full run, same tests executed, shorter wall time.
**Risk.** Medium. The report format and the skip gates depend on cargo's output.
**Size and dependencies.** M. I10.

### I12. Queue priority

**Problem.** A 2-minute docs entry can wait behind a 23-minute full run.
**Design.** Order entries by lane class, then plan rank. Fixes and reverts first.
**Owner.** forgectl.
**Acceptance.** A docs entry added behind a full entry runs first when a slot opens.
**Risk.** Low. Starvation of full entries: cap the number of jump-aheads at 3.
**Size and dependencies.** S. I6.

## 9. Review of the existing ctl tasks

### 9.1 How I judged

Verdicts are against the paradigm in sections 6 to 8.

- **FIT**: the task is part of the paradigm or needed by it. Keep it as written.
- **IMPROVE**: the task is right in intent. Change its scope, or fold it into a proposal in section 8.
- **DISTRACT**: not wrong, but it does not move runs per feature, run time, flake cost, or merge latency. Not now.
- **MISGUIDED**: the premise is stale or the work is already done or duplicated.

I read each feature's problem text with `forgectl show-feature`. I did not read every diff. The groups are `consumer-findings` (114 children), `ci-first` (30), `ci-test-selection` (4), `loop-run-findings` (4), `stage-4-ci-tasks` (11), `repo` (12), and the archived `ctl-import` group. I list the features that touch ctl, workctl, forgectl, flowd, run-ci, `ci-`, merge-ready, set-branch, export-live, claims, or release, plus features that cost runs on 24 October. Older archived features that the paradigm builds on are grouped at the end.

### 9.2 Open and in-progress

| Feature                                             | State       | Verdict   | Reason                                                                                                                                                                                                                                            |
| --------------------------------------------------- | ----------- | --------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ci-selection-finds-trunk-in-private-clone`         | in progress | FIT       | This is I1. Scoped runs never engaged without it. Add the loud fallback and the `CI_TRUNK` hand-off.                                                                                                                                              |
| `flaky-workctl-transient-forge-failure-backoff`     | in progress | FIT       | A backoff test measured against wall-clock time cost a 29-minute run. Fix the test with an injected clock. Also seed the flake registry with it.                                                                                                  |
| `ci-run-records-oom-kill-as-infrastructure-failure` | specced     | IMPROVE   | Widen it into I4: every infrastructure failure class, with one automatic rerun. OOM alone is now a small share, since the page-cache guard.                                                                                                       |
| `run-ci-report-out-of-repo-root`                    | specced     | MISGUIDED | The coordinator found its criteria already satisfied by `run-ci-private-clone`. At the start of this report the main checkout was clean while runs were live. Run one `run-ci` to confirm, then set `wontfix`.                                    |
| `ci-merge-runs-select-by-symbol-graph`              | specced     | DISTRACT  | Level three of the selector. Level two has not engaged. Only 8 of 44 features could use any selection, and ctl-only changes already have a 5.6-minute lane. Reopen after the queue exists and the scoped-run share is measured.                   |
| `ci-image-wasm-toolchain-for-browser-tests`         | specced     | IMPROVE   | Right goal: 22 browser tests are silent in CI. Put them in the assurance lane's image and run them there, and in the fast lane only when wham or melt-ui is selected. A bigger image in every run costs lane time.                                |
| `monorepo-nightly-evals-and-release-publish`        | specced     | IMPROVE   | The premise is stale: ctl can now start a profile on a clock or a tag (`ci-scheduled-and-tag-triggered-runs`). Re-scope to wiring the profiles into the assurance lane. Live evals still need a model key and egress, which is an owner decision. |
| `platform-ci-on-flowd`                              | specced     | DISTRACT  | A Stage 4 product feature. Its problem text is one line and probably stale, since Platform's tests already run in this repository's lane. Not on the loop's path. Rewrite its criteria before anyone picks it.                                    |
| `platform-tasks-ci-acceptance`                      | specced     | DISTRACT  | Stage 4 product proof. Depends on `platform-ci-on-flowd`.                                                                                                                                                                                         |
| `ctl-ci-fastenv-backend`                            | specced     | DISTRACT  | A new CI isolation backend. It would put a second unproven runtime on the critical path while the lane still loses 68 percent of its hours to rework. It changes none of R, T, or queue wait.                                                     |
| `ctl-nested-containers-via-fastenv`                 | specced     | DISTRACT  | Same reason. The docker API proxy works today.                                                                                                                                                                                                    |
| `ctl-agent-sandbox-on-fastenv`                      | specced     | DISTRACT  | Agent sandbox migration. No effect on speed. The sandbox is a safety asset that works.                                                                                                                                                            |
| `ctl-agent-runtime-decision`                        | specced     | DISTRACT  | An owner decision whose subject is a migration this report defers.                                                                                                                                                                                |
| `ctl-registry-authorized-descriptors`               | specced     | DISTRACT  | An optimisation for FastEnv's registry reads. The lane's image pulls are not a measured cost.                                                                                                                                                     |
| `fastenv-docker-backend`                            | specced     | DISTRACT  | FastEnv work, not the loop.                                                                                                                                                                                                                       |
| `runtime-efficiency-bench`                          | specced     | DISTRACT  | Measures FastEnv cold start. The measurement we lack is CI CPU time (I10).                                                                                                                                                                        |
| `blueprint-tooling-to-bun-typescript`               | specced     | DISTRACT  | Saves a Python install in the image. The Blueprint gate costs 0.88 CI hours a day. A 1,000-line port is not a speed gain.                                                                                                                         |

### 9.3 Merged this week

| Feature                                                                                    | Cost on 24 Oct | Verdict | Reason                                                                                                                                                                                                                      |
| ------------------------------------------------------------------------------------------ | -------------- | ------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ci-merge-runs-select-by-package-graph`                                                    | 4 runs, 1.7 h  | FIT     | Level two of the selector and the nightly backstop. Needs I1 to matter. Follow-up: make the forced-full rule an owner decision (section 11).                                                                                |
| `ci-selection-verified-and-shown-by-forgectl`                                              | 10 runs, 3.8 h | FIT     | It is the "script computes, binary verifies" invariant. Most of its 10 runs were stale greens, flakes, and the report-path defect. Few were its own defects.                                                                |
| `ci-green-survives-docs-only-trunk-merge`                                                  | 2 runs, 0.6 h  | IMPROVE | Keep for documents. For code, the queue replaces the rule. Only 1 of 50 voided greens was documents-only.                                                                                                                   |
| `ctl-no-change-ci-skip`                                                                    | 4 runs, 0.3 h  | FIT     | Small and correct.                                                                                                                                                                                                          |
| `ctl-docker-image-retention`                                                               | 7 runs, 2.0 h  | FIT     | Disk is at 94 percent on the root volume. 2 of its 7 runs were red on the AddrInUse and store-lock flakes. The rest were stale greens. The registry and the queue would absorb both.                                        |
| `ctl-test-container-cleanup`, `ctl-test-container-sweep`                                   | 2 and 3 runs   | FIT     | Leaked containers eat lane capacity.                                                                                                                                                                                        |
| `workctl-restart-reclaims-dead-instance-claims`                                            | 4 runs, 0.4 h  | FIT     | A claim named by process id removes a class of idle time.                                                                                                                                                                   |
| `workctl-clean-stop-and-cleanup`                                                           | 2 runs         | FIT     | SIGTERM no longer leaves an agent editing a worktree.                                                                                                                                                                       |
| `workctl-round-outcomes-honest`                                                            | 2 runs         | FIT     | The CI digest is what lets a fix round learn. The flow YAML must bind it (week one).                                                                                                                                        |
| `export-live-ci-run`                                                                       | 7 runs, 2.3 h  | IMPROVE | A live status is the start of queue visibility. Extend it with enqueue time and position (I10, I6).                                                                                                                         |
| `forgectl-ci-shows-progress-cheapest-first`                                                | 5 runs, 1.1 h  | FIT     | Its gate markers made this report possible.                                                                                                                                                                                 |
| `ci-gate-stdout-eagain-kills-full-runs`                                                    | 1 run          | FIT     | Removes a harness flake that looked like test failure.                                                                                                                                                                      |
| `flaky-ci-tests-addrinuse-and-store-lock`                                                  | 5 runs, 2.2 h  | IMPROVE | Keep the root-cause fix. Stop filing one feature per flake. File one registry entry (I3) and let the fix feature hang off it.                                                                                               |
| `flaky-ci-tests-cdp-timeout-and-watchdog-timing`                                           | 1 run          | IMPROVE | Same.                                                                                                                                                                                                                       |
| `melt-runtime-retarget-test-etxtbsy-flake`                                                 | 2 runs, 0.5 h  | IMPROVE | Same.                                                                                                                                                                                                                       |
| `melt-telemetry-collector-test-races-scheduled-prune`                                      | 1 run          | IMPROVE | Same.                                                                                                                                                                                                                       |
| `wham-cdp-runner-timeouts-under-load`                                                      | 4 runs, 1.4 h  | IMPROVE | Hard-coded 2 to 5 second waits. Same registry treatment. Also, load from agents sharing the host is a cause: measure it (I10).                                                                                              |
| `ci-load-sensitive-tests`                                                                  | earlier        | IMPROVE | The earliest instance of the same pattern, on 14 October. It shows the policy "fix each flake" has run for ten days without ending the class.                                                                               |
| `run-ci-private-clone`                                                                     | 5 runs, 0.5 h  | FIT     | Run isolation is correct. It exposed two real defects. The lesson is the canary (I5).                                                                                                                                       |
| `ci-report-path-outside-private-clone`, `flowd-translates-report-path-under-private-clone` | 1 run each     | FIT     | Quick unblock, then root cause. Good practice. Filing both was right.                                                                                                                                                       |
| `set-branch-validates-sha`                                                                 | 1 run          | FIT     | Prevents a bad record from a bad argument.                                                                                                                                                                                  |
| `merge-ready-reasons-agree`                                                                | 6 runs, 0.4 h  | FIT     | Two commands disagreeing about readiness wastes agent time. Most of its runs were the EAGAIN defect.                                                                                                                        |
| `run-ci-refuses-dirty-worktree`                                                            | 4 runs, 0.9 h  | FIT     | Stops a verdict credited to a commit that lacks the tested files. Its cost was the pyc fallout and a flake.                                                                                                                 |
| `untrack-ci-pycache`                                                                       | 1 run          | FIT     | The fallout of the line above.                                                                                                                                                                                              |
| `ci-lane-memory-peak-near-limit`                                                           | 8 runs, 3.0 h  | IMPROVE | The cause was a measurement (`docker stats` counts page cache). The guard is a workaround that runs a Python process in every run. Replace it with a working-set measurement in forgectl, then delete `ci/memory-guard.py`. |
| `ctl-lane-coverage`                                                                        | 4 runs, 2.1 h  | FIT     | Fewer tests on the not-run list is the right direction.                                                                                                                                                                     |
| `ctl-release-due-not-a-claim-gate`                                                         | n/a            | FIT     | A due tag no longer blocks every claim.                                                                                                                                                                                     |
| `ctl-release-scripts-ignore-target-dir`                                                    | 1 run          | FIT     | Release scripts must work without environment tricks.                                                                                                                                                                       |
| `workctl-merges-features-its-agent-reports-incomplete`                                     | n/a            | FIT     | A merge hold on the agent's own report. It needs `output: report` in the flow to fire (YAML change).                                                                                                                        |
| `workctl-merges-trunk-before-sync`                                                         | n/a            | IMPROVE | The queue's auto-rebase replaces it for the normal case.                                                                                                                                                                    |
| `ci-scheduled-and-tag-triggered-runs`                                                      | n/a            | FIT     | The mechanism for the assurance lane.                                                                                                                                                                                       |
| `forgectl-ci-cancel-command`                                                               | n/a            | FIT     | Needed to cancel a run whose tree the queue has replaced.                                                                                                                                                                   |
| `monorepo-ci-under-10-min`                                                                 | n/a            | IMPROVE | The goal is unmet: the median green full run is 23 minutes. Restate it per lane: pre-merge scoped run under 10 minutes, full assurance run under 25.                                                                        |
| `ctl-retire-monorepo-development-flow`                                                     | n/a            | IMPROVE | One flow was right. The one-step flow lost the retry bindings and the report. Restore both in the YAML (week one).                                                                                                          |
| `ctl-import-ci-lane`, `ctl-import-plan-store`                                              | n/a            | FIT     | One plan and one lane. The `ctl` profile is the fastest lane we have.                                                                                                                                                       |

### 9.4 Archived features that the paradigm builds on

All FIT: `monorepo-ci-rustc-cache-proof`, `ci-uses-host-compile-store` (97.1 percent cache hit rate), `monorepo-ci-docker-proxy`, `ci-no-nested-containers`, `ci-entrypoint-never-root` (unprivileged lane), `ci-require-test-evidence` and `ci-report-counts-skips` (no silent skip), `flowd-stale-executor-refused` (the model for the canary), `workctl-reasks-for-missing-json-verdict`, `workctl-run-skips-parked-top-pick`, `merge-feature-checks-merged-tree`, and `merge-lands-without-push-credential`.

### 9.5 Counts

| Verdict   | Count |
| --------- | ----- |
| FIT       | 28    |
| IMPROVE   | 15    |
| DISTRACT  | 11    |
| MISGUIDED | 1     |

Counts are rows in sections 9.2 and 9.3, where a row naming two features counts as two. Section 9.4 is not counted.

What the review says. The harness-defect work this week was mostly right. The pattern that cost the most was fixing one flake per feature. The distractions are the FastEnv runtime features in `stage-4-ci-tasks`: they are real work for the product, and they do not change the loop's speed.

## 10. A sequenced roadmap

### 10.1 Metrics

| Metric                                                      | Baseline (24 October)  | Where it comes from                                         |
| ----------------------------------------------------------- | ---------------------- | ----------------------------------------------------------- |
| M1. Median wall time from DONE (last commit) to merged      | not measured           | commit time to merge time, from git; `workctl` records DONE |
| M2. CI lane hours per merged feature                        | 0.80 (35.1 / 44)       | `measure_ci.py`                                             |
| M3. Runs per feature                                        | 2.98                   | `measure_ci.py`                                             |
| M4. Red-run rate                                            | 27 percent (36 of 134) | `measure_ci.py`                                             |
| M5. Stale-green rate (greens followed by a trunk merge run) | 51 percent (50 of 98)  | `stale_cause.py`                                            |
| M6. Selection fallbacks                                     | 27 of 115 (23 percent) | `measure_ci.py` ("why full")                                |
| M7. Scoped share of runs                                    | 0 percent              | `measure_ci.py`                                             |
| M8. Flaky reds without a registry entry                     | about 6 per day        | log reading                                                 |
| M9. Median queue wait                                       | not measured           | I10                                                         |
| M10. Time from a trunk red to a culprit or a revert         | not measured           | I9                                                          |

M1 needs a definition. Use the author time of the last commit on the branch as DONE and the merge commit time as merged.

### 10.2 Week one: stop the bleeding

No new agents. Keep N at 4. Work in this order.

| Step | Change                                                                                                                                   | Kind             | Exit criterion                                                                      |
| ---- | ---------------------------------------------------------------------------------------------------------------------------------------- | ---------------- | ----------------------------------------------------------------------------------- |
| 1    | Merge `ci-selection-finds-trunk-in-private-clone`. Run one scoped feature end to end.                                                    | existing feature | A one-crate change prints `testing N of M` with N < M. M6 falls to under 5 percent. |
| 2    | Rewrite `develop-feature.yaml` (section 7.3): bind CI output and blockers, JSON report, a `fix` step.                                    | YAML only        | A failed gate leads to a second round whose prompt holds the failure text.          |
| 3    | Release rule: after any ctl install, hold agents, run a `ctl`-lane run and a docs run under the new flowd, release agents only on green. | process, then I5 | No outage longer than one run after an install.                                     |
| 4    | I4: infrastructure classes with one auto-rerun.                                                                                          | ctl              | A fixture of each class passes. M4 falls.                                           |
| 5    | I3 phase 1: per-test rerun and `flaky:` on the result. Registry record only; no mute yet.                                                | ctl              | The next flake yields a green run with a note and one record.                       |
| 6    | I10: record CPU time and enqueue time.                                                                                                   | ctl              | `cpu_time_usec` set in new `ci_cost` records.                                       |
| 7    | Stop filing a feature per flake. File a registry entry.                                                                                  | process          | Plan shows no new `flaky-*` feature without a registry id.                          |

Targets at the end of week one (assumed, to be checked against M2 to M7): runs per feature 2.3 or less, red-run rate 20 percent or less, no fallback.

### 10.3 Medium term: weeks two to six

| Step | Change                                                                                                                                | Exit criterion                                                         |
| ---- | ------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------- |
| 8    | I8: event waits, `max_visits`, output binding.                                                                                        | A killed `workctl run` resumes at a wait. No polling loop in the flow. |
| 9    | I6 phase A: a single-slot queue (depth 1). It builds the speculative tree and runs the scoped gate. The coordinator no longer merges. | M5 falls to under 10 percent. M3 at 1.6 or less.                       |
| 10   | I6 phase B: depth 2 (the two pre-merge lanes), ejection and rebuild, I12 priority.                                                    | M1 median under 20 minutes. M2 at 0.35 or less.                        |
| 11   | I7: reviewer in advisory mode for two weeks, then blocking on a cited failure.                                                        | Reviewer agent id differs from the developer's on every merge.         |
| 12   | I3 phase 2: mute policy and registry feature filing.                                                                                  | No red caused by a muted test.                                         |
| 13   | Raise N to 6 if M3 is under 1.5 and M9 is under 5 minutes.                                                                            | Throughput up, M1 not worse.                                           |

### 10.4 Assurance lane: weeks four to eight

| Step | Change                                                                                | Exit criterion                                                      |
| ---- | ------------------------------------------------------------------------------------- | ------------------------------------------------------------------- |
| 14   | Verify the first `nightly-full` run and its result in the log.                        | A `nightly-full` record exists. Failures are listed in `show-plan`. |
| 15   | I9: continuous `trunk-full` run, attribution, bisect on the failing test, auto-issue. | An injected failure yields a feature naming the culprit.            |
| 16   | Queue states `yellow` and `paused`.                                                   | A red with no culprit after 60 minutes pauses the queue.            |
| 17   | I5 in full: the canary receipt as an install precondition.                            | A binary with a planted report-path defect fails the canary.        |
| 18   | I11 if I10 shows CPU headroom. Move the 22 browser tests into the assurance image.    | Full run under 15 minutes, or a recorded reason it cannot be.       |
| 19   | Auto-revert only after four weeks of culprit data under 1 percent wrong.              | Recorded accuracy.                                                  |

## 11. Risks, open decisions, and what was not measured

### 11.1 Proposals are not decisions

**Nothing in this report is a decision.** The strategy document is the record. The edits below would record each proposal. I have not made any of them.

| Edit | Where in `docs/engineering-strategy.md`                                           | What it would say                                                                                                                                                                                                         |
| ---- | --------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| E1   | Section 4, "How the loop runs CI", first bullet                                   | Replace "A run counts only if its base is the current trunk at merge time" with "A run counts if it tested the tree that lands: the branch, or the queue's speculative tree of trunk, the entries ahead, and the branch". |
| E2   | Section 4, new subsection "The merge queue" after "Package-scoped merge runs"     | The queue's rules from 6.4: speculative trees, ejection, auto-rebase, rerun table, idempotency, window size, priority.                                                                                                    |
| E3   | Section 4, "Rules that keep the loop honest"                                      | Add: a flake is a registry entry, not an incident; muting never skips; an infrastructure failure reruns once and is counted apart; no ctl install without a canary receipt.                                               |
| E4   | Section 4, "Roles"                                                                | The queue merges. The coordinator does not hand-merge. A reviewer agent is independent. State who may set a review verdict.                                                                                               |
| E5   | Section 4, new subsection "The assurance lane"                                    | Continuous full run on trunk, nightly floor, attribution, bisect, yellow and paused states, revert policy and its precondition.                                                                                           |
| E6   | Section 4, "Package-scoped merge runs"                                            | The forced-full rule decision (OD-2), the loud fallback, and the verified `CI_TRUNK` hand-off.                                                                                                                            |
| E7   | Section 3, "One development flow for the monorepo loop", "What retiring it costs" | Record that the bindings and the report are restored, and the two new flows `verify-feature` and `assure-trunk`.                                                                                                          |
| E8   | Section 5, "Running the loop unattended"                                          | Agent count N and the rule for raising it; lane split (2 pre-merge, 1 assurance); backpressure; the post-install hold until the canary exists.                                                                            |
| E9   | `.forgectl.yaml` and `ctl/AGENTS.md`, "The release cycle"                         | The canary step (R3) and the receipt that `install-release.sh` checks.                                                                                                                                                    |
| E10  | The plan                                                                          | Features for I1, I3, I4, I5, I6, I7, I8, I9, I10, I11, I12 in group `consumer-findings`, and the verdicts in section 9 recorded as `wontfix` or re-scoped specs.                                                          |

### 11.2 Open decisions for the owner

| Id    | Decision                                                                   | Recommendation                                                                                                                                                                                                             |
| ----- | -------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| OD-1  | Adopt a forgectl merge queue and change the "base is current trunk" rule   | Yes. Build in phases (steps 9, 10). Keep the old rule until phase A passes its exit criterion.                                                                                                                             |
| OD-2  | Narrow the forced-full rule for `ci/` and `scripts/` changes               | Yes, after the assurance lane runs continuously. Keep it for `ci/Dockerfile`, `Cargo.lock`, `Cargo.toml`, `.forgectl.yaml`, `ci-gates.sh`. Let other tooling files run `fast`, their own selftests, and a fixed smoke set. |
| OD-3  | Auto-revert on a red trunk                                                 | Not yet. File a P0 feature and mark the queue yellow. Revisit after four weeks of recorded culprit accuracy.                                                                                                               |
| OD-4  | The mute rule: 3 flaky passes in 7 days                                    | Yes, with a feature filed once per muted test and the assurance lane still failing on it.                                                                                                                                  |
| OD-5  | The agent count                                                            | Four until runs per feature are under 1.5, then six. Do not go above eight.                                                                                                                                                |
| OD-6  | Reviewer vendor, model, and token budget                                   | Same vendor, separate session, read-only, advisory for two weeks, then blocking on a cited criterion. Record cost per review.                                                                                              |
| OD-7  | Lane split and `max_concurrent`                                            | Two pre-merge slots and one assurance slot. Do not raise the cap to 4 until I10 shows CPU contention between agents and CI is not the cause of load flakes.                                                                |
| OD-8  | Nightly live evals and the model key                                       | Keep as already open. Out of scope for the loop's speed.                                                                                                                                                                   |
| OD-9  | Who merges                                                                 | The queue. The coordinator watches M1 to M10 and takes owner decisions.                                                                                                                                                    |
| OD-10 | Defer FastEnv runtime features in `stage-4-ci-tasks` until M3 is under 1.5 | Yes. They are valid product work. They add risk to the critical path now.                                                                                                                                                  |

### 11.3 Risks

| Risk                                                        | Likelihood     | Effect                                | Mitigation                                                                    |
| ----------------------------------------------------------- | -------------- | ------------------------------------- | ----------------------------------------------------------------------------- |
| The queue ejects entries for flakes and wastes runs         | High before I3 | Longer latency than today             | Ship I3 and I4 first (steps 4, 5, 12)                                         |
| A muted test hides a real regression                        | Medium         | Bad code lands                        | Muted tests still run. The assurance lane fails on them.                      |
| The reviewer produces noise and blocks good work            | Medium         | Delay and token cost                  | Advisory for two weeks. A `fail` must cite a criterion.                       |
| The scoped lane misses a break                              | Medium         | A red trunk                           | Verified selection, continuous assurance run, yellow state                    |
| Auto-bisect blames the wrong change                         | Medium         | A wrong revert                        | Revert is off for four weeks. Rerun before blame (Google flake-aware result). |
| The canary starts a second flowd that kills live containers | Low            | Lost runs (it happened on 10 October) | Own container labels, own socket, own state directory, a test with a live run |
| The model is wrong about queue behaviour                    | Medium         | Over-optimism                         | Re-measure M1 to M5 after each phase                                          |
| Agents and CI share a host                                  | Medium         | Load flakes and slow runs             | I10 first. Consider capping agent sandbox cpus                                |
| More agents raise token cost                                | Medium         | Cost                                  | Record cost per feature (I10). Stay at N = 4 until R is under 1.5.            |

### 11.4 What this report did not measure

- Agent work time before the first commit, and tool calls per feature. The 40 to 130 call figure is the coordinator's.
- Queue time and image build time. Both occur before `run_start`.
- CPU use of a run. `cpu_time_usec` was never recorded.
- Tokens and dollars per feature.
- Why each green run was followed by a catch-up merge. Some may have been needed for real conflicts.
- A normal day. 24 October was heavy on CI tooling, which inflates the forced-full share.
- Red-run causes beyond reading test and step names.
- Whether the first `nightly-full` run works. It has not occurred.
- Whether nextest or another runner would be faster here.
- Reviewer quality and cost.
- Everything marked unverified in section 5 and Appendix B.

## Appendix A. The measurement scripts

All scripts are read-only. They read the CI logs under `~/.local/state/forgectl/monorepo/logs/ci/` and the git history. They write nothing except the optional CSV. Run them with `python3 -I` and a `TMPDIR` on a disk with space (the root disk was at 94 percent). The text below is the source.

### A.1 How to re-run

```sh
export TMPDIR=/drive2/home/lucas/tmp
cd <directory holding the scripts>
python3 -I measure_ci.py --git <monorepo checkout> --csv runs.csv          # the trace in section 2
python3 -I measure_ci.py --days 2026/10/19 2026/10/20 2026/10/21           # another range
python3 -I stale_cause.py <monorepo checkout>                              # sections 2.2 and 3.3
python3 -I disjoint.py <monorepo checkout>                                 # section 3.3
python3 -I scope_what_if.py <monorepo checkout> "2026-10-24 00:00:00 +0000" x   # section 3.2
python3 -I classify.py                                                     # section 3.3, red causes
```

`scope_what_if.py` needs a date string that git parses as a time. A bare date was read as a time of day and returned nothing. The numbers in this report come from the logs of 24 October 2026. A later run over the same day gives the same numbers. A run over a later day gives that day's.

### A.2 `measure_ci.py`: runs, gates, lane occupancy, cache, agent tail

```python
#!/usr/bin/env python3
"""Measure forgectl CI runs from the per-run jsonl logs.

usage: measure_ci.py [--days 2026/10/24 ...] [--logs DIR] [--git REPO] [--csv OUT]
Reads <logs>/<day>/<run>.jsonl. Records used: run_start, run_end, gate_end,
rustc_cache, stdout (the 'affected packages' lines). Prints plain tables.
"""
import argparse, collections, glob, json, os, re, statistics, subprocess, sys

ap = argparse.ArgumentParser()
ap.add_argument("--logs", default=os.path.expanduser("~/.local/state/forgectl/monorepo/logs/ci"))
ap.add_argument("--days", nargs="+", default=["2026/10/24"])
ap.add_argument("--git", help="repo path: add agent wall time from git (first branch commit to merge commit)")
ap.add_argument("--csv", help="write one row per run to this file")
a = ap.parse_args()

runs = []
for day in a.days:
    for f in sorted(glob.glob(f"{a.logs}/{day}/*.jsonl")):
        r = dict(sha=None, file=os.path.basename(f), gates={}, mode=None, why=None, n_sel=None, n_all=None,
                 start=None, end=None, green=None, profile=None, hits=0, misses=0, peak=None, last=0)
        for line in open(f):
            try: d = json.loads(line)
            except ValueError: continue
            k = d.get("kind"); r["last"] = d.get("ts", r["last"])
            if k == "run_start":
                r.update(sha=d.get("sha"), start=d["ts"], feature=d["feature"], run=d["run"], profile=d.get("profile"))
            elif k == "run_end":
                r.update(end=d["ts"], green=d["green"], dur=d["duration_secs"], profile=d.get("profile"),
                         peak=d.get("peak_memory_bytes"), limit=d.get("memory_limit_bytes"))
            elif k == "gate_end":
                r["gates"][d["gate"]] = r["gates"].get(d["gate"], 0) + d["duration_secs"]
            elif k == "rustc_cache":
                r["hits"] += d.get("hits", 0); r["misses"] += d.get("misses", 0)
            elif k == "stdout":
                t = d["line"]
                m = re.match(r"testing (\d+) of (\d+) packages", t)
                if m: r["n_sel"], r["n_all"] = int(m[1]), int(m[2])
                if t.startswith("full run: "): r["why"] = t[10:90]
        if r["start"] is None: continue
        if r["end"] is None:  # no run_end: the run was lost or cancelled
            r["dur"] = max(0, r["last"] - r["start"]); r["green"] = None
        r["finish"] = r["start"] + r["dur"]
        r["full"] = r["n_sel"] is not None and r["n_sel"] == r["n_all"]
        runs.append(r)

H = lambda s: s / 3600
feats = collections.defaultdict(list)
for r in runs: feats[r["feature"]].append(r)
red = [r for r in runs if r["green"] is not True]
print(f"runs {len(runs)}  features {len(feats)}  runs/feature {len(runs)/len(feats):.2f}")
print(f"green {sum(r['green'] is True for r in runs)}  red {sum(r['green'] is False for r in runs)}  no run_end {sum(r['green'] is None for r in runs)}")
print(f"CI hours {H(sum(r['dur'] for r in runs)):.1f}  on red or unfinished {H(sum(r['dur'] for r in red)):.1f}")
last = {f: max(rs, key=lambda r: r["start"]) for f, rs in feats.items()}
need = [r for r in last.values() if r["green"]]
print(f"final green run of each feature: {len(need)} runs, {H(sum(r['dur'] for r in need)):.1f} h; "
      f"all other runs (rework): {H(sum(r['dur'] for r in runs) - sum(r['dur'] for r in need)):.1f} h")
sup = [r for f, rs in feats.items() for r in sorted(rs, key=lambda r: r["start"])[:-1] if r["green"]]
print(f"green runs followed by another run of the same feature: {len(sup)}, {H(sum(r['dur'] for r in sup)):.1f} h (upper bound on stale-green cost)")
print("profiles:", dict(collections.Counter(r["profile"] for r in runs)))
cg = [r for r in runs if r["n_all"]]
print(f"runs with a package-selection line: {len(cg)}; full: {sum(r['full'] for r in cg)}; scoped: {sum(not r['full'] for r in cg)}")
print("why full:", collections.Counter((r['why'] or '')[:60] for r in cg if r['full']).most_common(4))
ok = [r["dur"] for r in runs if r["green"] and r["profile"] in (None, "", "full") and r["full"]]
if ok: print(f"green full-run duration s: median {statistics.median(ok):.0f} min {min(ok)} max {max(ok)} n {len(ok)}")

print("\n== per feature (ci_h = CI hours, span_h = first start to last finish)")
print(f"{'feature':62} runs red ci_h span_h")
rows = []
for f, rs in feats.items():
    ci = H(sum(r["dur"] for r in rs)); span = H(max(r["finish"] for r in rs) - min(r["start"] for r in rs))
    rows.append((ci, f, len(rs), sum(r["green"] is not True for r in rs), span))
for ci, f, n, nr, sp in sorted(rows, reverse=True)[:15]: print(f"{f[:62]:62} {n:4} {nr:3} {ci:4.1f} {sp:6.1f}")

print("\n== lane occupancy (share of wall time with k runs in flight, between first start and last finish)")
ev = sorted([(r["start"], 1) for r in runs] + [(r["finish"], -1) for r in runs])
occ, cur, prev = collections.Counter(), 0, ev[0][0]
for t, dlt in ev:
    occ[cur] += t - prev; prev = t; cur += dlt
tot = sum(occ.values())
for k in sorted(occ): print(f"  {k} in flight: {H(occ[k]):5.1f} h  {100*occ[k]/tot:4.1f}%")

print("\n== gate time (seconds) over runs that reached the gate: n, median, p90, total hours")
g = collections.defaultdict(list)
for r in runs:
    for n, s in r["gates"].items(): g[n].append(s)
print(f"  {'gate':32} n   med  p90  total_h")
for n, v in sorted(g.items(), key=lambda kv: -sum(kv[1]))[:14]:
    v = sorted(v); print(f"  {n[:30]:32}{len(v):3} {statistics.median(v):5.0f} {v[int(.9*(len(v)-1))]:4.0f}  {H(sum(v)):6.2f}")

cr = [r for r in runs if r["hits"] + r["misses"]]
if cr:
    h, m = sum(r["hits"] for r in cr), sum(r["misses"] for r in cr)
    print(f"\n== rustc cache: hits {h} misses {m} hit rate {100*h/(h+m):.1f}% over {len(cr)} runs")
pk = [r["peak"] / r["limit"] for r in runs if r.get("peak") and r.get("limit")]
if pk: print(f"== peak memory / limit: median {statistics.median(pk):.2f} max {max(pk):.2f} over {len(pk)} runs")

if a.git:
    print("\n== agent wall time (git): first commit on the branch to the merge commit, hours")
    out = subprocess.run(["git", "-C", a.git, "log", "main", "--merges", "--since=2026-10-23", "--format=%H %P|%ct|%s"],
                         capture_output=True, text=True).stdout.splitlines()
    for l in out:
        head, ct, subj = l.split("|", 2)
        if not subj.startswith("merge: "): continue
        f = subj[7:].strip(); hs = head.split()
        if f not in feats or len(hs) < 3: continue
        first = subprocess.run(["git", "-C", a.git, "log", f"{hs[1]}..{hs[2]}", "--format=%ct"], capture_output=True, text=True).stdout.split()
        if first:
            wall = H(int(ct) - int(min(first, key=int)))
            ci = H(sum(r["dur"] for r in feats[f]))
            print(f"  {f[:60]:60} wall {wall:5.1f} ci {ci:4.1f} runs {len(feats[f])} ci/wall {100*ci/wall if wall else 0:3.0f}%")
if a.git:
    lag = []
    for r in runs:
        ct = subprocess.run(["git", "-C", a.git, "show", "-s", "--format=%ct", r["sha"] or "HEAD"], capture_output=True, text=True).stdout.strip()
        if ct and r["sha"]: lag.append(r["start"] - int(ct))
    lag = sorted(x for x in lag if 0 <= x < 6 * 3600)
    if lag: print(f"\n== commit time to run_start (queue + sync + agent hand-off), s: n {len(lag)} median {statistics.median(lag):.0f} p90 {lag[int(.9*(len(lag)-1))]} (merge commits make some of these small or odd)")
if a.csv:
    with open(a.csv, "w") as fh:
        fh.write("run,feature,start,dur,green,profile,selected,all\n")
        for r in runs: fh.write(f"{r['run']},{r['feature']},{r['start']},{r['dur']},{r['green']},{r['profile']},{r['n_sel']},{r['n_all']}\n")
```

### A.3 `stale_cause.py`: what followed each green run

```python
#!/usr/bin/env python3
"""For each green run followed by a run on a different sha: was the next sha a merge commit (catch-up with trunk)
or an ordinary commit? usage: stale_cause.py REPO [day]"""
import glob, json, os, subprocess, sys, collections
repo = sys.argv[1]; day = sys.argv[2] if len(sys.argv) > 2 else "2026/10/24"
base = os.path.expanduser(f"~/.local/state/forgectl/monorepo/logs/ci/{day}/")
by = collections.defaultdict(list)
for f in sorted(glob.glob(base + "*.jsonl")):
    s = e = None
    for l in open(f):
        d = json.loads(l)
        if d["kind"] == "run_start": s = d
        if d["kind"] == "run_end": e = d
    if s: by[s["feature"]].append((s["sha"], e["green"] if e else None, e["duration_secs"] if e else 0))
parents = lambda sha: subprocess.run(["git", "-C", repo, "show", "-s", "--format=%P", sha], capture_output=True, text=True).stdout.split()
c = collections.Counter(); hrs = collections.Counter()
for feat, rs in by.items():
    for i, (sha, g, d) in enumerate(rs[:-1]):
        nxt = rs[i + 1][0]
        if not g or nxt == sha: continue
        kind = "next sha is a merge (trunk catch-up)" if len(parents(nxt)) > 1 else "next sha is an ordinary commit"
        c[kind] += 1; hrs[kind] += d / 3600
same = sum(1 for rs in by.values() for i, (sha, g, d) in enumerate(rs) if sha in [x[0] for x in rs[:i]])
samehrs = sum(d / 3600 for rs in by.values() for i, (sha, g, d) in enumerate(rs) if sha in [x[0] for x in rs[:i]])
print(f"{same} runs were on a sha an earlier run had already tested: {samehrs:.1f} h")
for k in c: print(f"{c[k]:3} green runs, {hrs[k]:.1f} h: {k}")
```

### A.4 `disjoint.py`: did the trunk delta reach the feature

```python
#!/usr/bin/env python3
"""How many trunk catch-up merges that voided a green run changed nothing the feature's own change can reach?
Approximation at product (top-level directory) granularity, and 'shared' paths (ci/, scripts/, Cargo.*, .forgectl.yaml) count as reaching everything.
usage: disjoint.py REPO [day]"""
import glob, json, os, subprocess, sys, collections, re
repo = sys.argv[1]; day = sys.argv[2] if len(sys.argv) > 2 else "2026/10/24"
base = os.path.expanduser(f"~/.local/state/forgectl/monorepo/logs/ci/{day}/")
g = lambda *a: subprocess.run(["git", "-C", repo, *a], capture_output=True, text=True).stdout.split("\n")
SHARED = re.compile(r"^(ci/|scripts/|\.forgectl\.yaml$|Cargo\.(lock|toml)$|tests/|docs/)")
def tops(files):
    t = set()
    for f in files:
        if not f: continue
        t.add("SHARED" if SHARED.match(f) and not f.startswith("docs/") else f.split("/")[0])
    return t
by = collections.defaultdict(list)
for f in sorted(glob.glob(base + "*.jsonl")):
    s = e = None
    for l in open(f):
        d = json.loads(l)
        if d["kind"] == "run_start": s = d
        if d["kind"] == "run_end": e = d
    if s: by[s["feature"]].append((s["sha"], e["green"] if e else None, e["duration_secs"] if e else 0))
res = collections.Counter(); hrs = collections.Counter()
for feat, rs in by.items():
    for i, (sha, green, dur) in enumerate(rs[:-1]):
        nxt = rs[i + 1][0]
        if not green or nxt == sha: continue
        par = g("show", "-s", "--format=%P", nxt)[0].split()
        if len(par) < 2: continue
        delta = [x for x in g("diff", "--name-only", sha, nxt)]
        mb = g("merge-base", par[1], sha)[0]
        mine = [x for x in g("diff", "--name-only", mb, sha)] if mb else []
        dt, mt = tops(delta), tops(mine)
        if not delta or delta == [""]: k = "empty delta"
        elif dt <= {"docs"} or all(x.endswith(".md") for x in delta if x): k = "delta is documents only"
        elif "SHARED" in dt and "SHARED" in mt: k = "shared paths in both the feature and the trunk delta"
        elif "SHARED" in dt: k = "trunk delta touches shared paths (ci/, scripts/, Cargo.*, tests/)"
        elif "SHARED" in mt: k = "feature touches shared paths"
        elif dt & mt: k = "same product touched"
        else: k = "disjoint products"
        res[k] += 1; hrs[k] += dur / 3600
for k, v in res.most_common(): print(f"{v:3} runs {hrs[k]:5.1f} h  {k}")
```

### A.5 `scope_what_if.py`: what the selector would do with each merged diff

```python
#!/usr/bin/env python3
"""For each feature merged on main since a date, classify what the CI selector would do with its diff.
usage: scope_what_if.py REPO SINCE   (e.g. . 2026-10-24)"""
import subprocess, sys, collections, re
repo, since = sys.argv[1], sys.argv[2]
g = lambda *a: subprocess.run(["git", "-C", repo, *a], capture_output=True, text=True).stdout
FORCE = re.compile(r"^(ci/|scripts/|\.forgectl\.yaml$|Cargo\.(lock|toml)$)")
rows, tally = [], collections.Counter()
for l in g("log", "main", "--first-parent", "--merges", f"--since={since}", "--format=%H %P|%s").splitlines():
    h, subj = l.split("|", 1)
    p = h.split()
    if len(p) < 3 or not subj.startswith("merge: "): continue
    files = g("diff", "--name-only", f"{p[0]}^1", p[2]).splitlines()   # trunk before merge..branch tip (what merge brought in)
    files = g("diff", "--name-only", g("merge-base", p[1], p[2]).strip(), p[2]).splitlines()
    tops = {f.split("/")[0] for f in files}
    if any(FORCE.match(f) for f in files): kind = "forced full (ci/, scripts/, yaml, lock)"
    elif all(f.endswith(".md") or f.startswith("docs/") for f in files): kind = "docs profile"
    elif tops <= {"ctl"}: kind = "ctl lane"
    elif tops <= {"blueprint"}: kind = "blueprint lane"
    else: kind = "scoped by package graph (one or more products)"
    tally[kind] += 1; rows.append((subj[7:], kind, len(files)))
for k, v in tally.most_common(): print(f"{v:3}  {k}")
print(f"{sum(tally.values())} features")
if len(sys.argv) > 3:
    for r in rows: print(r)
```

### A.6 `classify.py`: red runs by failing step and test

```python
import json,glob,os,re,collections,sys
base=os.path.expanduser("~/.local/state/forgectl/monorepo/logs/ci/2026/10/24/")
runs=[]
for f in sorted(glob.glob(base+"*.jsonl")):
    L=[json.loads(l) for l in open(f)]
    st=[d for d in L if d['kind']=='run_start']; en=[d for d in L if d['kind']=='run_end']
    if not st: continue
    feat=st[0]['feature']; green=en[0]['green'] if en else None; dur=en[0]['duration_secs'] if en else L[-1]['ts']-st[0]['ts']
    fail=[d['gate'] for d in L if d['kind']=='gate_end' and not d['ok']]
    tf=[]
    for d in L:
        if d['kind'] in('stdout','stderr'):
            m=re.search(r'^test (\S+) \.\.\. FAILED',d['line']) or re.search(r'^\s+(\S+::\S+)$',d['line']) if 'FAILED' in d['line'] else None
            if m: tf.append(m.group(1))
    msgs=[]
    runs.append((os.path.basename(f)[:-6],feat,green,dur,fail,tf[:3],msgs))
by=collections.defaultdict(list)
for r in runs: by[r[1]].append(r)
stale=0;stale_h=0
for f,rs in by.items():
    for r in rs[:-1]:
        if r[2]: stale+=1; stale_h+=r[3]
print("green runs superseded by a later run of the same feature:",stale,"hours",round(stale_h/3600,1))
for r in runs:
    if r[2] is not True: print(r[0][:16],r[1][:42],r[2],r[3],r[4],r[5][:2])
```

## Appendix B. Sources

All accessed on 24 October 2026 by two research passes. "Read" means the page was fetched and read, but WebFetch summarises pages with a small model, so numbers are as the summary reported them. "Snippet" means only a search result was seen. Where I could not read the primary source I name the secondary one.

### Claude Code and Anthropic

| URL                                                                                  | Summary                                                                                  | Status                               |
| ------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------- | ------------------------------------ |
| <https://code.claude.com/docs/en/workflows>                                          | Dynamic workflows: script-controlled agents, limits, resume, and the `ultracode` setting | Read                                 |
| <https://claude.dev/blog/a-harness-for-every-task-dynamic-workflows-in-claude-code/> | Six workflow patterns and example token costs                                            | Read                                 |
| <https://code.claude.com/docs/en/sub-agents>                                         | Subagents: model, tools, hooks, worktree isolation, limits                               | Read (last part unread)              |
| <https://code.claude.com/docs/en/hooks>                                              | Hook events and blocking behaviour                                                       | Read (first 100k of 280k characters) |
| <https://code.claude.com/docs/en/agents>                                             | Overview of parallel-agent options, including `/batch`                                   | Read                                 |
| <https://code.claude.com/docs/en/agent-teams>                                        | Experimental agent teams, same-file warning, 3 to 5 teammates                            | Read                                 |
| <https://code.claude.com/docs/en/headless>                                           | `claude -p`, JSON output, resume, budget flag                                            | Read                                 |
| <https://code.claude.com/docs/en/agent-sdk/overview>                                 | Agent SDK                                                                                | Read                                 |
| <https://www.anthropic.com/engineering/building-effective-agents>                    | Five workflow patterns                                                                   | Read                                 |
| <https://www.anthropic.com/engineering/multi-agent-research-system>                  | Multi-agent costs and limits                                                             | Read                                 |
| <https://www.anthropic.com/engineering/effective-harnesses-for-long-running-agents>  | One feature per session, pass flags, clean end state                                     | Read                                 |

### Durable execution and agent frameworks

| URL                                                                | Summary                                         | Status                         |
| ------------------------------------------------------------------ | ----------------------------------------------- | ------------------------------ |
| <https://docs.temporal.io/workflows>                               | Event history, deterministic replay, activities | Read (signals, retries unread) |
| <https://docs.restate.dev/concepts/durable_execution>              | Journal, replay, idempotency keys               | Read                           |
| <https://www.inngest.com/docs/learn/how-functions-are-executed>    | Step memoisation, `waitForEvent`                | Read                           |
| <https://docs.langchain.com/oss/python/langgraph/persistence>      | LangGraph checkpoints                           | Read                           |
| <https://docs.langchain.com/oss/python/langgraph/interrupts>       | LangGraph interrupts and resume                 | Read                           |
| <https://openai.github.io/openai-agents-python/>                   | OpenAI Agents SDK primitives                    | Read                           |
| <https://openai.github.io/openai-agents-python/human_in_the_loop/> | Approval pauses and serialisable state          | Read                           |
| <https://microsoft.github.io/autogen/stable/index.html>            | AutoGen overview                                | Read (overview only)           |

### Merge queues

| URL                                                                                                                                                 | Summary                                            | Status                           |
| --------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------- | -------------------------------- |
| <https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue> | GitHub merge queue                                 | Read                             |
| <https://zuul-ci.org/docs/zuul/latest/gating.html>                                                                                                  | Zuul dependent pipelines and adaptive window       | Read                             |
| <https://github.com/bors-ng/bors-ng>                                                                                                                | Batching and split on failure; archived            | Read                             |
| <https://docs.mergify.com/merge-queue/>                                                                                                             | Parallel checks, two-step CI, vendor claims        | Read                             |
| <https://docs.aviator.co/mergequeue/concepts/queue-modes>                                                                                           | Sequential versus parallel mode                    | Read                             |
| <https://docs.aviator.co/mergequeue/concepts/parallel-mode>                                                                                         | Stacked bot PRs, queue reset on failure            | Read                             |
| <https://graphite.com/docs/graphite-merge-queue>                                                                                                    | Stack-aware queue                                  | Read (thin)                      |
| <https://blog.acolyer.org/2019/04/18/keeping-master-green-at-scale/>                                                                                | Summary of Uber's SubmitQueue paper (EuroSys 2019) | Read; the ACM paper returned 403 |
| <https://www.uber.com/us/en/blog/slashing-ci-costs-at-uber/>                                                                                        | Uber's CI scheduling results                       | Read                             |
| <https://arxiv.org/pdf/2501.03440>                                                                                                                  | Uber follow-up paper                               | Not read (binary returned)       |

### Test selection, flakes, and caching

| URL                                                                                            | Summary                                                     | Status                                      |
| ---------------------------------------------------------------------------------------------- | ----------------------------------------------------------- | ------------------------------------------- |
| <https://bazel.build/remote/caching>                                                           | Remote cache model                                          | Read                                        |
| <https://nx.dev/ci/features/affected>                                                          | Nx affected                                                 | Read                                        |
| <https://turborepo.dev/docs/reference/run>                                                     | Turborepo `--affected`                                      | Read                                        |
| <https://nexte.st/docs/filtersets/>                                                            | cargo-nextest filtersets                                    | Read                                        |
| <https://nexte.st/docs/features/retries/>                                                      | nextest retries and flaky marking                           | Read                                        |
| <https://nexte.st/docs/ci-features/archiving/>                                                 | nextest archives                                            | Read                                        |
| <https://nexte.st/docs/ci-features/partitioning/>                                              | nextest partitions                                          | Read                                        |
| <https://arxiv.org/abs/1810.05286>                                                             | Meta, predictive test selection                             | Read                                        |
| <https://engineering.fb.com/2018/11/21/developer-tools/predictive-test-selection/>             | Meta blog on the same                                       | Read                                        |
| <https://research.google/pubs/taming-google-scale-continuous-testing/>                         | Google TAP paper abstract                                   | Abstract read; scale figures from a snippet |
| <https://help.launchableinc.com/features/predictive-test-selection/>                           | Launchable overview                                         | Read (overview only)                        |
| <https://testing.googleblog.com/2016/05/flaky-tests-at-google-and-how-we.html>                 | Google flaky tests post                                     | Body not read; numbers from snippets        |
| <https://hackthology.com/flake-aware-culprit-finding.html>                                     | Summary of Google's flake-aware culprit finding (ICST 2023) | Read                                        |
| <https://research.google/pubs/saferevert-when-can-breaking-changes-be-automatically-reverted/> | Google SafeRevert abstract                                  | Abstract read                               |
| <https://hackthology.com/saferevert-when-can-breaking-changes-be-automatically-reverted.html>  | Summary of the SafeRevert paper                             | Read                                        |
| <https://buildkite.com/docs/test-engine/test-suites/test-state-and-quarantine>                 | Buildkite mute and skip                                     | Read                                        |
| <https://docs.datadoghq.com/tests/flaky_management/>                                           | Datadog flaky lifecycle                                     | Read                                        |
| <https://github.com/mozilla/sccache>                                                           | sccache limits                                              | Read                                        |
| <https://corrode.dev/blog/tips-for-faster-ci-builds/>                                          | Rust CI tips                                                | Read (opinion)                              |

### Trunk-based development and agent conflicts

| URL                                                                                                                                               | Summary                                         | Status                    |
| ------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------- | ------------------------- |
| <https://trunkbaseddevelopment.com/continuous-review/>                                                                                            | Review in minutes; AI self-review is not review | Read                      |
| <https://www.chromium.org/developers/testing/commit-queue/design/>                                                                                | Chromium commit queue                           | Snippet                   |
| <https://arxiv.org/pdf/2402.09171>                                                                                                                | Meta diff-time versus post-land testing         | Snippet                   |
| <https://engineering.fb.com/2017/08/31/web/rapid-release-at-massive-scale/>                                                                       | Meta release practice                           | Snippet                   |
| <https://cursor.com/blog/scaling-agents>                                                                                                          | Cursor on scaling long-running agents           | Read                      |
| <https://codex.danielvaughan.com/2026/07/28/agent-pr-merge-conflicts-concurrent-coding-agents-codex-cli-worktree-isolation-coordination-defence/> | Blog summary of agent PR conflict studies       | Read (papers unread)      |
| <https://docs.bernstein.run/en/latest/blog/ten-agents-one-release/>                                                                               | Ten agents, one release; anecdote               | Read                      |
| <https://circleci.com/blog/five-takeaways-2026-software-delivery-report>                                                                          | CircleCI 2026 report takeaways                  | Snippet                   |
| <https://docs.devin.ai/work-with-devin/devin-session-tools>                                                                                       | Devin session tools                             | Read; no relevant content |
| <https://docs.openhands.dev/openhands/usage/sandboxes/overview.md>                                                                                | OpenHands sandboxes                             | Snippet                   |

Not found or not verified: SWE-agent, Cursor background agents, Meta post-land bisect and auto-revert, the Uber paper itself, and Google's flaky-test post body.

## Appendix C. Glossary

| Term               | Meaning here                                                                                                                  |
| ------------------ | ----------------------------------------------------------------------------------------------------------------------------- |
| Assurance lane     | Post-merge testing of trunk's head, with the full suite. It finds what the fast lane did not test.                            |
| Attribution        | Deciding whether a failure is a flake, an infrastructure fault, or a product failure, by rerunning before blaming.            |
| Auto-rebase        | The queue merges trunk into its speculative tree instead of asking the agent to merge trunk into its branch.                  |
| Backpressure       | Agents stop claiming new work when the queue is deep.                                                                         |
| Batching           | Testing several queue entries as one tree and splitting the batch if it fails.                                                |
| Canary run         | A real CI run under a newly built flowd, before it replaces the installed one.                                                |
| Catch-up merge     | A merge of trunk into a feature branch so its CI evidence is current.                                                         |
| `ci` mode          | `bash scripts/ci-gates.sh ci`: `fast` plus the test steps.                                                                    |
| Developer agent    | The agent that implements a feature in a worktree (`workctl` step D1 and D3).                                                 |
| Fast gate (`fast`) | `bash scripts/ci-gates.sh fast`: lints, file checks, formatting, and clippy, with no `cargo test`.                            |
| Fast lane          | Pre-merge checks, scoped to what a change reaches, in the queue.                                                              |
| Flake              | A test that fails and then passes on the same code.                                                                           |
| Flake registry     | A plan-store record per flaky test: counts, state, and the fixing feature.                                                    |
| flowd              | The daemon that runs confined CI jobs, owns capacity and the clock, and hosts the node registry.                              |
| Forced-full rule   | The selector rule that a change under `ci/`, `scripts/`, `.forgectl.yaml`, `Cargo.lock`, or `Cargo.toml` tests every package. |
| Gate               | A check that must pass: a CI step, or a forgectl refusal such as `check-merge-ready`.                                         |
| Lane               | One of three concurrent CI slots (`ci.max_concurrent`). Also a CI profile such as the `ctl` lane.                             |
| Lane hours         | Run duration summed over runs. A run of 30 minutes uses 0.5 lane hours.                                                       |
| Merge queue        | An ordered list of entries tested as a speculative merge and landed in order.                                                 |
| Mute               | A flaky test keeps running but its failure no longer fails the fast lane. It is never skipped.                                |
| Private clone      | Since ctl 0.14.0, flowd runs a CI job in its own clone of the repository, not in the live worktree.                           |
| Profile            | A `ci.profiles` entry in `.forgectl.yaml` that picks a gate for a diff or a schedule.                                         |
| Rework             | A CI run that did not end in a merge.                                                                                         |
| Reviewer agent     | An independent agent that judges a diff against the criteria and cannot write to it.                                          |
| Scoped run         | A run that tests the packages a change reaches.                                                                               |
| Speculative tree   | Trunk plus the queue entries ahead plus one branch, built as a merge commit and tested before it lands.                       |
| Stale green        | A green run whose base is no longer trunk's tip.                                                                              |
| Trunk ref          | The branch the selector compares against: `main`, or `origin/main` in the private clone.                                      |
| Verified selection | forgectl recomputes the package choice from trunk's selector and refuses a record that omits a package.                       |
| WIP limit          | The cap on agents working at once.                                                                                            |
