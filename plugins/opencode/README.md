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

One invocation keeps a capped worker pool running until canceled or a user limit is reached. Include the desired concurrent-job cap in the request; otherwise the shared skill uses available host worker slots, or two workers when the host exposes no limit. The coordinator refills free slots as individual features finish. Plan dependencies and touchpoints may keep the active count below the cap.

An OS scheduler is optional recovery for a lost host session, not the mechanism for advancing to the next feature. Avoid overlapping coordinator invocations against the same worker pool.

The shared skill defines restart, claim, wave, and merge behavior. The
`session.idle` adapter only applies the shared trunk-clean hook when OpenCode
goes idle.

The same source directory is also an Antigravity plugin. Antigravity loads the
root `plugin.json`, shared `skills/`, `agents/`, `rules/`, and `hooks.json` from
`plugins/forgectl`. For a workspace-local install, run:

```sh
bash plugins/forgectl/antigravity-install.sh
```

For a managed Antigravity CLI or IDE install, use:

```sh
agy plugin install plugins/forgectl
```
