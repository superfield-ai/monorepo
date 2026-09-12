# forgectl × opencode adapter

OpenCode is the third surface served by the shared [`forgectl`](../forgectl)
plugin source. It gets **no materialized workflow copy**: OpenCode reads the
project tree live. Its command entries are thin naming adapters that include
the same native skills Claude Code and Codex install. There is no duplicated
workflow body, no OpenCode plugin bundle to regenerate, and no OpenCode
version to bump.

Three surfaces, and how this adapter wires each:

1. **Commands** — OpenCode 1.18 resolves a command's name from its loaded
   Markdown metadata; symlinking a shared skill therefore exposes its bare
   `name` (`/status`, `/add`, …), regardless of the symlink filename. The
   committed `.opencode/commands/forgectl-<name>.md` adapters declare the
   namespaced name, include `plugins/forgectl/skills/<name>/SKILL.md` with
   OpenCode's `@file` syntax, and forward `$ARGUMENTS`. `install.sh` copies
   those tiny adapters into `~/.config/opencode/commands/`, replacing the
   skill reference with an absolute path so it also works in other repos.
2. **Hook plugin** — the closest opencode analog of the Claude Stop hook is a
   plugin listening on `session.idle`. `forgectl-trunk-check.ts` runs
   `plugins/forgectl/scripts/trunk-clean-check.sh` when the session goes idle and
   refuses to let it end with work stranded in the trunk working tree or
   committed under no live claim — same script, same exit-code contract. The
   repo's own sessions pick it up through the committed symlink
   `.opencode/plugins/forgectl-trunk-check.ts`; `install.sh` copies it (not
   symlinks it — the file bakes in its repo root, see below) into
   `~/.config/opencode/plugins/` for global sessions.
3. **Agent definition** — `plugins/opencode/forgectl-demo-loop.md` selects
   OpenCode's coordinator mode without restating the shared demo-loop
   protocol. It is committed as a symlink at
   `.opencode/agent/forgectl-demo-loop.md` and installed as a real file at
   `~/.config/opencode/agent/forgectl-demo-loop.md` by `install.sh`.

## Install

```sh
bash plugins/opencode/install.sh
```

Idempotent: adapters carrying forgectl's ownership marker are refreshed in
place. Refuses (exit 2) to replace a symlink pointing elsewhere or an
unmarked real file standing where an adapter should go. Direct-to-skill links
from the previous installer are migrated automatically.

## Why install.sh copies the hook plugin instead of symlinking it

The plugin resolves the repo root relative to its own file (two levels up from
`plugins/opencode/`) so it works from the repo tree; `install.sh` rewrites the
`__REPO_ROOT__` constant to the absolute repo path while copying it, so the
copy in `~/.config/opencode/plugins/` keeps working even if the file is no
longer reachable from the repo tree. A symlink would resolve its target's
neighbors — the repo tree — which is exactly the relocation the baked-in path
exists to survive.

## Two loop entry points, and which one this is

`/forgectl-demo-loop` includes the canonical
`plugins/forgectl/skills/demo-loop/SKILL.md`. That skill owns the full
demo protocol and its distinction from the production `workctl run` loop; the
OpenCode agent file only selects coordinator mode.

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

Each invocation runs one bounded turn. Use an OS scheduler to re-invoke it:

```sh
# tmux session
tmux new-session -d -s forgectl-demo-loop 'while true; do opencode run --command forgectl-demo-loop; sleep 300; done'

# systemd timer (see the claude README's systemd unit for the shape)

# cron, every 5 minutes
*/5 * * * * cd /path/to/repo && opencode run --command forgectl-demo-loop >> /tmp/forgectl-demo-loop.log 2>&1
```

The shared skill defines restart, claim, wave, and merge behavior. The
`session.idle` adapter only applies the shared trunk-clean hook when OpenCode
goes idle.
