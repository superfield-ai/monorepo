# Working in the Superfield monorepo

This file holds instructions only. Every fact, decision, and rule lives in a canonical document. Never add one here. See "Where facts live" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 3.

## Read first

1. [docs/engineering-strategy.md](docs/engineering-strategy.md). It is the plan of record.
2. The `AGENTS.md` of the product you are changing, such as [platform/AGENTS.md](platform/AGENTS.md), [ctl/AGENTS.md](ctl/AGENTS.md), or [blueprint/AGENTS.md](blueprint/AGENTS.md).
3. That product's canonical documents in its own `docs/` folder.

Search the canonical documents before you ask the owner anything. Ask only when a request contradicts them. Record every owner decision in the canonical document it changes.

## The loop

<!-- SCOUT(forgectl-gate-authority-not-caller-chosen) DOC: the paragraph below says "Do not run `workctl` or `flowd`", yet the `forgectl adopt-merged` step further down starts flowd when its socket refuses. After the owner decision, either adopt-merged needs no flowd, or this file says that adopt-merged starts it. -->

forgectl is the planner only. Do not run `workctl` or `flowd`. Do not use `forgectl run-ci`, `sync-all`, `check-merge-ready`, or `merge-feature`. See "Planner only, decided 30 October 2026" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 4.

Run every command from the repository root. Build a feature in a git worktree under `~/tmp/superfield-worktrees/monorepo/<name>`, never in the main checkout.

```sh
export PATH=~/.local/bin:~/.bun/bin:$PATH
forgectl show --ready                # what is ready, in pick order (`forgectl show` is the whole plan, `forgectl next -n 3` the next three safe to run together)
forgectl show-feature <id>           # criteria, test plan, handoff
git worktree add ~/tmp/superfield-worktrees/monorepo/<name> -b feature/<id> main
(cd blueprint && bun install --frozen-lockfile)   # once per fresh worktree, or the fast gate fails on a missing package
bash scripts/ci-gates.sh fast        # before every commit, from the worktree
```

- Implement only what the acceptance criteria require. Write the tests the test plan names, including the defeat run.
- Run `bash ci/select-packages.sh`, then run the selected packages' tests and the mode that fits the change (`ci`, `ctl`, `platform`, `blueprint`) in the CI image, as your own user, never as root and never `--privileged`. The image refuses uid 0. Which modes pass by hand is in "What CI evidence covers" in section 4.

<!-- SCOUT(loop-compile-store-read-only-for-hand-runs) EDIT: in the command below, the `store=` line and `-v "$store:$store" -e FORGE_RUSTC_CACHE_DIR="$store"` mount the host compile store read-write into a container that runs branch code. Mount it read-only as `FORGE_RUSTC_CACHE_READ_ONLY_DIR` and give the job its own writable store under "$d" that host builds never read. Defeat run: mount read-write again and show branch code can replace an entry. -->

<!-- SCOUT(loop-compile-store-read-only-for-hand-runs) TEST: proposed check `read_only_store_mount_rejects_a_write_from_the_container`: run the recipe below with `touch "$store/x"` as the container command and assert it exits non-zero with "Read-only file system". -->

```sh
docker build -t monorepo-ci -f ci/Dockerfile .
d=$HOME/tmp/monorepo-ci-user/$(basename "$PWD") && mkdir -p "$d/home" "$d/target"
trap 'rm -rf "$d"' EXIT   # release the build dir when this shell ends
g=$(git rev-parse --path-format=absolute --git-common-dir)
store=$HOME/.cache/forge-rustc-cache && mkdir -p "$store"
docker run --rm --network none --user "$(id -u):$(id -g)" -v "$PWD:$PWD" -w "$PWD" -v "$g:$g:ro" \
  -v "$d:$d" -e HOME="$d/home" -v "$d/target:/target" -e CARGO_TARGET_DIR=/target \
  -v ~/.local/bin/forge-rustc-cache:/usr/local/bin/forge-rustc-cache:ro -e RUSTC_WRAPPER=/usr/local/bin/forge-rustc-cache \
  -v "$store:$store" -e FORGE_RUSTC_CACHE_DIR="$store" \
  -v ~/.cargo/registry:/usr/local/cargo/registry:ro -v ~/.cargo/git:/usr/local/cargo/git:ro \
  monorepo-ci bash scripts/ci-gates.sh <mode>
```

<!-- SCOUT(forgectl-gate-authority-not-caller-chosen) DOC: the `forgectl adopt-merged` item below starts flowd when the socket refuses (`ctl/src/fragments/gate.rs`). Say so here, or drop the note once adopt-merged no longer needs flowd under planner only. -->

- Register the build dir when you create it: `forgectl build-output register <id> "$d" --owner "ci-user:$USER"`. `forgectl adopt-merged` then releases it. `forgectl build-output release` frees only merged or abandoned features' dirs that nothing has open, never by age. A dir with no record is reported as unowned and kept.
- Merge into `main` with git from the main checkout, only after the gates pass. Then record it: `forgectl adopt-merged <id> --commit <sha>`.
- Push `main` to origin when the network allows.
- Remove the worktree with `git worktree remove` once the branch is merged.
- Keep disk above 40 GB. Every worker builds in `$HOME/tmp/monorepo-ci-user/<worktree name>`, the one root, derived from its worktree path. Never invent another dir name. The `trap` in the command above removes the dir when the shell ends. Remove it by hand with `rm -rf` on that path if the shell was killed. The shared compile store setup is `loop-shared-compile-store-for-hand-runs` in the plan.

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
