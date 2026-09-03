# forgectl × opencode adapter

opencode is the third surface this repo's plugin serves, alongside the
[Claude Code](../claude/forgectl/README.md) and Codex bundles. Unlike those
two, opencode gets **no materialized copy**: opencode reads the project tree
live — commands and plugins are loaded from files on disk at startup, with no
version-keyed cache and nothing to refresh — so it can consume
`plugins/common/` directly. There is no opencode bundle under `plugins/` to
regenerate and no opencode version to bump.

Three surfaces, and how this adapter wires each:

1. **Commands** — opencode command names come from filenames, and the shared
   commands are named `status.md`, `next.md`, `add.md`, `done.md`,
   `demo-loop.md`, … — bare names that would collide with other tools'
   `/status`, `/add`, `/done`, `/next` and so on. They are therefore exposed as
   `forgectl-<name>.md` (`/forgectl-status`, `/forgectl-next`, …), with the
   demo loop at `/forgectl-demo-loop`. The repo-level `.opencode/commands/`
   symlinks are committed; `install.sh` mirrors the same links into
   `~/.config/opencode/commands/`.
2. **Hook plugin** — the closest opencode analog of the Claude Stop hook is a
   plugin listening on `session.idle`. `forgectl-trunk-check.ts` runs
   `plugins/common/scripts/trunk-clean-check.sh` when the session goes idle and
   refuses to let it end with work stranded in the trunk working tree or
   committed under no live claim — same script, same exit-code contract. The
   repo's own sessions pick it up through the committed symlink
   `.opencode/plugins/forgectl-trunk-check.ts`; `install.sh` copies it (not
   symlinks it — the file bakes in its repo root, see below) into
   `~/.config/opencode/plugins/` for global sessions.
3. **Agent definition** — `plugins/opencode/forgectl-demo-loop.md` is the
   opencode coordinator contract for the demo loop, committed as a symlink at
   `.opencode/agent/forgectl-demo-loop.md` and installed as a real file at
   `~/.config/opencode/agent/forgectl-demo-loop.md` by `install.sh`.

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

## Two loop entry points, and which one this is

The agent-driven mode from the `/forgectl-demo-loop` command is **a demo of
the plugin stopgap loop**, not the production loop: one bounded turn per
invocation, an OS scheduler re-invoking it is what makes it continuous,
tracked as `plugin-loop-stopgap` in the plan. It exists to show forgectl's own
primitives (claim, worktree, sync, merge) working end to end without also
standing up `workctl` — every step is a bare `forgectl` call, nothing else. It
is distinct from `workctl run`'s continuous loop, the actual production
target, which waits for future work (sleeps and rechecks on no ready work
rather than exiting), runs until an explicit bound or SIGTERM, and carries a
real supervisor with durable claim/execution correspondence — see "The
continuous loop: `workctl run`" in the root `docs/architecture.md`.
`workctl-continuous-loop` has already landed — `workctl run` is real, not a
stub — but this repo does not yet dogfood its own unattended work through it,
since `workctl-resumable-workers` (durable claim/execution correspondence
across a supervisor restart) has not landed; this demo stopgap is retained
alongside `workctl run`, not deleted by its landing, and is retired only once
both are dogfooded here. Nothing in it is load-bearing for workctl.

The single surface is **the demo loop command** — `/forgectl-demo-loop`, a
committed symlink in `.opencode/commands/` to the canonical copy at
`plugins/common/commands/demo-loop.md` (the same file the sync script
materializes into both vendor bundles, so every host runs the same protocol).
opencode reads command files directly, so the symlink is live. The agent
definition above is the coordinator contract that executes that command:
re-read forgectl state, claim the wave with named `FORGECTL_AGENT` identities,
spawn a subagent (Task) per claimed feature into its `../wt-<id>` worktree,
record semantic checkpoints, merge only with `gate`, and cycle until the
operator cancels.

The agent and hook-plugin symlinks are committed under `.opencode/`, so this
repo dogfoods the loop from its own tree without a global install; `install.sh`
is only for sessions outside the repo.

To start the demo loop headlessly:

```sh
opencode run --command forgectl-demo-loop
```

or select the coordinator agent explicitly:

```sh
opencode run --agent forgectl-demo-loop --command forgectl-demo-loop
```

Each invocation runs **one bounded turn** — cycling reconcile → dispatch →
collect → merge, spawning a subagent per claimed feature, ending only when the
operator cancels — and an OS scheduler's re-invocation is what continues the
loop. Wave size is forgectl's call: dispatch the whole touchpoint-approved wave
(`select-batch --explain` is the deterministic concurrency boundary), never
manufacture parallelism beyond it — in this repo `parallel_safe` is false on
every feature, so waves are typically one feature at a time, widening
automatically as the plan's parallel policy widens. The recipes below are the
scheduler entries for that continuation, exactly like the Claude and Codex
entries:

```sh
# tmux session
tmux new-session -d -s forgectl-demo-loop 'while true; do opencode run --command forgectl-demo-loop; sleep 300; done'

# systemd timer (see the claude README's systemd unit for the shape)

# cron, every 5 minutes
*/5 * * * * cd /path/to/repo && opencode run --command forgectl-demo-loop >> /tmp/forgectl-demo-loop.log 2>&1
```

After any restart the new root rebuilds the worker pool from forgectl's durable
records — `forgectl show-plan`, `worktree-status`, `show-ready`, claims,
branches, CI — never from the previous model's memory; claims survive because
the lease runs 4 hours from `claimed_at` and is renewed by claiming again at a
checkpoint. The `session.idle` hook plugin above guards the same invariants
the Claude Stop hook does: no session ends with work stranded in the trunk
working tree or committed in a feature worktree no live claim covers.