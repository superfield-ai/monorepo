# Working in the Superfield monorepo

This file holds instructions only. Every fact, decision, and rule lives in a canonical document. Never add one here. See "Where facts live" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 3.

## Read first

1. [docs/engineering-strategy.md](docs/engineering-strategy.md). It is the plan of record.
2. The `AGENTS.md` of the product you are changing, such as [platform/AGENTS.md](platform/AGENTS.md), [ctl/AGENTS.md](ctl/AGENTS.md), or [blueprint/AGENTS.md](blueprint/AGENTS.md).
3. That product's canonical documents in its own `docs/` folder.

Search the canonical documents before you ask the owner anything. Ask only when a request contradicts them. Record every owner decision in the canonical document it changes.

## The loop

forgectl is the planner only. Do not run `workctl` or `flowd`. The one exception is the read-only `workctl queue`, which builds the dev queue. See "Owner decision 12 November 2026" under "Planner only" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 4. Do not use `forgectl run-ci`, `sync-all`, a bare `check-merge-ready <id>`, or `merge-feature` with a push. Use `merge-feature` only as `--batch <name> --no-push`, through `scripts/integration-batch.sh land`. See "Owner decision 12 December 2026" under "Planner only, decided 30 October 2026" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 4.

Run every command from the repository root. Build a feature in a git worktree under `~/tmp/superfield-worktrees/monorepo/<name>`, never in the main checkout.

```sh
export PATH=~/.local/bin:~/.bun/bin:$PATH
workctl queue --json                 # pick: the dev queue, in order; claim each pick with `forgectl claim <id>`
forgectl show --ready                # what is ready (`forgectl show` is the whole plan)
forgectl show-feature <id>           # criteria, test plan, handoff
git worktree add ~/tmp/superfield-worktrees/monorepo/<name> -b feature/<id> main
(cd blueprint && bun install --frozen-lockfile)   # once per fresh worktree, or the fast gate fails on a missing package
(cd melt/examples/web-reference/web && bun install --frozen-lockfile)   # once per fresh worktree for hand runs outside the CI image, or the web bundle build in the stage5_surface and web_reference tests fails on '@alpinejs/csp'
bash scripts/ci-gates.sh lane        # before every commit, from the worktree: the docs lane for a docs-only change, the fast gate for code
```

- A change is docs-only when every changed path matches the `docs` profile globs in `.forgectl.yaml` and no shipped code embeds a changed document. `bash scripts/ci-scope.sh` prints the lane. Run no package job and no `cargo test` for a docs-only change. The rest of the CI plan is in [docs/technical/ci-strategy.md](docs/technical/ci-strategy.md).
- Implement only what the acceptance criteria require. Write the tests the test plan names, including the defeat run.
- Run the lane before every commit. For a code change it is the fast gate. Finish the code for every criterion before you write or run its tests. Merge a feature to `main` once its code is complete and the fast gate passes. Run no full gate before an ordinary merge. A code change needs one package job on the batch tip to land only where `bash scripts/integration-batch.sh accepts-lane` exits 2, as "Recording a merge" says. Run the full gates only at a release. See "Code complete first, CI on releases, decided 14 December 2026 (provisional)" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 4.
- At a release, run `bash ci/select-packages.sh`, then run the selected packages' tests and the mode that fits the change (`ci`, `ctl`, `platform`, `blueprint`) in the CI image, as your own user, never as root and never `--privileged`. The image refuses uid 0. Which modes pass by hand is in "What CI evidence covers" in section 4.
- At a release, run the selected packages' tests as one `cargo test` invocation, never one per package. Run one gate job per host at a time. Merge main into the branch right before it. See "Running gate jobs fast and right" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 4.
- At a release, run a gate job with `scripts/gate-packages.sh`. Batch several finished features with `scripts/integration-batch.sh`. See "Batch gate runs, recorded 12 December 2026" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 4.

```sh
docker build -t monorepo-ci -f ci/Dockerfile .
bash scripts/ci-image-hand-run.sh seed   # once per host and after an image pin changes, with network: puts the pinned test images in your melt store
bash scripts/ci-image-hand-run.sh bash scripts/ci-gates.sh <mode>
```

- A gate after `fast` on the same tree reuses fast's steps when both run through `scripts/ci-image-hand-run.sh`, or both run on the host. A changed file, a new image or toolchain, or `CI_FULL=1` runs every step again. See "Result reuse on an identical tree is on" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 4.
- Use `scripts/ci-image-hand-run.sh` for every run in the image, such as `bash scripts/ci-image-hand-run.sh cargo test -p ccsd-core --test rotation_pg_process`. See "Running the gates in the CI image by hand" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 4.
- `scripts/ci-image-hand-run.sh` registers the build dir on each run. When it prints that the dir has no new owner record, or before you build in the dir without the script, register it by hand: `d="$HOME/tmp/monorepo-ci-user/$(basename "$PWD")"; mkdir -p "$d"; forgectl build-output register <id> "$d" --owner "ci-user:$USER"`. For a worktree of no plan feature, use `forgectl build-output register --worktree "$PWD" "$d"`. The landing frees it, with the batch dir. `forgectl build-output release` frees only merged or abandoned features' dirs that nothing has open, never by age. A dir owned by a worktree is freed the same way once the worktree is gone. A dir with no record is reported as unowned and kept.
- Land a docs-only change on `main` by fast-forward. Pass the document checks first: `bash scripts/check-doc-prettier.sh`, `bash scripts/check-doc-conformance.sh`, `bash scripts/check-landing-instructions.sh` and `bash scripts/check-ci-strategy.sh`. Then run `~/.agents/scripts/_shared/principal-guard.sh advance --to <sha>`. See "Landing a docs-only change today" in [docs/technical/ci-strategy.md](docs/technical/ci-strategy.md).
- Land a code change on `main` with the package job, as a batch of one or more: `bash scripts/integration-batch.sh create <name> <id>...`, one package job on the batch tip with `bash scripts/gate-packages.sh --evidence <file> $(bash scripts/integration-batch.sh packages)`, then `bash scripts/integration-batch.sh land --evidence <file>`. `land` runs `forgectl batch-record` and `forgectl merge-feature --batch <name> --no-push`. Never land a feature with `git merge` in the main checkout. See "Recording a merge" under "Planner only" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 4, which also says when the package job runs under "Code complete first, CI on releases, decided 14 December 2026 (provisional)".
- Run `bash scripts/integration-batch.sh accepts-lane` before each landing. When it exits 0 and `bash scripts/ci-gates.sh lane --evidence <file>` wrote a `gate-lane` line for the batch tip, run `bash scripts/integration-batch.sh land --evidence <file>` with no package job. When it exits 2, keep the package job above. See "Landing evidence" in [docs/technical/ci-strategy.md](docs/technical/ci-strategy.md).
- On a refused or failed landing, follow "Recording a merge" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 4. Never clean up the main checkout by hand. Report a blocked landing to the owner.
- Run `forgectl force-close` only as `--merged --reason <text>`, for a feature whose work is already on `main` with no gated merge. Never run it with `--wontfix`. See the `force-close` rule in "Rules that keep the loop honest" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 4.
- After each merge to `main`, warm the shared compile store from the main checkout: `bash scripts/warm-compile-store.sh`. See "Standing setup for hand runs" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 5.
- Push `main` to origin when the network allows.
- Remove the worktree with `git worktree remove` once the branch is merged.
- Keep disk above 40 GB. Every worker builds in `$HOME/tmp/monorepo-ci-user/<worktree name>`, the one root, derived from its worktree path. Never invent another dir name. The script keeps the dir between runs and removes only one run's parts. The landing or `forgectl build-output release` frees it. A run under the disk floor refuses to start. The shared compile store setup is `loop-shared-compile-store-for-hand-runs` in the plan.

## Harness defects

File any forgectl, workctl, or flowd defect as a feature in this plan, in the `consumer-findings` group. ctl's plan joined this one on 22 October 2026 (`ctl-import-plan-store`). Pin the root cause in ctl's code under `ctl/` first. See "The ctl import" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 3. Give the feature criteria, a test plan with a defeat run, and a handoff that names files and lines.

Until the fix lands, note the workaround in the feature's handoff in this plan. Remove the note once the ctl build on `PATH` contains the fix. The loop is paused, so file a defect only when the planner itself hits it.

## Where the rules are

All in [docs/engineering-strategy.md](docs/engineering-strategy.md) unless noted.

The rows about flowd, the agent sandbox, and who merges describe the paused loop. "Planner only, decided 30 October 2026" in section 4 wins where they conflict.

| Topic                                                          | Canonical section                                      |
| -------------------------------------------------------------- | ------------------------------------------------------ |
| The plan as the only tracker, GitHub as a mirror               | Section 3, and "One plan" in section 4                 |
| Where `ctl` and `blueprint` live, and the Blueprint steps left | Section 3                                              |
| The ctl import and the features that finish it                 | "The ctl import" in section 3                          |
| Licensing and the closed `platform/` directory                 | "Licensing" in section 3, and [LICENSE.md](LICENSE.md) |
| Buy versus build: the procedure every dependency choice uses   | "Buy versus build" in section 3, and section 8         |
| Database schema                                                | "Database migration policy"                            |
| Advisory evidence, status, skipped tests, and failed backups   | "Rules that keep the loop honest" in section 4         |
| What the `fast` and `ci` gates run, and what CI skips          | "What CI evidence covers" in section 4                 |
| Who merges, and what the owner decides                         | "Roles" in section 4                                   |
| Why forgectl gates no plan edit, and who grants `gate`         | "Capabilities" in section 4                            |
| ctl binaries on `PATH`, flowd, and worktree paths              | "Running the loop unattended" in section 5             |
| The agent sandbox: image, egress list, and limits              | "Running the loop unattended" in section 5             |
| Handoffs and the five questions every feature answers          | Section 7                                              |
