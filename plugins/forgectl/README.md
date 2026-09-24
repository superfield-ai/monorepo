# forgectl agent plugin (private)

**Not published to any public marketplace** — discovered only through this repo's own private local marketplaces (see Installing below). This is a plugin for repos that use `forgectl` (from this repo) as their local task-planning tool instead of GitHub Issues/Projects, and push directly to the trunk branch on GitHub purely as a backup mirror — no PR review workflow.

It bundles:

- **One shared set of native skills** under `skills/`: `status`, `next`, `add`, `spec`, `replan`, `capture`, `done`, `backup`, and `demo-loop`. Claude Code and Codex install this same plugin root and expose the skills using their own invocation syntax. OpenCode's command files are symlinks to these same `SKILL.md` files, so every host reads one committed workflow body.
- **Antigravity plugin surface**: the root `plugin.json`, `agents/`, `rules/`, `hooks.json`, and shared `skills/` expose the same source to Antigravity 2.0, Antigravity CLI, and Antigravity IDE. Run `bash plugins/forgectl/antigravity-install.sh` for a workspace-local install or `agy plugin install plugins/forgectl` for a managed install.
- **Two manifests in one package**: `.claude-plugin/plugin.json` and `.codex-plugin/plugin.json`. The Claude and Codex marketplace entries both resolve to `plugins/forgectl`; each installer reads its own manifest and copies the package into its own cache. Those vendor-owned cache snapshots remain separate, but the repository and authoring workflow contain no materialized vendor copies.
- **Small vendor adapters only where the hosts differ**: Claude's `Stop` hook and OpenCode's `session.idle` plugin plus coordinator metadata. The OpenCode coordinator does not restate the loop protocol; the `demo-loop` skill owns it.
- **An automatic trunk push**, built into `merge-feature` itself: right after a successful merge (with an `origin` remote configured), `forgectl merge-feature <id>` pushes the trunk branch to `origin`. This lives in the binary rather than a plugin hook, so it fires for every caller — Claude Code, a `workctl`-supervised loop, a bare shell — not just Bash commands Claude runs directly. `--no-push` keeps a merge fully local, and `forgectl backup` is the same push run by hand — one code path, so the manual and automatic pushes cannot disagree about what pushing the trunk means. It mirrors **trunk commits, and only those**: an unmerged feature branch, and the plan store itself (a sibling git repository with its own history, outside this one), are not covered by it.
- **A trunk-hygiene hook** (`Stop`) that won't let a session end silently with work stranded in the trunk working tree. It runs `forgectl tree-status` and matches exit 1 exactly — the code that means "on trunk, in the main checkout, and dirty"; 0, 128 and anything else are all left alone — and, when trunk is dirty, asks Claude to `forgectl capture` it first — the case forgectl's own loop has no route for, since `merge-feature` merges a branch and never commits a working tree. It never fails the session: it declines via the Stop hook's JSON channel and always exits 0, so a misconfigured or unrecognised setup is a no-op rather than a wedged session. See `scripts/trunk-clean-check.sh`.

## Two loop entry points: a demo and the production loop

There are now two genuinely different ways to run this repo's plan unattended, and they are not interchangeable:

- **`demo-loop`** (`/forgectl:demo-loop` in Claude Code, `$forgectl:demo-loop` in Codex, and `/forgectl-demo-loop` in OpenCode) runs a continuous coordinator in the host session. It keeps up to the requested `max_jobs` features active, subject to host capacity and the plan's concurrency rules, collects workers individually, and refills free slots after every completion. It continues into newly unblocked features until canceled or an explicit user limit is reached. No OS scheduler is required between features. This remains a demo of forgectl primitives: the host owns its workers, and recovery after host-session loss requires reconciling actual workers and claims.
- **workctl's continuous loop** (`workctl run`, landed by `workctl-continuous-loop`) — the actual production target. A single long-running process that **waits for future work**: on no ready work it logs and sleeps `--idle-timeout` rather than exiting, keeps a per-unit timeout and capped-backoff retry for infra hiccups, carries durable claim/execution correspondence across a supervisor restart, and runs until an explicit `--limit`/`--max-idle` bound or `workctl supervisor stop` (SIGTERM). See "The continuous loop: `workctl run`" in the root `architecture.md`.

**The demo is retained alongside `workctl run`, not deleted by it.** `workctl-continuous-loop` has landed, but the demo is only retired once `workctl run` passes the required dogfooding on this repo (see the stopgap retirement criteria in the plan) — until then, the `demo-loop` skill is also how an unattended session on this repo actually runs, and nothing in it is load-bearing for workctl in the meantime. `tests/plugin_command_surface.rs` guards the forgectl/workctl commands both loops name against the real CLI surface, so a retired or renamed subcommand fails the workspace build rather than an agent session.

## Installing in Claude Code

This plugin isn't listed anywhere — it's discovered through a private local marketplace that lives in this same repo (`.claude-plugin/marketplace.json` at the repo root, named `superfield-forgectl`), not published anywhere.

**Persistent (recommended)** — one-time setup, survives across sessions on this machine:
```
/plugin marketplace add /path/to/superfield/ctl
/plugin install forgectl@superfield-forgectl
```
Note: this **copies** the plugin into `~/.claude/plugins/cache/` at install time — it does not run in place. Editing the source has no effect on an already-installed copy, and picking the edits up takes more than one step. Read *Version-keyed cache* below before you change anything under `plugins/forgectl/`.

**Try it for one session without installing anything** (always reflects the current files, no update step needed) — the honest way to test a plugin edit:
```
claude --plugin-dir plugins/forgectl
```

Either way, the repo you run Claude Code in needs a forgectl plan store — the sibling `<repo-root>.plan` directory, created by the first mutating `forgectl` command (see the root `architecture.md` for how `forgectl` itself is used) — and an `origin` git remote for `merge-feature`'s automatic push to have somewhere to go.

## Installing in Codex

The same package is available from the repository's Codex marketplace at
`.agents/plugins/marketplace.json`; both marketplace files point at this one
plugin root:

```
codex plugin marketplace add /path/to/superfield/ctl
codex plugin add forgectl@superfield-forgectl
```

Codex discovers every directory under `skills/` as a namespaced native skill,
including `$forgectl:demo-loop`. It ignores Claude's manifest and hook files.

When changing a shared skill, bump both manifests: the Claude version and the
Codex `+codex.<cachebuster>` build metadata. Reinstall the Codex plugin and
begin a new thread before testing the changed skill.

## Version-keyed cache

An installed plugin is served from

```
~/.claude/plugins/cache/<marketplace>/<plugin>/<version>/
```

The last path segment is the `version` field in `.claude-plugin/plugin.json`, and the directory is a byte-exact frozen copy of `plugins/forgectl/` as it stood when that version was installed. **A local marketplace changes none of this.** The marketplace manifest is read in place from the repo, which makes it easy to assume the plugin is too; it isn't, and that gap is the whole trap.

So: **editing plugin content without bumping the version leaves the cache serving the old copy.** The version number is the only thing compared. That is measured, not inferred — see *What was actually tested*: a plugin whose files changed while its version stayed put came through a marketplace update, a plugin update and a reinstall completely unaltered, with a since-deleted script still sitting in the cache afterwards.

That cost two bugs before anyone worked out they were one bug. A `PostToolUse` hook kept invoking `scripts/backup-push.sh` for 21 hours and 682 failed firings after that script was deleted from source, because the deleting commit didn't bump the version; and `/forgectl:next` served content predating the same session's edits to `skills/next/SKILL.md`, because those edits didn't either. One stale directory, one symptom that looked like a hook bug and one that looked like a skill bug.

If you are chasing the hook flavour of this, know that it does not always look like a stale file. All 682 firings failed with `not found` and exit 127, because `${CLAUDE_PLUGIN_ROOT}` had resolved to the **source** directory while the hook entry itself came from the cached copy. A stale hook can therefore point somewhere the verification diff below will never look.

**The bump is checked, not remembered.** `scripts/check-plugin-version.sh` fails when any plugin's content has changed since the commit that last set its version, and also when a version number that plugin has already published is used again. It runs inside `cargo test --workspace`, which is both this repo's gate and the command `merge-feature` runs before a merge, and again as its own CI job. To ask it directly:

```
scripts/check-plugin-version.sh
```

It reads committed history, so it answers for `HEAD` and not for your working tree — commit first. It is an invariant about the tip rather than a diff of your last push, so it keeps failing on every later commit until the bump actually lands.

### Forcing a refresh

Bumping is necessary but not sufficient. The bump only decides what a refresh *would* copy; nothing copies until something asks. With the version bumped in source and no command run, the cache and the installed version both stay exactly where they were.

The command that does the work is the update:

```
claude plugin marketplace add /path/to/superfield/ctl        # only if the registered path is stale
claude plugin update forgectl@superfield-forgectl --scope local
```

Inside a running session the same two actions are `/plugin marketplace add …` and the update in the `/plugin` UI. Pick the scope the plugin was installed at — `claude plugin list --json` reports it; this repo installs at `local`.

Then confirm it took, rather than trusting that it did:

```
diff -rq ~/.claude/plugins/cache/superfield-forgectl/forgectl/<the-new-version>/ \
         plugins/forgectl/
```

Silence means the installed plugin is the source. Anything else means you are still running the snapshot.

Finally, **restart the session** — the CLI says so itself when it updates. A reload picks commands and skills up quickly but is slower with hooks; see below.

### What was actually tested

Run against Claude Code 2.1.241 on a scratch marketplace built for the purpose, so these are observations rather than deductions from install logs:

- **A bump alone turns nothing over.** Version moved in source, no command run: the cache gained no directory and `claude plugin list` still reported the old version. This also matches the record here — nine bumps (0.2.0 through 0.4.2, then 0.6.x and 0.7.x) came and went while the cache held only 0.1.0 and 0.5.0.
- **A same-version content change is invisible to every refresh.** With files changed and the version left alone, `marketplace update` reported success, `plugin update` reported "already at the latest version", and `install` reported "already installed" — and the cached copy did not change by a single byte, deleted files included. There is genuinely nothing for a refresh to replace: the directory for that key already exists.
- **`marketplace update` alone is not enough**, even after a bump. It refreshes the catalogue; it does not install. The new version directory appeared only at `plugin update`.
- **`install` on an already-installed plugin is a no-op**, so it cannot be the step you rely on. This is worth knowing before you run the verification diff and misread "nothing changed" as "the refresh failed to help".
- **Superseded versions are kept, not deleted.** The old directory gets an `.orphaned_at` stamp and stays on disk with all its content. On this machine an orphaned `0.1.0` still holds the `backup-push.sh` that source deleted in August.
- **Re-using a version number resurrects the old snapshot.** Taking a plugin 1.0.0 → 1.1.0 → 1.0.0, with different content each time, the CLI cheerfully reported "updated from 1.1.0 to 1.0.0" and then served the content from the *first* 1.0.0 — two generations stale. A version that has ever been published is not a usable key again, which is why the check refuses one rather than merely requiring the number to differ.

- **The registered marketplace path can go dead.** `~/.claude/plugins/known_marketplaces.json` records the absolute directory you first added, and this repo was renamed `mini` → `ctl`, which left `update` pointing at a path that no longer existed. Re-`add`ing at the current path repoints the existing registration in place rather than creating a duplicate — also checked here, and it is what unstuck this machine.

One thing that comes from the incident logs rather than that experiment, and is weaker for it: **hooks lag a refresh.** After the one cache turnover on record the skill listing reflected the new version within three seconds, while the stale hook kept firing. `/reload-plugins` was typed at 00:11:28; the hook fired seven more times after that, and the `Reloaded: 1 plugin · 8 skills · 6 agents · 1 hook` confirmation only appeared at 00:13:10. So the reload does fix it, but not at the moment you type it — wait for the confirmation, or just restart.

## Finding the binary

Every command resolves `forgectl` the same way, first hit wins:

1. `$FORGECTL_BIN`
2. `<repo-root>/target/release/forgectl`
3. `forgectl` on `PATH`

**The plugin builds nothing.** Producing a binary is the operator's job; the plugin only finds one that already exists.

Entry 2 is a probe, not an assumption. In a repo that doesn't build a binary the path simply doesn't exist and resolution falls through at no cost.

`target/debug` is excluded at every position, deliberately: a build sitting in a tree someone is editing is not a build anyone decided was good enough, and resolution has no way to tell the difference. A release build is one somebody had to promote.

This plugin builds nothing and knows nothing about how the binary it finds was produced. Which build a repo should be running, and when it gets replaced, is that repo's business.

## Replanning is capability-gated

The `replan` skill covers the commands that re-wire the DAG — dependency edges, parallelism, `bump`/`bump-now`, taking work back out of a group, reopening work someone dropped. `forgectl` refuses those unless the caller holds the `replan` capability, and it is **not** granted by default: an agent handed one feature to implement shouldn't be able to reorder the plan it was handed a slice of. Putting new work *into* a group is not in that set — `group-add-feature` and `group-add-child` need only `plan`, which is granted by default.

Grant it for a single command, deliberately:

```
FORGECTL_CAPS=all forgectl add-dependency f12 --depends-on f7
```

`forgectl show-capabilities` reports what the current caller holds. The full model — `spec`/`plan`/`replan`, the three states of `FORGECTL_CAPS`, and why this is a guardrail rather than a security boundary — is documented under *Capabilities* in the root `architecture.md`. The plugin's own rule is in the loop command: **an agent that hits the gate writes up the commands and hands them to the user rather than granting itself the capability.**

## Scope

- The automatic push targets whatever `forgectl show-default-branch`/`forgectl show-default-branch` would report — `merge-feature` asks its own database for the configured trunk rather than hardcoding a branch name, so it stays correct whatever a project calls its trunk.
