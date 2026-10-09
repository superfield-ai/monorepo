# Working in the Superfield monorepo

Read [docs/engineering-strategy.md](docs/engineering-strategy.md) first. It is the plan of record. Then read the `AGENTS.md` of the product you are changing, such as [platform/AGENTS.md](platform/AGENTS.md).

Each product's canonical documents live in its own `docs/` folder. Search them before you ask the owner anything. Ask only when a request contradicts them. Record every owner decision in the canonical document it changes.

## The plan is the only tracker

- Work is tracked in this repository's forgectl plan at `~/superfield/monorepo.plan`. There are no pull requests and no GitHub issues. GitHub is a backup mirror.
- The plan is the handoff between agents. Put what the next agent needs into feature criteria, test plans, handoffs, and dependency edges. Do not write todo or continuation files.
- Every feature answers the five questions in strategy section 7 in its handoff.
- `ctl` and `blueprint` are separate repositories at `~/superfield/ctl` and `~/superfield/blueprint`. Do not edit their code from this loop.

## The loop

Plan features are developed through `workctl`. The coordinator does not hand-write feature code. The coordinator picks the feature, runs `workctl`, reads the result, then checks merge readiness and merges.

Run every command from the repository root. Put `~/superfield/ctl/target/release` and `~/.bun/bin` on `PATH`. The pinned ctl build is `018a8f1`.

```sh
export PATH=~/superfield/ctl/target/release:~/.bun/bin:$PATH
forgectl show-plan                   # what is ready, in pick order
forgectl show-feature <id>           # criteria, test plan, handoff
workctl work --feature <id> --vendor claude --flow develop-feature --sync --no-sandbox --timeout 3600
forgectl check-merge-ready <id>
forgectl merge-feature <id> --no-push
```

- `workctl work` claims the feature, creates `~/tmp/superfield-worktrees/monorepo/wt-<id>`, drives the agent through the `develop-feature` flow in `ci/workctl-flows/`, and commits on the feature branch. `--sync` then runs the CI gates in the CI image through flowd and records the result on the feature.
- Read the agent's reply before you merge. `DONE` names the commit and the files. `BLOCKED` names an owner decision or a ctl change. A blocked feature is not merged. Record the decision in the canonical document, or file the ctl feature, then run `workctl work` again.
- Run `sync-all` only from the main checkout, never from a worktree. Run from a worktree, it records a pass under that branch's config, and `merge-feature` then refuses.
- The coordinator merges any feature that passes the gates. The owner does not review work.
- Always merge with `--no-push`. Pushing to GitHub is a backup, and flowd's push key does not load here. `merge-feature` lands the merge even when the push key is unusable. The push stays pending, and `forgectl backup` retries it. Run `git push origin main` by hand when you can. A failed push never blocks a merge.
- Status comes from git and CI. Never set it by hand. `set-status` takes only `wontfix`.
- flowd runs as the systemd user unit `flowd.service` under the developer's uid, so all evidence is advisory. Say so in the feature record.
- The forgectl CI command is `scripts/ci-gates.sh ci`. It runs the `fast` gates, then `cargo test` for every package under `platform/`, `melt/`, `ccsd/`, and `anomaly/`, then `platform/tests/git_roundtrip.sh`, and records test counts. Postgres comes from Docker in Docker inside the CI image. CCSD and `sf` are built inside the run. These tests never skip.
- A CI pass requires executed tests. `.forgectl.yaml` sets `require_test_evidence: true`, so `check-merge-ready` refuses a feature whose CI result has no test counts or executed none. A green exit code alone does not pass.
- CI does not test the older Forge crates under `crates/`, `wham`, or `studio`, because their database tests skip silently. `full` runs the whole workspace on your host. CI passes recorded before `ci-switch-to-ci-mode` merged cover lint, format, clippy, and `cargo check` only. See strategy section 4, "What CI evidence covers".
- `scripts/ci-gates.sh fast` runs no test. Run it before you commit. When you change tests or CI, run `ci` in the CI image the way forgectl does:

```sh
docker build -t monorepo-ci -f ci/Dockerfile .
docker run --rm --privileged -e FORGE_NESTED_CONTAINERS=1 -v "$PWD:$PWD" -w "$PWD" \
  -v ~/tmp/monorepo-ci-target:/workspace/target -e CARGO_TARGET_DIR=/workspace/target \
  monorepo-ci bash scripts/ci-gates.sh ci
```

## Capabilities

- Plan edits need `FORGECTL_CAPS=spec,plan,replan`. The owner has granted all three.
- `spec` edits criteria, test plans, and handoffs. `plan` adds features and groups. `replan` changes dependencies and priority ranks, and revives or removes planned work.
- `gate` is granted only by flowd's policy file, never by `FORGECTL_CAPS`. flowd's policy already grants it to the developer here.
- `forgectl show-capabilities` prints what the current caller holds.

## Harness defects

File any forgectl, workctl, or flowd defect as a feature in ctl's plan. Run ctl's own forgectl from `~/superfield/ctl` and add the feature to the `consumer-findings` group. Pin the root cause in ctl's code first. Give the feature criteria, a test plan with a defeat run, and a handoff that names files and lines.

Until the fix lands, note the workaround in the feature's handoff in this plan. Remove the note once the monorepo pins a ctl build that contains the fix.

## Rules that must hold

- `platform/` is closed source. Never make this repository public. Never let an open product depend on `platform/`. `scripts/check-licenses.py` and `scripts/check-product-deps.py` enforce both.
- Buy small libraries. Never write HTTP, QUIC, TLS, cryptography, JSON, or model inference code.
- Database schema follows the master-seed policy in the strategy.
- Do not skip a failing test without a feature in the plan.
- Worktrees live under `~/tmp/superfield-worktrees/monorepo/`. Never create one inside or beside this repository.
