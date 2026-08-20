# Continuation prompt for the next agent

## Current project state

The project is `forgectl`, a Rust CLI tool for local engineering project coordination. It is a Cargo workspace (root `[workspace]`, `members = ["crates/*", "workctl"]`) producing **two binaries**:

| Crate | Path | Responsibility |
|---|---|---|
| `forge-core` | `crates/core` | Pure data model, persistence (bincode), DAG algorithms, deterministic checks |
| `forge-git` | `crates/git` | Git operations (run, worktree, branch, rev-parse, etc.) |
| `forge-ci` | `crates/ci` | CI/compliance gate execution via shell commands |
| `forge-workflow` | `crates/workflow` | Orchestration: sync feature state from git + CI into DB |
| `forge-flow` | `crates/flow` | YAML-based control flow |
| `forge-supervisor` | `crates/supervisor` | Auto-loop supervision: spawn, backoff restart, tick timeout |
| `forge-agent` | `crates/agent` | Spawns headless agent CLIs and extracts their replies |
| `forgectl` | `src/lib.rs` + `src/main.rs`, `src/bin/fctl.rs` | **Forge** CLI: features, phases, releases, CI, selection, worktrees, tick |
| `workctl` | `workctl/src/main.rs` | **Harness** CLI: skills, flows, vendors, supervisor |

## The architectural decision — RESOLVED and implemented

**forge** and **harness** are now separate binaries:

- **`forgectl` (forge)** — manages the plan, dependencies, selection, gates, worktree lifecycle. Inference-agnostic. Answers "what should be worked on next?" and "is this feature merge-ready?"
- **`workctl` (harness)** — drives the inference agent. Owns skills, flows, prompt injection, and supervision.

Both read/write the same DB file via `forge_core::Database::load`/`save`. `workctl` calls `forge-core` directly (no subprocess boundary) and touches only the `skills`, `flows`, and `flow_executions` tables. Since each process loads → mutates → saves the whole DB, **they must not run concurrently against one file.**

## What was completed

1. **Fixed the broken build.** `src/main.rs` had ~12 dangling `Commands::Skill*/Flow*/Supervise` match arms whose enum variants had already been deleted — the project did not compile. Handlers, imports, and stale shell-help lines removed.
2. **Added a real `[workspace]` table** to the root `Cargo.toml`. There wasn't one before; `crates/*` were plain path dependencies, so `cargo test --workspace` and `cargo clippy --workspace` did not do what the previous notes assumed.
3. **Created `workctl`** with nested subcommands: `skill register|update|list|show|delete`, `flow register|list|show|prompt|start|advance`, `supervisor status|stop`, and `run`.
4. **Moved `forge-flow` and `forge-supervisor`** from `forgectl`'s dependencies to `workctl`'s. `forgectl` no longer depends on either.
5. **Moved the skill/flow tests** to `workctl` and added two more: an end-to-end test that persists a DB to disk and drives a flow across three simulated invocations, and a missing-file error-path test.
6. **Fixed a data-loss bug** (found by smoke-testing, not by the test suite — see below).
7. **Updated `architecture.md`**: two-binary overview, data-flow diagram, corrected dependency tables, `workctl`-prefixed command tables, and a new persistence subsection on the bincode constraint.

### The data-loss bug

`FlowExecutedStep::parsed` was `Option<serde_json::Value>`. Bincode is not self-describing and cannot deserialize `Value` (its `Deserialize` calls `deserialize_any`). So the field **serialized fine and then made the entire database unloadable on the next run** — every table, not just flows. Any `workctl flow advance` on a `expect: json` step permanently bricked the DB.

Fixed by storing raw JSON text as `Option<String>`. Regression test: `persistence_roundtrip_after_json_flow_step` in `crates/core/src/db.rs`.

**Lesson worth carrying forward: never add a `serde_json::Value` or other `deserialize_any` type to a persisted struct.** Documented in `architecture.md` → Persistence → "Schema constraint: no self-describing types".

## Verification status

All green as of this handoff:

- `cargo test --workspace` — 179 tests across all crates, 0 failures.
- `cargo clippy --workspace --all-targets` — **zero warnings** (also cleaned 8 pre-existing ones in `forge-core`, `forge-flow`, `forge-git`).
- `forgectl --help` shows no skill/flow/supervisor commands.
- `workctl --help` shows skill/flow/supervisor commands.
- Manual smoke test: registered a skill + flow via `workctl`, ran a JSON-branching flow to completion, then confirmed `forgectl add-feature` on the same DB leaves `workctl`'s tables intact.

## Second session: supervisor implemented, bin targets fixed

8. **Fixed the duplicate bin target.** The forge CLI moved from `src/main.rs` into `src/lib.rs` (exposing `pub fn run()`), with two thin binaries over it: `src/main.rs` (`forgectl`) and `src/bin/fctl.rs` (`fctl`). Cargo no longer warns on every build, and the 21 forge tests compile once instead of twice.

9. **Implemented `forge-supervisor` for real.** No longer a stub. Pure `std` — no new dependencies:
   - Spawns the vendor binary, polls it at 100ms, restarts on non-zero exit.
   - Exponential backoff, doubling from `initial_backoff_secs` to a `max_backoff_secs` cap.
   - Kills any run exceeding `tick_timeout_secs` and counts it as a crash (0 disables).
   - Stops with `Completed` on a clean exit, or `RestartsExhausted` when the budget runs out.
   - Reports progress via a `SupervisorEvent` callback so `workctl` owns all output.
   - 6 tests, including a real kill-on-timeout and a fail-then-recover case.

10. **Wired `workctl run` to the forge.** Appends `--db <path>` to the vendor args so the supervised forge targets the same database. New flags: `--vendor`, `--max-ticks`, `--dry-run`.

11. **Made `supervisor status|stop` real** via a PID file at `<db>.supervisor.pid` (supervisor PID on line 1, current vendor child on line 2, rewritten each restart). `stop` terminates the vendor *before* the supervisor so it cannot orphan a forge process. `status` detects and removes a stale PID file, which matters because SIGTERM kills the supervisor without unwinding its cleanup. Liveness and signals shell out to `kill` to avoid a `libc` dependency.

Verified end-to-end against the real binaries: supervised 2 forge ticks to a clean exit; watched backoff go 1s → 2s and give up after 2 restarts; confirmed `status` reports both PIDs, `stop` kills both with no orphan, and a later `status` cleans up the stale file.

**Current totals**: 102 tests (64 core + 21 forgectl + 11 workctl + 6 supervisor), clippy warning-free.

## Third session: agent vendors — workctl now drives real agents

12. **Added `forge-agent`** (`crates/agent`), which spawns headless agent CLIs as subprocesses and extracts their replies. Key decisions:
    - **Vendors are user-registered configs, not hardcoded integrations** — the same choice already made for the CI command. A new agent CLI is a registration, not a code change.
    - Spawned via `execve` directly, **never a shell**, so prompt text with quotes, newlines, `$(...)`, or backticks is inert. There is a test asserting a command-injection payload stays inert.
    - Stdout/stderr drained on separate threads, so a vendor emitting more than a pipe buffer cannot deadlock the poll loop (tested with >64KB of output).
    - A non-zero exit is an **error, not a reply** — feeding a diagnostic back into a flow as model output would corrupt the run.
    - Prompt delivery is `arg` (a `{prompt}` placeholder, validated at registration) or `stdin`. Output is plain text or a named top-level JSON field.

13. **Built-in presets** with honest confidence labels. `claude` is verified against Claude Code's docs (`--bare -p {prompt} --output-format json`, reply in `.result`). `codex` and `opencode` are shipped as **UNVERIFIED** best-effort defaults, flagged as such in `vendor preset` output and when installed — flags drift between versions. Antigravity was deliberately **omitted** rather than guessed at; `vendor register` covers it once someone confirms its headless invocation.

14. **`workctl vendor` commands**: `preset` (list/install), `register`, `list`, `show`, `delete`, `invoke` (one-off, for checking a registration).

15. **`workctl flow auto <flow|execution> --vendor <id>`** — the payoff. Builds each step's prompt (skills injected) → spawns the vendor → feeds the reply back through `flow_advance` → evaluates branch conditions → repeats until done. Saves after every step so an interrupted run stays resumable; passing an execution id resumes instead of starting fresh. `--max-steps` guards runaways.

Verified end-to-end with a fake CLI mimicking Claude Code's JSON envelope: a two-step branching flow ran to completion unattended, the `result` field was correctly unwrapped, skill injection reached the spawned process, a failing vendor stopped the run with a resume hint, and `--max-steps` + resume worked across invocations.

**Current totals**: 131 tests (64 core + 21 forgectl + 22 workctl + 18 agent + 6 supervisor), clippy warning-free.

## Fourth session: presets verified live, and the forge/harness bridge

16. **Verified the presets against the real CLIs** (they are installed on this machine), which changed all three:
    - `opencode` — **verified**. Needs `--auto` or an unattended run can block on a permission prompt. stdout is exactly the reply.
    - `codex` — **partly verified**. `exec` confirmed non-interactive; banner/logs go to stderr leaving stdout as the final message; failures exit non-zero. A successful reply could not be observed (account out of credits), hence a new `PartiallyVerified` confidence rather than overclaiming.
    - `claude` — **verified**, and `--bare` was **removed** from the preset: it requires `ANTHROPIC_API_KEY` and breaks the common OAuth login. Documented as opt-in.
    - Both `codex --json` and `opencode --format json` emit **JSONL event streams, not one object** — do not point `--output json` at them.

17. **Caught an in-band failure mode.** Claude's JSON carries `is_error` independent of the reply. An agent reporting failure in-band while exiting 0 would have had its error text fed into a flow as a model reply. Vendors can now declare `--error-field`; a truthy value fails the run even on a clean exit. The `claude` preset sets it to `is_error`.

18. **Built the bridge: `workctl work`.** Select (via the forge's `select_next`, or `--feature`) → bind `{{feature.*}}` placeholders into the prompt → run the flow through the vendor → optionally `--sync` to shell out to `forgectl sync-all` and reload.
    - An unknown or unbound placeholder is a **hard error before spawning** — a literal `{{feature.problem}}` reaching an agent would produce nonsense work.
    - **`work` never writes feature status from the agent's reply.** The forge derives state from git and CI, so a model claiming "done" cannot move a feature. This is the layering that makes the split worth having.
    - `work --sync` does not save its own DB copy afterwards, since `forgectl` just rewrote the file.

Verified live end to end in a throwaway git repo: the forge selected a `greet` feature, opencode received the bound context and **actually wrote a working `greet.py`**, and `forgectl sync-all` then independently confirmed it by running the real pytest suite (`ci=PASS`). Both binaries' tables survived the round trip.

**Current totals**: 147 tests, clippy warning-free.

## Fifth session: the autonomous loop, and a silent CI-gate bug

19. **`workctl loop`** — works the plan unattended: select → run agent → sync → repeat. Stops when the forge is idle, the iteration budget is spent, or every feature has stalled.
    - **Stall detection** compares forge-observable state (status, branch SHA, ci_green, compliance, review) before and after an iteration. Nothing the agent claims counts. After `--max-stalls` no-progress iterations the feature is skipped. Without this an impossible feature is retried until the budget or the account runs out.

20. **Worktrees are now ON BY DEFAULT** (`--no-worktree` opts out), and `forge-agent` gained `InvokeOptions { timeout, cwd }`. The default flipped because of a live observation: without a worktree the agent genuinely wrote the code and committed it to `main`, while the forge looked for `feature/add` and saw nothing. The loop correctly called it a stall. **Work nobody can observe is not progress.**

21. **Fixed a silent CI-gate bug in the forge** that the above exposed. `run_ci` did `git checkout <branch>` in the main repo, but git refuses to check out a branch already held by a worktree — so **CI never ran for exactly the features being actively worked on**, and `sync_all_feature` swallowed the error with `if let Ok(..)`. `ci_checks_green` stayed false forever, so nothing could ever become merge-ready, with nothing in the output to explain why. Now `run_ci`/`sync_compliance` run inside the worktree, and `sync_all_feature` reports every gate's failure.

22. **`forge-workflow` had zero tests**; it now has two covering exactly this, against a real git repo + worktree. They drive the process cwd (global state) so they take a mutex rather than racing under cargo's parallel runner.

Verified live: with worktrees the loop advanced a feature (new SHA), correctly flagged an unchanged re-run as no-progress, and advanced again. After the gate fix, `sync-all` reports `ci=PASS in=<worktree>` and `green=true`.

**Current totals**: 158 tests, clippy warning-free.

## Sixth session: the cycle closes — features can now actually merge

23. **Fixed three bugs that made merge-ready unreachable.** Verified live: a feature the agent had genuinely completed reported 7 blockers. Now it reports none.
    - **`branch-is-draft` was self-contradictory.** `draft = ahead > 0 && !merged` meant a branch earned "draft" precisely by having the commits that make it worth merging — and `sync_branch`, the call used to *verify* a feature, was what set it. Now `draft = ahead == 0`. Renamed to `branch-has-no-commits`.
    - **An unconfigured compliance gate blocked everything.** `is_acceptable()` rejects `None`, which is what a gate that never ran leaves behind. Compliance is now only checked when a compliance command is configured.
    - **`tests-did-not-execute` fired on absent counts.** Now only fires when tests were *collected* and none ran. Zero collected = unknown, not failed. Chose this over parsing counts from CI output, which would re-hardcode pytest/cargo assumptions — the thing making CI a user command was meant to avoid.

24. **Added `forgectl set-criteria` / `set-test-plan`.** `acceptance-criteria-empty` blocked merges but criteria could only be set at `add-feature` time — a blocking gate with no way to satisfy it afterwards. Uses repeated `--criterion` flags rather than a comma-delimited list, because criteria routinely contain commas (the existing `--acceptance-criteria` splits on them and silently mangles such values).

25. **`workctl loop --merge`** merges features the forge certifies as ready, then cleans up the worktree. Off by default since merging rewrites `main`. The harness never decides readiness — it shells out to `forgectl merge-feature`, which re-checks itself, so a harness bug cannot talk the forge into an unready merge.

**Demonstrated fully autonomous end to end**: two features planned → both implemented by agents in isolated worktrees → gates verified → both merged to `main` → worktrees cleaned up → loop went idle. No human intervention. Also verified the same chain with a live opencode agent up to the merge gate.

**Current totals**: 164 tests, clippy warning-free.

## Seventh session: parallel dispatch

26. **`workctl loop --parallel N`** works several features per iteration. Only the agent calls run concurrently (`std::thread::scope`); prompt building, flow advancement, saving, and worktree creation stay serial, because they all touch one DB file or one git repo. Features advance in lockstep, one step per round.

    Measured: three features with a 2s agent each finish in **2.3s at `--parallel 3` vs 6.4s sequential**, with each branch containing only its own work.

27. **Fixed a collision `flow_start` had all along.** Execution ids were `<flow>-<millis>`, so several executions started in the same millisecond — routine once a batch begins together — got the *same id* and silently overwrote each other. Now suffixed until unique. Latent before parallelism; fatal with it.

28. **Fixed a regression I introduced mid-session**: selecting only via `select_batch` skipped features belonging to no phase, because its primary pass walks phases. `select_next` is used for the primary and `select_batch` only to top up. There is now a test for unphased selection.

29. Extracted `forge_sync` so `work` and `loop` share one sync path rather than diverging.

**Current totals**: 169 tests, clippy warning-free.

## Eighth session: schema versioning (and a data-loss path it revealed)

30. **Monotonic integer schema versioning.** Files now start with `FORGEDB\0` + a little-endian `u32` version. `SCHEMA_VERSION` lives in `crates/core/src/db.rs` and **must be incremented on every change to a persisted type**. Newer, older, and pre-versioning files are each refused with a specific message instead of decoding as garbage. Migrations aren't implemented; when one is needed, dispatch on the version in `check_header`.

31. **Fixed a data-loss path this exposed.** Both binaries did `Database::load(..).unwrap_or_else(|_| Database::new())` — so an unreadable database became an *empty* one, and the next mutating command saved it straight over the user's file. A missing file already loads as empty, so any error means "exists but unreadable", which is now fatal: both binaries print the reason and exit 1. Verified against a real pre-versioning DB — the file is left intact.

32. Test temp dirs are now cleared before use. A leftover pre-header file from an earlier run failed a test, which is how the above was noticed.

**Current totals**: 174 tests, clippy warning-free.

## Ninth session: enforced sandboxing (Docker only)

33. **Agents run inside a container, and refuse to run without one.** `work` and `loop` stop with instructions unless an image is configured or `--no-sandbox` is passed explicitly. Unconfined is an opt-out, never a fallback.

34. **Docker is the only mechanism, by decision.** An earlier version also offered bubblewrap and a generic user-configured wrapper; both were removed. The project already runs CI and compliance commands in containers, so containers are the convention here, and one exercised mechanism beats several unexercised ones. `SandboxConfig` is now just `{ image, docker_args }`.

35. **The git directory is mounted alongside the worktree.** A worktree's `.git` is a *file* pointing into the main repo, and git writes refs and objects there — mounting only the worktree lets an agent edit files but never commit. Resolved via `git rev-parse --git-common-dir`.

**Containment verified against a hostile vendor** writing to an absolute path in the main checkout:
- no image configured → refused to start
- `--no-sandbox` → escaped, protected file overwritten
- under the sandbox → host file untouched; the write hit the container's ephemeral layer, so the agent reported success while changing nothing
- under the sandbox, legitimate write → persisted to the host worktree

That third result is the point: containment does not depend on the agent cooperating or noticing.

**Current totals**: 181 tests, clippy warning-free. SCHEMA_VERSION is now 3.

## Tenth session: the agent image and credentials

36. **`docker/agent.Dockerfile` ships as a reference, not the image to run.** It carries node, git, and a pinned Claude Code, and says plainly that users are expected to copy it and add their project's toolchain. Two easy-to-miss details are handled: `git config --system --add safe.directory '*'` (git refuses to operate on a repo owned by another user, which is what a bind-mounted worktree looks like from inside a container), and a note that running as root makes worktree files root-owned on the host.

37. **Credentials are forwarded environment variable NAMES**, never values: `workctl sandbox set --image X --env ANTHROPIC_API_KEY` emits `docker run -e ANTHROPIC_API_KEY`, so the host's value is read at run time and the secret never enters the database or the image. `--env NAME=value` is refused, pointing at `--arg` for anyone who really wants a literal. An unset name is reported before the run — Docker forwards nothing silently, and the agent then fails with an auth error that explains nothing.

38. **Found and fixed a leak while verifying the above.** The sandbox config stores only the name, but *flow executions persist agent replies verbatim* — so a probe agent that echoed its credential wrote it straight into the database in plaintext. Replies are now redacted against known credential values before being printed or stored. Verified: the raw secret no longer appears anywhere in the DB, only `[redacted:NAME]`.

**Current totals**: 187 tests, clippy warning-free. SCHEMA_VERSION is now 4.

## Eleventh session: an end-to-end suite with a real agent

39. **`workctl/tests/e2e_opencode.rs` runs OpenCode in the container against the real forge**, on free models (`opencode/nemotron-3.5-lightning-free`, overridable with `FORGE_E2E_MODEL`) so a run costs nothing. Four tests: work reaches the host worktree; the forge verifies real agent work and reaches `READY to merge`; the loop merges it; the main checkout stays invisible to the container. About 40–90s for the four. `./scripts/e2e.sh` builds the image and runs them.

40. **Opt-in via `#[ignore]`, not an env flag.** An env gate reported "ok" in 0.00s when skipped, which is a green tick for nothing; `#[ignore]` reports them as *ignored*. Once running, a missing prerequisite fails with instructions rather than skipping.

41. **`docker/opencode.Dockerfile`** installs OpenCode (a native binary — the installer ignores any install-dir hint and always writes to `$HOME/.opencode/bin`, so the binary is moved onto the global PATH, which also survives running as another uid). Auth is by `OPENCODE_API_KEY`, verified to work with an empty HOME, so no credentials need mounting.

42. **Found the bug that only a live run could surface: containers must run as the worktree's owner.** A container defaults to root, so git objects the agent writes into the *shared* git dir become root-owned — after which the host user cannot add objects at all. `git merge-tree` fails with `insufficient permission`, and the forge reports `branch-not-mergeable`: green CI, a good commit, and no way to merge, with nothing in the message hinting at ownership. `docker_wrapper` now passes `--user <uid>:<gid>` from the worktree's owner (via filesystem metadata, avoiding a `libc` dependency for `getuid`), and sets `HOME=/tmp` since an arbitrary uid has no passwd entry — deliberately not the worktree, which the agent commits from with `git add -A`.

43. Fixture roots are per-process. The first failed run left root-owned trees that `remove_dir_all` could not clear, so the next run silently reused a poisoned repository and failed in a way that looked like an agent bug.

**Current totals**: 190 unit tests + 4 e2e, clippy warning-free.

## Twelfth session: closing the feedback loop

44. **The loop now tells the agent what went wrong.** Previously `run_ci` persisted only `ci_checks_green` and threw the actual test output away, and no placeholder exposed it — so a retry prompt was **byte-identical** to the first attempt. The agent never learned it had failed, and the stall detector gave up two rounds later.

    - `Feature.ci_output` records what the CI command printed (capped at 4000 chars, since it is persisted and pasted into prompts).
    - New placeholders `{{feature.blockers}}`, `{{feature.ci_status}}`, `{{feature.ci_output}}`, backed by a `PromptContext` rebuilt before every step, so a repair prompt shows the verdict as it stands now.

45. **Proved it changes behaviour**, with a CI check whose failure message is the only place the required filename appears. Iteration 1: the agent flails and times out; CI reports the missing file. Iteration 2: that output is in the prompt, the agent creates the file, commits, `ci=PASS`. It could not have guessed the name.

46. **Fixed a latent panic in `truncate`** (`crates/workflow`): it sliced bytes, so any multi-byte character landing on the cut would panic — and it is now handed arbitrary CI output. Counts characters instead.

**Current totals**: 196 unit tests + 4 e2e, clippy warning-free. SCHEMA_VERSION is now 5.

## Thirteenth session: pin the model, drop the key requirement

47. **The `opencode` preset now pins a model, and a free one.** It previously omitted `-m`, so it used whatever the account default was — a default that *rotates and has been a paid model*. Adopting the preset could bill someone who never chose a model; some of this project's own exploratory runs went to `opencode/kimi-k2.7-code` that way. Free models exist only on the `opencode/` (Zen) provider — nothing under `opencode-go/` is free. A test enforces both properties so the pin cannot drift.

48. **`claude` and `codex` presets are marked BILLS YOUR ACCOUNT**, since neither has a free tier and pinning cannot make them free.

49. **The e2e suite needs no API key.** OpenCode serves free models keyless, verified with an empty HOME and the variable unset. The key is forwarded only when the caller has one — listing an unset name would warn on every run about a credential the free models do not need. Whole suite: 4/4 in 30s with no key, and the free model's cost stayed at $0.0000.

50. **Fixed a real bug found through flakiness.** `flow_auto_drives_a_flow_to_completion` failed intermittently under `cargo test --workspace` but never alone: writing the prompt to a vendor's stdin failed with `Broken pipe`. A vendor is free to exit without reading its input — because it ignores stdin, or because it failed early — and under load the child won that race. EPIPE says nothing about whether the run succeeded, so it is now ignored and the exit status decides, exactly as a shell pipeline does for `yes | head`. Any vendor that does not drain stdin was affected, not just the test's `echo`. Verified with 8 consecutive clean workspace runs.

**Current totals**: 199 unit tests + 4 e2e, clippy warning-free.

## Fourteenth session: stop wasting work, and stop losing it

51. **The loop no longer re-works finished features.** Selection scores by phase and risk, not merge readiness, so a feature with every gate passed stayed selectable — 66s of wasted model time in the run that surfaced it. Such features are now merged (with `--merge`) or reported once and skipped. A merge that keeps failing also gives up rather than retrying every iteration.

52. **Concurrent writes are no longer lost silently.** Demonstrated first: a second process set a feature to `specced`, and a long-running process saving its stale copy reverted it to `proposed` with no error. `load` now records the file's (mtime, length) and `save` refuses when that changed. Readers are not blocked and no lock is held. Verified against the real binaries — the concurrent write survives and the loop reports why it could not save.

## Known remaining work
- **Paid vendors are untried.** Claude, Codex, and Antigravity need only an image and a vendor registration — nothing in the harness is OpenCode-specific — but none has been run. Codex was out of credits when checked.
- **Live-model flakiness is unmeasured.** The suite passed twice in a row, not fifty times. The tasks are deliberately small and assertions are on filesystem and forge state rather than model prose, but a weak free model could still fail to follow the commit instruction.
- **Redaction only covers values the harness knows.** A secret the agent reads from a mounted file, or derives, is still stored verbatim in the execution log.

## Important constraints

- No system dependencies beyond the existing crates.
- `forgectl` must remain inference-agnostic.
- Keep the same coding style: clap derive, bincode persistence, minimal I/O in core.
- Do not create GitHub issues or PRs without explicit user permission.
