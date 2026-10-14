# Working in this repo

Only what the tools cannot tell you at the moment it matters. Everything
forgectl already prints — why a command refused, what to run instead — is not
repeated here.

## Start here

- Run `forgectl show-plan` before anything else. It prints the DAG, the next
  feature, what is ready now, and the command loop.
- `forgectl` is the source of truth for what to work on and what is done.
- There are no GitHub Issues, no pull requests, no code-review gate. Do not
  propose a PR-based workflow.
- Do not pick priority from the git log, from `TODO`s, or from what looks
  urgent — take it from the plan.

## Two binaries, two jobs

This repo dogfoods its own binary: the tool driving your workflow is the tool
you are modifying. A broken `target/debug/forgectl` takes the workflow down with
it, and you cannot run `/forgectl:next` or `/forgectl:done` to recover.

- `target/debug/forgectl` — the build **under test**. Changes go here. Rebuilt by
  every `cargo build`.
- `target/release/forgectl` — the build **you dogfood with**. Drives the plan.
  Rebuilt only when you decide the tree is good enough.
- Binary resolution order: `$FORGECTL_BIN`, then
  `<repo-root>/target/release/forgectl`, then `forgectl` on `PATH`. Never
  `target/debug`.
- So keeping `target/release/forgectl` current is the whole setup — nothing to
  export, nothing to install.
- Every command prints its version and build commit. If the plugin misbehaves,
  the banner tells you which build you are actually talking to.
- The `target/debug` exclusion is scar tissue, not fastidiousness. The plugin
  used to prefer that path so working *on* forgectl exercised local changes
  automatically; the effect was that a half-built binary broke the very
  commands you would use to fix it.

### This is where dogfooding lives

- Everything above and below — which build gets promoted, when to rebuild it,
  how to tell it went stale — is a property of *this checkout*, and belongs in
  this file.
- It does not belong in `plugins/forgectl/`. That plugin ships to repos that
  merely *use* forgectl: they have no `target/release` of their own, no
  release binary to promote, and no stake in which of two builds this repo is
  running. The plugin resolves a binary and says outright that it builds none;
  teaching it this repo's build discipline would be teaching every other repo
  a rule that cannot apply to it.
- So when promotion advice needs to change, it changes here. A plugin file is
  the wrong place to notice the release binary is stale, and editing one costs
  a version bump on top (see the hazard below).

### When to rebuild the release binary

- After merging a feature, once all three gates below are clean **and the tree
  is clean**, build the whole promoted set (forgectl, workctl, flowd, and the
  static forge-rustc-cache wrapper that `ci.rustc_cache: true` mounts):
  ```sh
  cargo release-all        # alias in .cargo/config.toml; plain `cargo build --release` is equivalent via default-members
  cargo release-rustc-cache # the wrapper, static glibc, into target/x86_64-unknown-linux-gnu/release
  scripts/check-release.sh # names every release binary that differs from trunk
  ```
- The wrapper is a second alias because it needs `--target` and
  `+crt-static`, which cannot share one cargo invocation with the three
  dynamic binaries. Static is what lets one host build run in any CI image
  whatever its libc. A forgectl in `target/release` finds it in the
  `--target` directory; an installed forgectl finds it beside itself.
- This is a judgement call, not a ritual.
- Too rare: the plugin misses commands you already merged. A stale release
  binary fails outright on command files using new subcommands (`capture`,
  `check-clean`, `import` all landed in one session).
- Too eager: you promote a binary you have not exercised.
- Rebuild *after* the merge commit exists, never mid-merge. `build.rs` stamps
  the sha it sees and suffixes `-dirty` when anything is uncommitted, so a
  build taken while the work is still in the working tree is stamped for the
  commit *before* the one it contains, and announces itself as a build nobody
  can identify — which is the single thing the banner exists to prevent. This
  has already happened: `target/release/forgectl` held every merged line of Rust
  yet reported `(37cc02f-dirty)`, a commit trunk had already moved past.
- The plugin's `done` skill will not do this for you. The plugin resolves the binary and
  says so outright: building it is the operator's job. The merge is the moment
  it matters, and nothing downstream of the merge will remind you.

### The release cycle: bump, tag, promote, restart, push

A merge that completes a plan group is a release. Every release does these
five things, in this order, and the rule is durable only where a tool
refuses when a step is missing — the record below says which steps refuse
today and which still rely on you.

1. **Bump the workspace version.** Every crate manifest in this workspace
   carries the same `version`; move them together, by minor for a group
   that added behaviour and by patch for one that only fixed it
   (`grep -rl '^version = "' --include=Cargo.toml . | grep -v target`,
   then `cargo metadata --offline` to refresh `Cargo.lock`). Commit the
   bump on trunk as its own commit. The plugin manifests are separate:
   bump them only when `plugins/forgectl/` changed (the hazard below), and
   `cargo test --workspace` refuses a plugin change without a bump.
2. **Promote.** `cargo release-all && cargo release-rustc-cache` from the
   clean tree at that commit, then `scripts/check-release.sh`. The banner
   must read the new version and the trunk sha, with no suffix. Then
   `scripts/install-release.sh` copies the three binaries and the wrapper
   to `~/.local/bin` (never root, never outside
   `$HOME`), so other sessions on `PATH` get the same build without pointing
   at `./target/release`.
3. **Restart flowd** (`systemctl --user restart flowd`) unless a CI run is
   in flight. The promoted file on disk is not the executor until the
   daemon is restarted; see "Promoting workctl and flowd".
4. **Tag.** The group tag `<group>/vYYYY.MM.DD` on the group's last branch
   head (next section), and the trunk tag `v<version>` on the bump commit:
   ```sh
   git tag -a v<version> -m "forgectl, workctl, flowd <version>"
   ```
5. **Push.** `./target/release/forgectl backup` pushes trunk and the
   `<group>/v*` tags; the trunk tag goes with `git push origin v<version>`
   until `backup` learns to send it.

What refuses: a plugin edit without a manifest bump (`cargo test`), a tag
for a commit with no green run (`release-tag`), a CI run against a flowd
older than the client (`sync-all`/`run-ci`, since
`flowd-stale-executor-refused`), and — since `release-hygiene-gate` — the
start of the next feature. `claim`, `select-next --claim` and
`select-batch --claim` refuse by name, with the command to run, while a
complete group has no tag on trunk, while a promoted binary under
`target/release` reports a commit other than trunk's (or `-dirty`), or
while the running flowd is older than the client. `--allow-stale-release`
is the one override; it is recorded on the claim and `show-feature` prints
it, so an emergency claim is possible and visible. A repository with no
`target/release` and no plan groups is unaffected.

The first release under this cycle was `v0.2.0` on 2026-10-10.

### Cutting a release tag

- The cadence is one tag per plan group, cut when the merge that completes
  the group lands and the release binaries above are promoted. ctl had
  `forgectl release-tag` for a week and no tags, because nothing said when;
  this is when.
- The tag is `<group>/v<version>`. The version is the date the tag is cut,
  `YYYY.MM.DD`; a second tag of the same group on one day appends `.1`,
  then `.2`. Nothing semantic: a plan group is a unit of delivered work, and
  the day it landed is what anyone comparing two tags wants to know.
- The tag points at the branch head of the group's last merged feature — the
  exact commit its recorded CI run tested, on trunk through the merge. When
  no branch head was recorded, the feature's merge commit stands in.
- The command, with its preconditions:
  ```sh
  forgectl release-tag <group> <version> --sha <commit>
  ```
  flowd pushes the tag only when a run of that group's gate is recorded
  green for that commit and hash (`sync-all` records the group with every
  run), the commit is reachable from trunk, the node has a `push:`
  credential, and `policy.yaml` grants `release-tag` to the caller. It
  refuses otherwise, by name, and tags nothing. Promote the release binaries
  before cutting, so the tag names a state the dogfood build has run.
- The loop tells you when: `merge-feature` prints a `release:` line for each
  group the merge completed that has no `<group>/v*` tag on trunk, and
  `show-plan` lists every such group under `RELEASE DUE`, each with the
  command. Neither cuts the tag.
- **On this node** flowd withholds the push credential from its `legacy_uid`
  listener (see `ctl-flowd-legacy-uid-no-push` in the plan), so
  `release-tag` here fails before pushing. The documented fallback is the
  same tag cut by hand and pushed by `forgectl backup`, which sends trunk's
  `<group>/v*` tags with trunk:
  ```sh
  git tag -a <group>/v<version> <commit> -m "<group>: <version>"
  ./target/release/forgectl backup
  ```
  The first tags for the groups completed before this cadence existed were
  cut this way on 2026-10-09.

### Promoting workctl and flowd

- `workctl` and `flowd` are promoted by the same command as forgectl, and
  all three print the trunk sha in their banner (`--version`), suffixed
  `-dirty` when the tree was not clean.
- Promote after a merge that touched `workctl/`, `crates/flowd*`, or any crate
  they share (`crates/core`, `crates/flow`, `crates/ci`, `crates/agent`).
  `scripts/check-release.sh` is the question to ask: it exits 1 and prints
  `STALE <name>` for each of the four (the three and forge-rustc-cache)
  that differs from trunk.
- `release-all` replaces the file on disk only. The running daemon keeps
  executing the old build until `systemctl --user restart flowd`, and
  nothing in the loop says so: on 2026-10-09 a flowd started seven hours
  before `ci-stable-workspace-path` merged could not resolve that
  feature's cache key, sanitized it to one literal partition shared by
  every checkout, and the next feature's run failed to compile against a
  stale library build. Since `flowd-stale-executor-refused`, `sync-all`,
  `run-ci` and `ci-exec` ask the daemon which build it is before a slot,
  worktree or log exists, and refuse by name — both shas and the restart
  command — when the daemon's commit is an ancestor of the client's; a
  cache key the daemon cannot read is refused the same way instead of
  becoming a shared partition. So restart after every promotion, once no
  CI run is in flight. `ls -l /proc/$(pgrep -x flowd)/exe` reads
  `(deleted)` while the daemon is behind the file.

### Is the dogfood build the trunk?

Two lines, and no guessing:

```sh
./target/release/forgectl --version    # stdout: forgectl 0.2.0 (<sha>) · ...
git rev-parse --short HEAD
```

- Equal, with no suffix: the binary is the trunk. Nothing to do.
- `-dirty` or `-unknown`: rebuild from a clean tree whatever the sha says. The
  stamp is taken at compile time and only re-taken when `.git/HEAD` or
  `.git/refs` moves, so committing or discarding the changes afterwards does
  not clear it — only a rebuild does.
- Different sha: the binary may still hold every line of Rust on trunk, since
  `examples/`, `docs/` and `plugins/` compile into nothing
  (`git diff --stat <sha>..HEAD -- src crates workctl Cargo.toml Cargo.lock`
  is the question worth asking). Rebuild anyway: a banner naming a commit you
  are not on costs more than a build does.

### FORGECTL_BIN

- Override only to point somewhere else deliberately:
  ```sh
  export FORGECTL_BIN=/some/other/forgectl
  ```
- Never point it at a debug binary you are mid-way through changing. That
  reintroduces exactly the failure the `target/debug` exclusion prevents.

## Driving a feature with workctl

- `flows/monorepo-development.yaml` is the committed development flow: one
  agent step that implements a selected feature in its worktree and reports.
  It never selects, claims, syncs, sets verdicts or merges — that stays with
  workctl and forgectl.
- `docs/workctl-development-flow.md` has the exact register, dry-run,
  bounded `work`/`run`, host-gate and promotion commands. The host gates
  below still run on the host, by you; the agent sandbox has no Rust
  toolchain.

## Where the plan lives

- The plan is a sibling git repository, not a file in this one. `--db` names a
  plan store: `../ctl.plan`, a working checkout of branch `plan`, whose bare
  repo is `../ctl.plan.git`.
- One readable YAML file per feature and per group. Every mutating `forgectl`
  command writes those files and makes exactly one commit.
- Syncs and agent loops touch only node-local caches in
  `../ctl.plan.git/forgectl/`, and commit nothing.
- Cloning this repo does not bring the plan with it. `forgectl export > backup.json`
  and `forgectl import backup.json` are how a plan moves between machines.
- The plan's own history is the backup: a bad edit is a `git -C ../ctl.plan
  show` away rather than gone.
- A plan file written by a newer binary than yours loads and upgrades forward
  instead of refusing. `SCHEMA_VERSION` now versions only the export envelope.
- Changing that on-disk shape is a change to the tool, so it is one of the
  moments the two builds diverge: change it, rebuild, load. The release binary
  is still writing the old shape until you promote it, and nothing warns you —
  the plugin cannot, because it does not know a build is under way.
- This retired the hazard that had bitten hardest: the single-file store became
  unreadable on every `SCHEMA_VERSION` bump, which destroyed the plan three
  times, each recovery losing detail.

## The hazard that still bites

### Vendor plugins are served from version-keyed caches

- Claude Code and Codex both install the single source package at
  `plugins/forgectl/` into vendor-owned caches. There are no committed vendor
  copies to synchronize, and the two marketplace manifests both name that
  same source directory.
- Editing a shared skill under `plugins/forgectl/skills/` requires bumping both
  manifests: the Claude version to a number that plugin has never carried and
  the Codex version to a fresh `+codex.<cachebuster>` key. A vendor-specific
  manifest or adapter change requires only that vendor's key.
- Without the bump the cache never turns over and your edits are invisible.
  Confirmed against the real CLI, not inferred: a changed plugin whose version
  stayed put survived a marketplace update, a plugin update and a reinstall
  unchanged.
- This produced two separate bugs before diagnosis: a hook firing for a script
  deleted hours earlier, and a command file serving pre-edit content.
- `cargo test --workspace` fails when you forget, so the gates below catch it
  before a merge; `scripts/check-plugin-version.sh` is the same check on its
  own. Neither is a reminder to bump — they refuse the change until you have.
- Both of those check the *repo*. Neither can see what your session is being
  served, because that lives in the version-keyed cache outside the repo. The
  bump is what lets the cache turn over; it is not proof that it did. After
  merging a plugin change, confirm the served copy is the merged one:
  ```sh
  diff -rq "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/plugins/cache/superfield-forgectl/forgectl/$(
    git show HEAD:plugins/forgectl/.claude-plugin/plugin.json | grep -o '"version"[^,]*' | cut -d'"' -f4
  )" plugins/forgectl
  ```
  Silence means the plugin driving your workflow is the plugin on trunk. A
  missing directory means the new version was never installed — that session
  is still running the old one.

## Gates

A change is done when its acceptance criteria are actually met, real tests
cover the behaviour, and all three of these are clean:

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

- `cargo test --workspace` is also the configured CI command — it is written
  down in `.forgectl.yaml` at the repo root, which this project commits like
  any other project file — so a red suite blocks the merge gate rather than
  merely being untidy.
- The CI `target` cache is partitioned per checkout (`ci.cache` key
  `per-${{ checkout }}`, `ci-stable-workspace-path`): a feature worktree's
  first recorded run is a cold build, and that is deliberate — a shared
  build directory let cargo reuse another checkout's artifacts for this one.
- A branch that changes only `docs/**` runs the `docs` CI profile instead
  (`ci.profiles` in `.forgectl.yaml`, `ci-docs-only-profile`): the formatter
  check and the tests that read `docs/`: for forgectl the `docs` test
  executable, elsewhere listed by file. The result records `profile=docs`,
  and `show-feature`/`check-merge-ready` say so. Put a forgectl test in
  `tests/docs_tests.rs` when it reads `docs/`; a diff touching anything else
  runs the full command. The three host gates above are
  unchanged by this.
- Tests must cover the behaviour, not just compile alongside it.
- Until `concurrent-ci-runs-killed-together` merged on 2026-10-10, running
  the host gates while a confined CI run was live on this node killed that
  run (exit 137): a forge-ci test reached `lazy_spawn`, the repo-root
  `target/release/flowd` fallback defeated the test's guard, and the second
  flowd's startup reconcile removed the real daemon's containers. Three
  things now hold it shut: an explicit `FLOWD_BIN` that is unusable resolves
  to no binary, `lazy_spawn` refuses a socket its config does not name, and
  flowd reconciles only after it holds the socket.
- The dev/test profile is `debug = "line-tables-only"` (root `Cargo.toml`,
  `dev-profile-trims-debug-info`). Measured on 2026-10-10 before the change:
  one integration test executable was 207 MB, 158 MB of it DWARF, across
  1064 executables and 104 GB of `target/debug`; two of them linking at
  once sat at the CI container's 4 GB ceiling. After: a test executable
  that links the library is 43 MB with 7 MB of `.debug_info` (161 MB and
  60 MB under `debug = 2`); one that only drives the binary is 7 MB.
  Backtraces keep `file:line`. `tests/debug_info_budget.rs` reads its own ELF headers and
  refuses a build that grows `.debug_info` past 16 MB, so putting
  `debug = 2` back fails the suite rather than quietly costing 100 GB.
- forgectl's `tests/*.rs` are modules of three test executables, not one
  executable each (`forgectl-tests-fewer-binaries`, `autotests = false` in
  the root `Cargo.toml`): `binary` for tests that only drive the real
  binary, `library` for the few that call into the crate, `docs` for the
  ones the docs CI profile runs. Run one file with
  `cargo test -p forgectl --test <target> <file>::`. A new file must be
  declared in one of `tests/{binary,library,docs}_tests.rs`;
  `tests/source_layout.rs` refuses one that is not, since an undeclared
  file would silently never run. Measured 2026-10-10: 71 executables of
  40-200 MB became three of 86-107 MB, with the same 474 tests.
- **The three commands above are always run directly on the host, by you** —
  that is unaffected by anything below and is why `env -u FORGECTL_AGENT`
  still matters for them: `FORGECTL_AGENT=me cargo test --workspace` hands
  that variable to the two workctl tests it can affect regardless of what
  `forgectl` itself does with a CI command. Keep gating this way.
- **`forgectl sync-all`/`run-ci` confine the CI command now**
  (`ci-runs-unconfined`, `docs/technical/universal-isolation.md`): the
  container gets none of the caller's environment unless a variable is named
  in `ci.env`, so `FORGECTL_AGENT=me forgectl sync-all <id>` and the same
  command under `env -u FORGECTL_AGENT` return the same verdict for the same
  commit. The image comes from `sandbox.image` or `ci.image` in
  `.forgectl.yaml`; **this repo sets `ci.image: dockerfile:ci/Dockerfile:.`**,
  so `sync-all`/`run-ci` confine through the CI image here, while
  `sandbox.image` is still unset — agent sandboxing stays host-side until it
  is. Until an image is configured, `sync-all`/`run-ci` refuse outright
  ("no CI image configured...") rather than running the old unconfined path;
  the gate loop here is the three commands above run directly, not
  `sync-all`/`run-ci`.

## What forgectl does not do

Kept because a boundary nobody wrote down cannot be noticed to be missing —
which is exactly how "the sandbox confines agents, and nothing confines CI"
survived in a codebase whose docs describe confinement at length.

- **It does confine the CI command, as of `ci-runs-unconfined`.** `run_ci`
  desugars its `ci_command` into a one-step `run:` flow, and
  `forge_ci::exec::run_commands` is the single call that spawns it — wrapped in
  `forge_sandbox::confine` whenever the caller resolved an image, which
  `run_ci` and `forgectl ci-exec` both always do (or refuse, by name, before a
  worktree exists or a log is opened — never fall back to running it
  unconfined). `forge_sandbox` is the crate both this confinement and
  workctl's agent sandbox go through — `crates/agent::apply_sandbox` is now a
  re-export of it — so this is one mechanism reachable by both binaries, not a
  second isolation system next to workctl's. forgectl still knows nothing
  about *why* the command is confined, or that an LLM exists anywhere upstream
  of it; see the next point.
- **It does not know an LLM exists.** Prompts, vendors, flows and model routing
  are workctl's, one layer up. A change that teaches forgectl about an agent is
  in the wrong crate. Since `run:` steps landed, the thing that *holds* this is
  code rather than a dependency list: `forgectl` links `forge-flow`
  transitively (through `forge-ci`, which parses a step definition), so "it
  does not depend on the flow crate" stopped being the boundary.
  `forge_ci::exec::RunExecutor::supports` is the boundary — it runs `run` steps
  and refuses `prompt` steps by name. It still links no `forge-agent` and no
  vendor code at all (`cargo tree -p forgectl | grep forge-agent` is empty).
  The current owner of the continuous agent loop is the vendor plugin surfaces
  (interim stopgap, `plugin-loop-stopgap` in the plan); workctl is the planned
  replacement that retires them.
- **It does not read your CI command's output for structure.** Exit code 0 is
  green and that is all. Parsing counts out of arbitrary output would mean
  hardcoding pytest/cargo assumptions, which is what making CI a user command
  was meant to avoid — see `crates/ci/src/lib.rs`.
- **It does not review code.** There are no PRs and no human review gate. The
  `review` verdict is derived from recorded CI facts, not from reading a diff.
- **It does not claim work for you.** `ensure-worktree` is a git operation and
  writes nothing to the ledger; taking a feature is `forgectl claim <id>`, and it
  is the worker's job. That division is deliberate — the operator ruled on it
  on 2026-08-24 — so nothing upstream of you will do it, and three features
  were worked in parallel for the better part of an hour while the ledger read
  all three unclaimed. Exactly three commands write a claim:
  `select-next --claim`, `select-batch --claim`, and `claim <id>`. `tick` is
  not one of them — it prints its pick as `PRIMARY <id>` and claims nothing —
  and neither is `ensure-worktree`. Three things about doing it:
  - **Know which identity you are claiming under.** The caller is an agent
    id, `<node-id>/<agent-name>`. The node half is the fingerprint of this
    node's key when `forgectl node init` has been run and is absent when it has
    not (`forgectl node show` prints both halves). The name half is the
    `agent_name` config key, resolved in layers: `$FORGECTL_AGENT` is that
    key's environment layer and wins whenever it is set; failing that, a
    global `agent_name:` in `~/.config/forgectl/config.yaml` is this node's
    default; failing both, the name is a nonce generated for that one
    process — so two unnamed sessions are two callers and a claim by one does
    exclude the other. That is new: the fallback used to be the literal
    `unidentified`, shared by every unnamed caller, which locked nobody out.
    `agent_name` is global-only — putting it in the committed `.forgectl.yaml`
    is refused, naming the file to move it to. If you are relying on the
    variable rather than the key, put it on the claiming command itself
    (`FORGECTL_AGENT=<name> forgectl claim <id>`): the binary reads its own
    environment once at startup and every Bash call an agent makes is a fresh
    shell, so an `export` in an earlier call is already gone. Either way read
    the `Claimed <id> for <caller>` line back — that is the only thing that
    tells you which layer answered.
  - **The lease runs 4 hours from `claimed_at` and is refreshed only by
    claiming again.** Renewing while a long `sync-all`/`merge-feature` of the
    same feature is running is safe since `sync-all-clobbers-renewed-claim`:
    that command's save keeps the lease it did not touch and lands only its
    own facts. Nothing else extends it — not committing, not syncing,
    not a worktree that still exists — so a session outliving four hours is
    holding a feature the selectors will hand to the next caller who asks.
  - **Give it back rather than letting it lapse**: `forgectl release-claim <id>`,
    and `merge-feature` releases it on the way through. `release-claim`
    compares agent ids, and an unnamed caller's id is minted per process, so
    releasing a claim you took without naming yourself needs `--force` — one
    more reason to put `FORGECTL_AGENT=<name>` on the claiming command.
    `merge-feature` releases whatever it finds and never asks whose it was.
  The Stop hook is the only thing that notices the omission. It refuses to end
  a session while any feature worktree in the repo carries commits of its own
  that no live claim covers, and it looks from wherever the session stands —
  the trunk checkout that committed into `../wt-<id>` as much as the worktree
  itself. See `plugins/forgectl/scripts/trunk-clean-check.sh`.
- Green gates and a merge still leave the change invisible to the workflow.
  The last step of finishing a feature is promoting it into the tools that run
  the next one: rebuild `target/release/forgectl`, and — if the feature touched
  `plugins/forgectl/` — check that the bumped plugin is the one being served.
  Both checks are two lines and are written out above.
