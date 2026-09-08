# forgectl × opencode adapter

opencode is the third surface this repo's plugin serves, alongside the
[Claude Code](../claude/forgectl/README.md) and Codex bundles. Unlike those
two, opencode gets **no materialized copy**: opencode reads the project tree
live — commands and plugins are loaded from files on disk at startup, with no
version-keyed cache and nothing to refresh — so it can consume
`plugins/common/` directly. There is no opencode bundle under `plugins/` to
regenerate and no opencode version to bump.

Two surfaces, and how this adapter wires each:

1. **Commands** — opencode command names come from filenames, and the shared
   commands are named `status.md`, `next.md`, `add.md`, `done.md`, … — bare
   names that would collide with other tools' `/status`, `/add`, `/done`,
   `/next` and so on. They are therefore exposed as `forgectl-<name>.md`
   (`/forgectl-status`, `/forgectl-next`, …). The repo-level
   `.opencode/commands/` symlinks are committed; `install.sh` mirrors the same
   links into `~/.config/opencode/commands/`.
2. **Hook plugin** — the closest opencode analog of the Claude Stop hook is a
   plugin listening on `session.idle`. `forgectl-trunk-check.ts` runs
   `plugins/common/scripts/trunk-clean-check.sh` when the session goes idle and
   refuses to let it end with work stranded in the trunk working tree or
   committed under no live claim — same script, same exit-code contract. The
   repo's own sessions pick it up through the committed symlink
   `.opencode/plugins/forgectl-trunk-check.ts`; `install.sh` copies it (not
   symlinks it — the file bakes in its repo root, see below) into
   `~/.config/opencode/plugins/` for global sessions.

opencode previously also carried a coordinator *agent* definition
(`plugins/opencode/forgectl-demo-loop.md`) that drove an unattended,
scheduler-re-invoked loop against forgectl primitives — the opencode entry
point for the interim `plugin-loop-stopgap`. That stopgap is retired
(`stopgap-retirement`): this repo's unattended, continuous work now runs
through `workctl run` (see "The continuous loop: `workctl run`" in the root
`docs/architecture.md`), and opencode carries no loop-driving surface of its
own — `/forgectl-demo-loop`'s one-shot demo of forgectl's primitives is a
Claude/Codex-only command (`plugins/common/commands/demo-loop.md`) now.

## Install

```sh
bash plugins/opencode/install.sh
```

Idempotent: already-pointing symlinks are left alone. Refuses (exit 2) to
replace a symlink pointing elsewhere or a real file standing where a link
should go, mirroring `install-vendor-adapter.sh`.

## Why install.sh copies the hook plugin instead of symlinking it

The plugin resolves the repo root relative to its own file (two levels up from
`plugins/opencode/`) so it works from the repo tree; `install.sh` rewrites the
`__REPO_ROOT__` constant to the absolute repo path while copying it, so the
copy in `~/.config/opencode/plugins/` keeps working even if the file is no
longer reachable from the repo tree. A symlink would resolve its target's
neighbors — the repo tree — which is exactly the relocation the baked-in path
exists to survive.

## The demo command

`/forgectl-demo-loop` is a committed symlink in `.opencode/commands/` to the
canonical copy at `plugins/common/commands/demo-loop.md` (the same file the
sync script materializes into the Claude and Codex vendor bundles, so every
host runs the same one-shot walkthrough of forgectl's primitives). opencode
reads command files directly, so the symlink is live:

```sh
opencode run --command forgectl-demo-loop
```

It runs **one bounded turn** — pick work, claim it, work a worktree, sync,
merge — and stops; nothing re-invokes it, and it is not meant to be wrapped in
a scheduler. For unattended, continuous work on this repo's own plan, run
`workctl run` instead (see "The continuous loop: `workctl run`" in the root
`docs/architecture.md`) — it waits for future work, runs until an explicit
bound or SIGTERM, and carries a real supervisor with durable claim/execution
correspondence. The `session.idle` hook plugin above guards the same
invariants the Claude Stop hook does regardless of which of the two ran: no
session ends with work stranded in the trunk working tree or committed in a
feature worktree no live claim covers.