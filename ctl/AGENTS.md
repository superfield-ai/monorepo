# Working in ctl/

ctl is a product of the Superfield monorepo since 22 October 2026. The
repository root's `AGENTS.md` and `docs/engineering-strategy.md` win where they
differ from this file. Paths here are relative to `ctl/` unless they begin at the
repository root.

Only what the tools cannot tell you at the moment it matters. Everything
forgectl already prints — why a command refused, what to run instead — is not
repeated here.

## Start here

- Run `forgectl show` from the repository root before anything else. ctl's
  work is in the monorepo's plan. It prints the tree of unfinished work, what
  is ready now, and what is unblocked but claimed. `forgectl next` names the
  next feature. A build installed before the unified read commands of 31
  October 2026 lacks both: use `forgectl show-plan` until the release installs.
- `forgectl` is the source of truth for what to work on and what is done.
- There are no GitHub Issues, no pull requests, no code-review gate. Do not
  propose a PR-based workflow.
- Do not pick priority from the git log, from `TODO`s, or from what looks
  urgent — take it from the plan.

## Which binary drives the work

The operator ruled on this on 2026-10-18: work is driven only by the
installed binaries on `PATH`, never by a build out of this checkout.

- Run `forgectl`, `workctl` and `flowd` by bare name. `scripts/install-release.sh`
  puts them in `~/.local/bin`, and every project on this node that uses ctl
  runs that same install.
- Never run `./target/release/*` or `./target/debug/*` to drive work, and
  never start flowd from either. Both are builds of work in progress: tests
  exercise them, the workflow does not. A half-built binary driving the plan
  breaks the very commands you would use to fix it.
- `$FORGECTL_BIN` exists to point at another *installed* binary on purpose.
  Never point it into `target/`.
- If the installed build lacks something you need, that is a release, not a
  workaround. Bump, build, install and restart flowd (the cycle below). The
  install upgrades every project on the node at once, so cut it when the tree
  is good enough for all of them.
- Every command prints its version and build commit. If the plugin misbehaves,
  `forgectl --version` tells you which install you are actually talking to.
- This is a property of *this node's install*. It does not belong in
  `plugins/forgectl/`, which ships to repos that merely use forgectl and have
  no release of their own to cut.

### The release cycle: bump, build, install, restart, tag, push

A merge that completes a plan group is a release. A release is also the only
way to put a newer build on `PATH`. Every release does these steps in order.

Run them from `ctl/`. ctl is a member of the monorepo's one Cargo workspace, so
the build lands in the workspace's target directory (`target/cli` per the
workspace `.cargo/config.toml`), and `scripts/check-release.sh` and
`scripts/install-release.sh` find it there. They ask `cargo metadata` for it,
so `CARGO_TARGET_DIR` wins when set, as it does for cargo. Tags in the monorepo: a bare `v<version>` is
ctl's release tag, and no other product cuts one. A product that starts
versioned releases names its tags `<product>/v<version>`. Plan-group tags,
`<group>/vYYYY.MM.DD`, are shared by every product's groups. Melt's release tags are semver,
`melt/vX.Y.Z`, where X.Y.Z equals the melt crate version at the tagged commit (owner decision, 13 December
2026). The first is `melt/v0.1.0`. `melt/v2026.11.03`, `.05` and `.06` are legacy date tags, and no new
date tag is cut for melt. Each melt release tag needs a section in `melt/CHANGELOG.md` and moves
`DEFAULT_MELT_TAG` in `melt/crates/melt-cli/src/new.rs` (`melt/docs/design/new.md`, Pinning). The first
release cut from the monorepo was `v0.11.0` on 23 October 2026.

1. **Bump the ctl version.** Every ctl crate manifest under `ctl/`
   carries the same `version`; move them together, by minor for a group
   that added behaviour and by patch for one that only fixed it
   (from `ctl/`: `grep -rl '^version = "' --include=Cargo.toml . | grep -v target`,
   then `cargo metadata --offline` to refresh `Cargo.lock`). Never run the
   grep from the monorepo root: melt's crates carry their own literal
   `version` line, moved only by a melt release (`melt/docs/design/new.md`,
   Pinning), so the ctl bump leaves `melt/` out. Commit the
   bump on trunk as its own commit. The plugin manifests are separate:
   bump them only when `plugins/forgectl/` changed (the hazard below), and
   `cargo test --workspace` refuses a plugin change without a bump.
2. **Build** from the clean tree at that commit, with all three gates below
   clean:
   ```sh
   cargo release-all         # forgectl, workctl, flowd
   cargo release-rustc-cache # the static forge-rustc-cache wrapper `ci.rustc_cache: true` mounts
   scripts/check-release.sh  # names every built binary that differs from trunk
   ```
   The wrapper is a second alias because it needs `--target` and
   `+crt-static`, which cannot share one cargo invocation with the three
   dynamic binaries. Static is what lets one host build run in any CI image
   whatever its libc. An installed forgectl finds it beside itself.
   Build *after* the bump commit exists, never with work in the tree:
   `build.rs` stamps the sha it sees and suffixes `-dirty` when anything is
   uncommitted, so such a build names a commit nobody can identify. The stamp
   is re-taken only when `.git/HEAD` or `.git/refs` moves, so only a rebuild
   clears it.
3. **Install.** `scripts/install-release.sh` copies the three binaries and
   the wrapper to `~/.local/bin` (never root, never outside `$HOME`).
   `forgectl --version` must then read the new version and the trunk sha,
   with no suffix.
4. **Restart flowd** onto the installed binary, once no CI run is in flight
   (see "Restarting flowd").
5. **Tag.** Through `scripts/release-tag.sh`, which refuses a commit the
   sandboxed end-to-end gate has not passed on. Tag the trunk tag
   `v<version>` on the bump commit. No plan-group tag is cut: a completed
   group needs none (owner decision, 15 December 2026, in
   `docs/engineering-strategy.md`).
   ```sh
   scripts/sandbox-gate.sh run                      # on the commit being tagged
   scripts/release-tag.sh v<version>                # the bump commit, HEAD
   ```
   The gate (`workctl/tests/e2e_sandbox_run.rs`) is the only automated test
   of the path the unattended loop runs agents with: `workctl run` through a
   real agent container on the egress proxy, with no sandbox bypass. It needs
   docker, and a lane without one *skips* it — which is why tagging is gated
   on a recorded receipt for the commit and not on a green test run.
   `docs/technical/sandboxed-run-gate.md` is the contract: what it proves,
   where it runs, and what `release-tag.sh` refuses.
6. **Push.** `forgectl backup` pushes trunk and the `<group>/v*` tags; the
   trunk tag goes with `git push origin v<version>` until `backup` learns to
   send it.

What refuses: a plugin edit without a manifest bump (`cargo test`), a tag
for a commit the sandboxed end-to-end gate has not passed on
(`scripts/release-tag.sh`), a tag for a commit with no green run
(`release-tag`), a CI run against a flowd
older than the client (`sync-all`/`run-ci`, since
`flowd-stale-executor-refused`), and — since `release-hygiene-gate` — the
start of the next feature. `claim`, `next --claim`, `select-next --claim` and
`select-batch --claim` refuse by name, with the command to run, while the
running flowd is older than the client. A due release tag does not refuse
a claim (`ctl-release-due-not-a-claim-gate`, owner decision 23 October
2026): `show-plan` names due tags in one line and `merge-feature` prints
a `release:` line. They never compare an installed or built binary with
trunk: the install need not match trunk between releases
(`path-binaries-only-code`). `--allow-stale-release` is the one override;
it is recorded on the claim and `show-feature` prints it, so an emergency
claim is possible and visible. A repository with no plan groups and no
running flowd is unaffected.

The first release under this cycle was `v0.2.0` on 2026-10-10.

### Cutting a release tag

- **A completed plan group needs no release tag** (owner decision, 15
  December 2026, in `docs/engineering-strategy.md`). Do not cut one because
  a group completed, and do not act on `RELEASE DUE`. The rest of this
  section describes the optional mechanism, for a group tag someone asks
  for by name.
- History: the cadence was one tag per plan group, cut when the merge that
  completed the group landed. That rule is withdrawn.
- The tag is `<group>/v<version>`. The version is the date the tag is cut,
  `YYYY.MM.DD`; a second tag of the same group on one day appends `.1`,
  then `.2`. Nothing semantic: a plan group is a unit of delivered work, and
  the day it landed is what anyone comparing two tags wants to know.
- The tag points at the branch head of the group's last merged feature — the
  exact commit its recorded CI run tested, on trunk through the merge. When
  no branch head was recorded, the feature's merge commit stands in.
- The command, with its preconditions:
  ```sh
  scripts/release-tag.sh <group>/v<version> <commit>   # gate first, then tag
  forgectl release-tag <group> <version> --sha <commit>
  ```
  `scripts/release-tag.sh` refuses unless `scripts/sandbox-gate.sh` recorded
  a pass on that exact commit on this host, and then cuts the tag locally
  without pushing (`docs/technical/sandboxed-run-gate.md`). It is the whole
  of the fallback below, with the gate added.
  flowd pushes the tag only when a run of that group's gate is recorded
  green for that commit and hash (`sync-all` records the group with every
  run), the commit is reachable from trunk, the node has a `push:`
  credential, and `policy.yaml` grants `release-tag` to the caller. It
  refuses otherwise, by name, and tags nothing. Install the release before
  cutting, so the tag names a state the installed build has run.
- The loop tells you when: `merge-feature` prints a `release:` line for each
  group the merge completed that has no `<group>/v*` tag on trunk, and
  `show-plan` lists every such group under `RELEASE DUE`, each with the
  command. Neither cuts the tag. Both are listings only: no tag is due
  (owner decision, 15 December 2026).
- **On this node** flowd withholds the push credential from its `legacy_uid`
  listener (see `ctl-flowd-legacy-uid-no-push` in the plan), so
  `release-tag` here fails before pushing. The documented fallback is the
  same tag cut by hand and pushed by `forgectl backup`, which sends trunk's
  `<group>/v*` tags with trunk:
  ```sh
  scripts/release-tag.sh <group>/v<version> <commit>
  forgectl backup
  ```
  The first tags for the groups completed before this cadence existed were
  cut this way on 2026-10-09.

### Release notes

The notes of a release are its section of `CHANGELOG.md`. Before the bump
commit, name the `Unreleased` section for the new version. Pass its text as the
trunk tag's message (`scripts/release-tag.sh v<version> -m "<section>"`). A
section that says all hosts must upgrade together means every host that writes
the plan installs before any of them uses the new behaviour.

### Restarting flowd

- Installing replaces the file on disk only. The running daemon keeps
  executing the old build until it is restarted, and nothing in the loop
  says so: on 2026-10-09 a flowd started seven hours before
  `ci-stable-workspace-path` merged could not resolve that feature's cache
  key, sanitized it to one literal partition shared by every checkout, and
  the next feature's run failed to compile against a stale library build.
- Since `flowd-stale-executor-refused`, `sync-all`, `run-ci` and `ci-exec`
  ask the daemon which build it is before a slot, worktree or log exists,
  and refuse by name — both shas and the restart command — when the
  daemon's commit is an ancestor of the client's; a cache key the daemon
  cannot read is refused the same way instead of becoming a shared
  partition.
- So restart after every install, once no CI run is in flight
  (`systemctl --user restart flowd` where the unit exists).
  `ls -l /proc/$(pgrep -x flowd)/exe` must name `~/.local/bin/flowd`, and
  reads `(deleted)` while the daemon is behind the file.
- Where no unit exists, stop the old daemon with `kill <pid>`, taking the pid
  from `pgrep -a -x flowd`: it is the one whose `--config` is yours. flowd comes
  back by itself on the next command that sends it a request, from the installed
  binary and your config (`docs/technical/daemon.md` §9.2.1). `forgectl peers`,
  `show`, `next` and `claim` send none (`show --full` does when the project
  declares a scheduled or tag profile), so they leave it stopped. To bring it
  back at once,
  run `forgectl registry sync` from the repository root, then check the
  `/proc` link above.


## Driving a feature with workctl

- ctl ships no development flow of its own. Since
  `ctl-retire-monorepo-development-flow`, 23 October 2026, ctl's work is driven
  by the monorepo's one development flow, `develop-feature`, defined at the
  repository root in `ci/workctl-flows/develop-feature.yaml`, like every other
  product's. The root `AGENTS.md` gives the command. `flows/monorepo-development.yaml`,
  the committed flow of the standalone repository, is deleted; see
  `docs/engineering-strategy.md` section 3, "One development flow for the
  monorepo loop", for the decision and what it cost. `flows/meta-improve.yaml`
  stays: it is not a development flow.
- The flow is one agent step that implements a selected feature in its
  worktree. It never selects, claims, syncs, sets verdicts or merges — that
  stays with workctl and forgectl.
- `docs/workctl-development-flow.md` has the exact register, dry-run,
  bounded `work`/`run`, host-gate and release commands. The host gates
  below still run on the host, by you. `forge-agent-claude` does carry the
  Rust toolchain and a sandboxed round of this workspace does build and
  test inside its container (`sandboxed-runner-builds-ctl`, measured in
  that page), but a round that runs a subset is not the gate — the three
  commands below, run by you, are. What a round cannot run is
  `cargo test --workspace`: `claude` is pid 1 in the container and reaps
  nothing, so a few hundred orphaned `git` processes from a test run become
  zombies that spend the 512-pid budget, and everything after that fails to
  fork while reporting a compiler error. That page has the measurement.

## Where the plan lives

- The plan is a sibling git repository, not a file in this one. ctl's features
  live in the monorepo's plan: `~/superfield/monorepo.plan`, a working checkout of
  branch `plan`, whose bare repo is `~/superfield/monorepo.plan.git`. Until
  22 October 2026 ctl had its own plan, `~/superfield/ctl.plan`. Its history was
  merged into the monorepo plan (`ctl-import-plan-store`) and the old store is
  archived.
- One readable YAML file per feature and per group. Every mutating `forgectl`
  command writes those files and makes exactly one commit.
- Syncs and agent loops touch only node-local caches in
  `~/superfield/monorepo.plan.git/forgectl/`, and commit nothing.
- Cloning this repo does not bring the plan with it. `forgectl export > backup.json`
  and `forgectl import backup.json` are how a plan moves between machines.
- The plan's own history is the backup: a bad edit is a `git -C ~/superfield/monorepo.plan
  show` away rather than gone.
- A plan file written by a newer binary than yours loads and upgrades forward
  instead of refusing. `SCHEMA_VERSION` now versions only the export envelope.
- Changing that on-disk shape is a change to the tool. The installed
  binary keeps writing the old shape until the next release is installed,
  and nothing warns you — the plugin cannot, because it does not know a
  build is under way.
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
  # from the repository root
  diff -rq "${CLAUDE_CONFIG_DIR:-$HOME/.claude}/plugins/cache/superfield-forgectl/forgectl/$(
    git show HEAD:ctl/plugins/forgectl/.claude-plugin/plugin.json | grep -o '"version"[^,]*' | cut -d'"' -f4
  )" ctl/plugins/forgectl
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

- CI is the monorepo's. Its `.forgectl.yaml` at the repository root runs
  `bash scripts/ci-gates.sh ctl` for a branch that changes only `ctl/**`, and
  the full `ci` gate otherwise (`ctl-import-ci-lane`). Both run ctl's tests in
  the unprivileged docker_api lane. A test the lane cannot run is named, with its
  reason, in the root's `ci/not-run-in-ci.tsv`, and a run-time skip is declared
  in the root's `ci/skips.tsv`. A red suite blocks the merge gate.
- The CI `target` cache is partitioned per checkout (`ci.cache` key
  `per-${{ checkout }}`, `ci-stable-workspace-path`): a feature worktree's
  first recorded run is a cold build, and that is deliberate — a shared
  build directory let cargo reuse another checkout's artifacts for this one.
- A branch that changes only documents runs the monorepo's `docs` CI profile
  (`ci.profiles` in the root's `.forgectl.yaml`), and one that changes only
  `ctl/**` runs the `ctl` profile. The result records the profile, and
  `show-feature`/`check-merge-ready` say so. Put a forgectl test in
  `tests/docs_tests.rs` when it reads `docs/`. The three host gates above are
  unchanged by this.
- Tests must cover the behaviour, not just compile alongside it.
- `cargo test --workspace` includes the **sandboxed end-to-end gate**
  (`workctl/tests/e2e_sandbox_run.rs`): `workctl run` through a real agent
  container on workctl's own egress proxy, with no sandbox bypass flag. It
  is deliberately not `#[ignore]`d — that is what let three defects reach a
  tagged build on 22 October 2026 — so on a host with docker it really runs,
  building `docker/sandbox-gate.Dockerfile` once. On a host without docker
  its five container tests *skip* by name, declared in `ci/skips.tsv`; one
  test needs no container and runs everywhere. Because a skip passes,
  tagging is gated on a recorded receipt instead:
  `scripts/sandbox-gate.sh` and `scripts/release-tag.sh`, contract in
  `docs/technical/sandboxed-run-gate.md`.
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
  `.forgectl.yaml`; **the monorepo sets `ci.image: dockerfile:ci/Dockerfile:.`**
  (the root's `ci/Dockerfile`), so `sync-all`/`run-ci` confine through that
  image. Agents run in the plan's workctl sandbox (`workctl sandbox show`),
  never on the host ("Running the loop unattended" in the root's
  `docs/engineering-strategy.md`). Until an image is configured, `sync-all`/`run-ci` refuse outright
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
  The owner of the continuous agent loop is `workctl run` (`workctl-continuous-loop`,
  `workctl-resumable-workers`). It is the only loop for this repo: the plugin
  surfaces ship a single bounded `demo-loop` turn and no coordinator.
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
  the trunk checkout that committed into a feature worktree (under
  `~/tmp/superfield-worktrees/monorepo/`) as much as the worktree itself. See `plugins/forgectl/scripts/trunk-clean-check.sh`.
- Green gates and a merge still leave the change invisible to the workflow.
  It reaches the tools that run the next one only through a release: bump,
  build, install and restart flowd, as written out above. If the feature
  touched `plugins/forgectl/`, also check that the bumped plugin is the one
  being served.
