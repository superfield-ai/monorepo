# Scheduled and tag-triggered CI runs

**Status: in progress, feature `ci-scheduled-and-tag-triggered-runs`.** This
page describes the profile keys that are implemented and the parts that are
not yet wired. [`ci-prefetch.md`](ci-prefetch.md) and
[`universal-isolation.md`](universal-isolation.md) describe the run path a
triggered profile will reuse.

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
- Unknown keys under `ci.profiles[]` are still refused, not ignored.

The parser is `forge_core::ci_trigger` (re-exported as `forge_ci::trigger`).
Given a spec, it answers when the next run is due and whether a tag matches.

## Not yet wired

- flowd does not start a run on a clock or on a pushed tag. Nothing consumes
  `schedule` or `on_tag` past load-time validation.
- A scheduled or tagged run does not yet record a verdict and log like a
  feature run, and a missed or failed run does not yet appear in `show-plan`.
- Secrets for a triggered run must come from flowd's secrets file only. That
  delivery is not wired.
