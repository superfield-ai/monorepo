# Scheduled and tag-triggered CI runs

Feature `ci-scheduled-and-tag-triggered-runs`. A named CI profile can start
without a person: on a clock, or when flowd pushes a matching release tag.
The operator ruled on 2026-10-19 that flowd owns CI scheduling, so the clock
lives in flowd, not in workctl and not in an OS timer.
[`universal-isolation.md`](universal-isolation.md) describes the confined run
path a triggered profile reuses.

## Declaring a trigger

A `ci.profiles` entry in `.forgectl.yaml` may name a trigger instead of a diff
glob:

```yaml
ci:
  command: 'cargo test --workspace'
  profiles:
    - name: nightly-evals
      schedule: 'daily 02:00'
      command: 'ci/run-evals.sh'
      secrets: ['EVAL_API_KEY']
      capabilities: ['network']
    - name: release-publish
      on_tag: 'v*'
      command: 'ci/publish.sh'
```

- `schedule` is `every <N>m` (aligned to the Unix epoch) or `daily HH:MM` in
  UTC. Anything else is refused at load, naming the profile.
- `on_tag` is a release tag glob. `*` matches any run of characters, and the
  pattern may contain no spaces.
- A triggered profile never runs for a diff, so it has no `when_only`. Setting
  both is refused at load, because a profile runs by one or the other.
- `secrets` names flowd `secret_grants` entries and `capabilities` names
  capabilities flowd grants. Both are for triggered profiles only, and a
  diff profile that sets either is refused at load.
- Unknown keys under `ci.profiles[]` are still refused, not ignored.

The parser is `forge_core::ci_trigger` (re-exported as `forge_ci::trigger`).
Given a spec, it answers when the next run is due and whether a tag matches.

## How flowd finds a project

flowd watches a repository once a client names it with a `triggered_runs`
request. `forgectl show-plan` sends one whenever the project declares a
triggered profile, so running `show-plan` once against this release is the
whole setup. No root and no admin step is needed. The request records the
project id (the plan store name, as the run ledger uses), the main checkout
path, the trunk branch and the caller's uid in
`<log_root>/trigger-projects.json`. Fired runs run as that uid.

## The schedule

flowd's scheduler thread (`forge_flowd::triggers`) wakes every 15 seconds.
Each tick reads `.forgectl.yaml` at the trunk head of every watched project.

- A scheduled profile seen for the first time starts counting from that
  minute. Nothing is back-filled.
- A due minute is run once, however many ticks see it.
- A due minute that passed more than two minutes ago is recorded as
  `missed` and is not run late. This is what happens when flowd was not
  running at that time.
- A profile whose `schedule` is removed from trunk stops at once.
- While any scheduled profile is watched, flowd does not exit on its idle
  timeout, so the clock keeps running.
- Each due job runs on its own thread, so a long run never makes another
  profile late.

## The tag trigger

flowd queues a tag it pushed itself. The next tick reads `.forgectl.yaml`
at the tagged commit and runs every `on_tag` profile whose glob matches the
tag, once. A tag that already existed starts nothing. A tag cut by hand and
pushed by `forgectl backup` is not a flowd push and starts nothing.

`release-tag` was the one command that had flowd push a tag. It is removed
(`forgectl-groups-are-not-releases`, 15 December 2026), so flowd pushes no
tag today and no `on_tag` profile fires until a new tag source queues one.

## How a fired run runs and is recorded

- flowd clones the watched repository into
  `<run_root>/trigger-checkouts/<run_id>` at the commit and resolves the
  project's `ci.image` (or `sandbox.image`) there. A project with neither is
  refused, because flowd only runs confined steps.
- The run goes through the same confined `run_step` path a feature run
  uses. It writes the same run-ledger line, under workflow hash
  `triggered:<profile>`, so it can never satisfy a merge gate.
- Secrets come only from flowd's `secret_grants`. They are mounted read-only
  under `/run/secrets` and scrubbed from the output. Nothing from the
  caller's environment is forwarded.
- The scrubbed output is kept at `<log_root>/triggered-logs/<run_id>.log`.
  The verdict is a line in `<log_root>/triggered-runs.jsonl`: `passed`,
  `failed`, `missed`, `refused` or `error`.

## show-plan

`show-plan` prints a `TRIGGERED RUNS` section for a project with triggered
profiles. Each profile gets one line. A profile whose newest run passed shows
when and where its log is. A profile with a failed, missed, refused or
errored run since its last pass lists each of those runs with its exit code,
reason and log, until a run passes again. A flowd that is unreachable or too
old to know the request is named instead.
