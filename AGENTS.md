# Working in the Superfield monorepo

Read [docs/engineering-strategy.md](docs/engineering-strategy.md) first. It is the plan of record. Then read the `AGENTS.md` of the product you are changing, such as [platform/AGENTS.md](platform/AGENTS.md).

Each product's canonical documents live in its own `docs/` folder. Search them before you ask the owner anything. Ask only when a request contradicts them. Record every owner decision in the canonical document it changes.

## The plan is the only tracker

- Work is tracked in this repository's forgectl plan at `~/superfield/monorepo.plan`. There are no pull requests and no GitHub issues. GitHub is a backup mirror.
- The plan is the handoff between agents. Put what the next agent needs into feature criteria, test plans, handoffs, and dependency edges. Do not write todo or continuation files.
- Every feature answers the five questions in strategy section 7 in its handoff.
- `ctl` and `blueprint` are separate repositories at `~/superfield/ctl` and `~/superfield/blueprint`. Do not edit their code from this loop.

## The loop

Run every command from the repository root unless noted. `show-plan` also prints these steps.

```sh
F=~/superfield/ctl/target/release/forgectl
$F show-plan                         # what is ready, in pick order
$F show-feature <id>                 # criteria, test plan, handoff
$F claim <id>
$F ensure-worktree <id>              # creates ~/tmp/superfield-worktrees/monorepo/wt-<id>
# implement with tests, then commit on the feature branch inside the worktree
PATH=~/.bun/bin:$PATH bash scripts/ci-gates.sh fast    # inside the worktree
$F sync-all <id>                     # from the main checkout, never from the worktree
$F check-merge-ready <id>
$F merge-feature <id> --no-push
```

- `sync-all` runs the CI gates in the CI image through flowd. Run from a worktree, it records a pass under that branch's config, and `merge-feature` then refuses.
- The coordinator merges any feature that passes the gates. The owner does not review work.
- Always merge with `--no-push`. Pushing to GitHub is a backup, and flowd's push key does not load here. Run `git push origin main` by hand when you can. A failed push never blocks a merge.
- Status comes from git and CI. Never set it by hand. `set-status` takes only `wontfix`.
- flowd runs as the systemd user unit `flowd.service` under the developer's uid, so all evidence is advisory. Say so in the feature record.
- `scripts/ci-gates.sh fast` does not run `cargo test`. `full` does.

## Capabilities

- Plan edits need `FORGECTL_CAPS=spec,plan,replan`. The owner has granted all three.
- `spec` edits criteria, test plans, and handoffs. `plan` adds features and groups. `replan` changes dependencies and priority ranks, and revives or removes planned work.
- `gate` is granted only by flowd's policy file, never by `FORGECTL_CAPS`. flowd's policy already grants it to the developer here.
- `forgectl show-capabilities` prints what the current caller holds.

## Harness defects

File any forgectl, workctl, or flowd defect as a feature in ctl's plan. Run ctl's own forgectl from `~/superfield/ctl` and add the feature to the `consumer-findings` group. Pin the root cause in ctl's code first. Give the feature criteria, a test plan with a defeat run, and a handoff that names files and lines.

Known defects, with the workaround to use until each fix lands:

| Defect                                                                                                     | Workaround                                                                                                                                                                              | ctl feature                           |
| ---------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------- |
| `add-feature` splits `--acceptance-criteria` and `--test-plan` at every comma                              | Add the feature without criteria, then use `set-criteria` with one `--criterion` per item and `set-test-plan` with one `--step` per item                                                | `add-feature-comma-split`             |
| `set-criteria` leaves an old `legacy-acceptance-criteria` checklist in place                               | If every item is still pending, replace the `checklist:` block with `checklist: []` in the feature's YAML file under `~/superfield/monorepo.plan/features/`, then commit only that file | `set-criteria-stale-legacy-checklist` |
| Recording a CI result leaves the plan store's git index behind, so new CI records show as staged deletions | Never commit the whole index in the plan store. Commit only your own paths: `git commit -m "..." -- features/<file>.yaml`                                                               | `ci-result-leaves-store-index-stale`  |

Remove a row once its ctl feature merges and the monorepo pins a ctl build that contains it.

## Rules that must hold

- `platform/` is closed source. Never make this repository public. Never let an open product depend on `platform/`. `scripts/check-licenses.py` and `scripts/check-product-deps.py` enforce both.
- Buy small libraries. Never write HTTP, QUIC, TLS, cryptography, JSON, or model inference code.
- Database schema follows the master-seed policy in the strategy.
- Do not skip a failing test without a feature in the plan.
- Worktrees live under `~/tmp/superfield-worktrees/monorepo/`. Never create one inside or beside this repository.
