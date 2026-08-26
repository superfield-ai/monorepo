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
- It does not belong in `claude-plugin/`. That plugin ships to repos that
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
  is clean**:
  ```sh
  cargo build --release
  ```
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
- `/forgectl:done` will not do this for you. The plugin resolves the binary and
  says so outright: building it is the operator's job. The merge is the moment
  it matters, and nothing downstream of the merge will remind you.

### Is the dogfood build the trunk?

Two lines, and no guessing:

```sh
./target/release/forgectl --version    # stdout: forgectl 0.1.0 (<sha>) · ...
git rev-parse --short HEAD
```

- Equal, with no suffix: the binary is the trunk. Nothing to do.
- `-dirty` or `-unknown`: rebuild from a clean tree whatever the sha says. The
  stamp is taken at compile time and only re-taken when `.git/HEAD` or
  `.git/refs` moves, so committing or discarding the changes afterwards does
  not clear it — only a rebuild does.
- Different sha: the binary may still hold every line of Rust on trunk, since
  `examples/`, `docs/` and `claude-plugin/` compile into nothing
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

### The Claude Code plugin is served from a version-keyed cache

- Editing anything under `claude-plugin/` **requires** bumping `version` in
  `.claude-plugin/plugin.json`, to a number that plugin has never carried.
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
    git show HEAD:claude-plugin/forgectl/.claude-plugin/plugin.json | grep -o '"version"[^,]*' | cut -d'"' -f4
  )" claude-plugin/forgectl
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
- Tests must cover the behaviour, not just compile alongside it.
- **The gate runs on the host, not in a container, and inherits your shell.**
  So `FORGECTL_AGENT=me forgectl sync-all <id>` hands that variable to `cargo test`
  and two workctl tests fail on a commit that passes under
  `env -u FORGECTL_AGENT`. Until `tests-read-ambient-environment` and
  `ci-runs-unconfined` land, run every `sync-all` and `run-ci` with
  `env -u FORGECTL_AGENT`, and read a red gate against a clean tree before
  believing it. `docs/technical/universal-isolation.md` is where this is going.

## What forgectl does not do

Kept because a boundary nobody wrote down cannot be noticed to be missing —
which is exactly how "the sandbox confines agents, and nothing confines CI"
survived in a codebase whose docs describe confinement at length.

- **It does not confine the CI command.** Still `sh -c` on the host, and now
  one indirection further away: `run_ci` desugars its `ci_command` into a
  one-step `run:` flow, and `forge_ci::exec::run_commands` is the single call
  that spawns it. `forgectl ci-exec` reaches the same call. So there is exactly one
  place a container has to be wrapped around, which is what
  `ci-runs-unconfined` is for. The sandbox is workctl's, and it wraps the agent
  that writes code, not the command that judges it. Adopted to change; see
  above.
- **It does not know an LLM exists.** Prompts, vendors, flows and model routing
  are workctl's, one layer up. A change that teaches forgectl about an agent is
  in the wrong crate. Since `run:` steps landed, the thing that *holds* this is
  code rather than a dependency list: `forgectl` links `forge-flow`
  transitively (through `forge-ci`, which parses a step definition), so "it
  does not depend on the flow crate" stopped being the boundary.
  `forge_ci::exec::RunExecutor::supports` is the boundary — it runs `run` steps
  and refuses `prompt` steps by name. It still links no `forge-agent` and no
  vendor code at all (`cargo tree -p forgectl | grep forge-agent` is empty).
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
    claiming again.** Nothing else extends it — not committing, not syncing,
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
  itself. See `claude-plugin/forgectl/scripts/trunk-clean-check.sh`.
- Green gates and a merge still leave the change invisible to the workflow.
  The last step of finishing a feature is promoting it into the tools that run
  the next one: rebuild `target/release/forgectl`, and — if the feature touched
  `claude-plugin/` — check that the bumped plugin is the one being served.
  Both checks are two lines and are written out above.
