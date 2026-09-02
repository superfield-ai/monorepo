# forgectl × opencode adapter

opencode is the third surface this repo's plugin serves, alongside the
[Claude Code](../claude/forgectl/README.md) and Codex bundles. Unlike those
two, opencode gets **no materialized copy**: opencode reads the project tree
live — commands, skills and plugins are loaded from files on disk at startup,
with no version-keyed cache and nothing to refresh — so it can consume
`plugins/common/` directly. There is no opencode bundle under `plugins/` to
regenerate and no opencode version to bump.

Three surfaces, and how this adapter wires each:

1. **Commands** — opencode command names come from filenames, and the shared
   commands are named `status.md`, `next.md`, `add.md`, `done.md`, …  — bare
   names that would collide with other tools' `/status`, `/add`, `/done`,
   `/next` and so on. They are therefore exposed as `forgectl-<name>.md`
   (`/forgectl-status`, `/forgectl-next`, …). The repo-level `.opencode/commands/`
   symlinks are committed; `install.sh` mirrors the same links into
   `~/.config/opencode/commands/`.
2. **Skills** — opencode loads skills from `plugins/common/skills` via the
   repo's `opencode.json` (`"skills": {"paths": ["plugins/common/skills"]}`),
   and `install.sh` links `~/.config/opencode/skills/forgectl-workflow` at the
   shared skill for sessions outside the repo.
3. **Hook plugin** — the closest opencode analog of the Claude Stop hook is a
   plugin listening on `session.idle`. `forgectl-trunk-check.ts` runs
   `plugins/common/scripts/trunk-clean-check.sh` when the session goes idle and
   refuses to let it end with work stranded in the trunk working tree or
   committed under no live claim — same script, same exit-code contract. The
   repo's own sessions pick it up by pointing opencode at `.opencode/plugins/`;
   `install.sh` copies it (not symlinks it — the file bakes in its repo root,
   see below) into `~/.config/opencode/plugins/` for global sessions.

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

## Continuous loop

The continuous agent-driven mode from the shared skill is **interim stopgap
scaffolding** (tracked as `plugin-loop-stopgap` in the plan): it exists because
workctl is not yet dogfoodable, it drives the loop with forgectl primitives
only, and it is retired when `workctl-continuous-loop` and
`workctl-resumable-workers` are dogfooded on this repo. Nothing in it is
load-bearing for workctl. The durable piece (structured wave dispatch via
`forgectl lease-batch`) is planned separately, not implemented here.

Two surfaces make opencode an executable host of that loop:

1. **The agent definition** — `plugins/opencode/forgectl-loop.md` (installed as
   a real file at `~/.config/opencode/agent/forgectl-loop.md` by `install.sh`).
   It is the coordinator contract: one bounded reconciliation turn — re-read
   forgectl state, claim the wave with named `FORGECTL_AGENT` identities,
   dispatch subagents per feature into their `../wt-<id>` worktrees, record
   semantic checkpoints, merge only with `gate`, end in `WAIT` (reporting
   `forgectl idle-work`), never STOP on idle.
2. **The loop command** — `/forgectl-loop`, a committed symlink in
   `.opencode/commands/` to the claude bundle's `commands/loop.md` (the
   canonical copy lives at `plugins/common/loop-command/loop.md`; the claude
   bundle owns it because the sync script regenerates `commands/` from
   `plugins/common/commands/`, and codex has no command surface). opencode
   reads command files directly, so the symlink is live.

To start the stopgap loop headlessly:

```sh
opencode run "/forgectl:loop"
```

or select the coordinator agent explicitly:

```sh
opencode run --agent forgectl-loop "/forgectl:loop"
```

That invocation runs **one bounded turn** — when nothing is ready it reports
`idle-work` and ends. The perpetuity comes from an OS scheduler re-invoking
it, exactly like the Claude and Codex entries:

```sh
# tmux session
tmux new-session -d -s forgectl-loop 'while true; do opencode run "/forgectl:loop"; sleep 300; done'

# systemd timer (see the claude README's systemd unit for the shape)

# cron, every 5 minutes
*/5 * * * * cd /path/to/repo && opencode run "/forgectl:loop" >> /tmp/forgectl-loop.log 2>&1
```

A bounded turn must never be expected to survive external termination. After
any restart the new root rebuilds the worker pool from forgectl's durable
records — `forgectl show-plan`, `worktree-status`, `show-ready`, claims,
branches, CI — never from the previous model's memory; claims survive because
the lease runs 4 hours from `claimed_at` and is renewed by claiming again at a
checkpoint. The `session.idle` hook plugin above guards the same invariants
the Claude Stop hook does: no session ends with work stranded in the trunk
working tree or committed in a feature worktree no live claim covers.