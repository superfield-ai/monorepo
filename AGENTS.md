# Working in the Superfield monorepo

This file holds instructions only. Every fact, decision, and rule lives in a canonical document. Never add one here. See "Where facts live" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 3.

## Read first

1. [docs/engineering-strategy.md](docs/engineering-strategy.md). It is the plan of record.
2. The `AGENTS.md` of the product you are changing, such as [platform/AGENTS.md](platform/AGENTS.md), [ctl/AGENTS.md](ctl/AGENTS.md), or [blueprint/AGENTS.md](blueprint/AGENTS.md).
3. That product's canonical documents in its own `docs/` folder.

Search the canonical documents before you ask the owner anything. Ask only when a request contradicts them. Record every owner decision in the canonical document it changes.

## The loop

Run every command from the repository root. The loop runs `forgectl`, `workctl`, and `flowd` from `PATH`. ctl's code is at `ctl/`. ctl's own install script installs the binaries, never a build in this checkout.

```sh
export PATH=~/.local/bin:~/.bun/bin:$PATH
forgectl show-plan                   # what is ready, in pick order
forgectl show-feature <id>           # criteria, test plan, handoff
workctl work --feature <id> --vendor claude --flow develop-feature --sync --timeout 3600
forgectl check-merge-ready <id>
forgectl merge-feature <id> --no-push
git push origin main                 # when the network allows
```

- Agents always run in the plan's workctl sandbox. Never pass `--no-sandbox`. Set the sandbox with the command in "Running the loop unattended" in section 5, which records the image, egress list, and limits.
- Read the agent's reply before you merge. `DONE` names the commit and the files. `BLOCKED` names an owner decision or a ctl change.
- Never merge a blocked feature. Record the decision in the canonical document, or file the ctl feature. Then run `workctl work` again.
- Run `forgectl sync-all` only from the main checkout, never from a worktree.
- Run `bash scripts/ci-gates.sh fast` before you commit.
- When you change tests or CI, run the gates in the CI image as your own user, never as root and never `--privileged`. The image refuses uid 0. Which modes pass by hand is in "What CI evidence covers" in section 4.

```sh
docker build -t monorepo-ci -f ci/Dockerfile .
d=$HOME/tmp/monorepo-ci-user && mkdir -p "$d/home" "$d/target"
g=$(git rev-parse --path-format=absolute --git-common-dir)
docker run --rm --network none --user "$(id -u):$(id -g)" -v "$PWD:$PWD" -w "$PWD" -v "$g:$g:ro" \
  -v "$d:$d" -e HOME="$d/home" -e CARGO_TARGET_DIR="$d/target" \
  -v ~/.cargo/registry:/usr/local/cargo/registry:ro -v ~/.cargo/git:/usr/local/cargo/git:ro \
  monorepo-ci bash scripts/ci-gates.sh fast
```

- Run up to three CI runs at once, and merge each one in turn. A run counts only if its base is current trunk at merge time. Rerun a lost run with `forgectl run-ci <id>`. See "What CI evidence covers" in section 4.
- Keep disk above 40 GB. Delete a merged branch's cache partition and worktree `target/` through a container. Give a parallel worker a private `CARGO_TARGET_DIR`. See "Running the loop unattended" in section 5.
- Never run ctl binaries from a build of `ctl/`. ctl's install script installs them. See "The ctl import" in section 3 and "Running the loop unattended" in section 5 of [docs/engineering-strategy.md](docs/engineering-strategy.md).
- Plan edits run with `FORGECTL_CAPS=spec,plan,replan`. Run `forgectl show-capabilities` to see what you hold.

## Harness defects

File any forgectl, workctl, or flowd defect as a feature in this plan, in the `consumer-findings` group. ctl's plan joined this one on 22 October 2026 (`ctl-import-plan-store`). Pin the root cause in ctl's code under `ctl/` first. See "The ctl import" in [docs/engineering-strategy.md](docs/engineering-strategy.md) section 3. Give the feature criteria, a test plan with a defeat run, and a handoff that names files and lines.

Until the fix lands, note the workaround in the feature's handoff in this plan. Remove the note once the ctl build on `PATH` contains the fix.

## Where the rules are

All in [docs/engineering-strategy.md](docs/engineering-strategy.md) unless noted.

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
| What each forgectl capability allows, and who grants `gate`    | "Capabilities" in section 4                            |
| ctl binaries on `PATH`, flowd, and worktree paths              | "Running the loop unattended" in section 5             |
| The agent sandbox: image, egress list, and limits              | "Running the loop unattended" in section 5             |
| Handoffs and the five questions every feature answers          | Section 7                                              |
