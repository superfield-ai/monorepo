# Architecture

See the [documentation index](README.md) for one canonical owner per design
topic. This page is the architecture as built.

The current implementation status and the gaps separating the design from a
production claim are maintained in [Architecture status after the Astra
review](architecture-status.md). Read that page alongside this document when
evaluating whether a boundary is implemented or only specified.

## Plan Repo

The plan is not a single opaque database file. It lives in a **plan repo** — a directory (`<store>`, `<code-repo-stem>.plan` by default, a sibling of the code repo; `.forgectl.plan` outside a git repo; anywhere `--db <path>` names) that is a linked git **worktree**, checked out on a dedicated `plan` branch, of a bare repository at `<store>.git`. `plan.yaml` holds project-wide settings, and every feature, group and roster entry is its own YAML file (`features/<id>.yaml`, `groups/<id>.yaml`, `peers/<node-id>.yaml`), moved into `archive/<YYYY>/<MM>/` once it reaches `merged` or `wontfix`. `--db` still names *the store*, exactly as it always named `.forgectl.db` — it just names a directory now. See `crates/core/src/plan/paths.rs` for the full resolution table (including the `.plan`/`.plan.git` handling for a shell standing inside the store itself) and `crates/core/src/plan/mod.rs` for the module overview.

## Per-File Format Versions

Every plan file stamps a `format_version` — `PLAN_FORMAT_VERSION` (currently `6`, in `crates/core/src/plan/schema.rs`, whose doc comment keeps the history), a **per-file** version distinct from the old whole-database `SCHEMA_VERSION`. A file at the current version reads with the current reader; an older one (or one with the key absent) reads with the ancestor shape and upgrades forward; a newer one still loads with the current reader — unknown keys ignored, missing keys defaulted — but is not eligible to be rewritten by this build until it knows the new shape. A version bump therefore never refuses to load, which is the specific failure this replaces: `SCHEMA_VERSION` (`crates/core/src/db_header.rs`) still exists, but now names only the `export`/`import` JSON envelope version (see [Schema versioning](#schema-versioning) below) — nothing on disk carries it, and it gates nothing on the load path.

A feature file that carries `pending_merge` is written at version 7 (`PENDING_MERGE_FORMAT_VERSION`), and no other file is. Its `format_version` is not the number but the format marker, the text `'7 upgrade forgectl past 0.23.0: open criteria, not damaged'` (`PENDING_MERGE_FORMAT_MARKER`, `forgectl-waiting-state-followups`). See [A merge with open criteria](#a-merge-with-open-criteria) and [Older builds and a waiting feature](#older-builds-and-a-waiting-feature). So a store with no feature in that state stays writable by a build that predates it. A build that knows the marker reads the number it starts with, so a later marker reads as a newer file. Any other text in the key is damage.

Version 6 removed keys rather than adding one (`forgectl-same-group-parallel-by-default`, owner decisions of 12 November 2026 in [decisions.md](decisions.md)): feature files lose the parallel-safe flag and the parallel-group name, and group files lose the group's parallel flag, its serialization reason and its parallel groups. [decisions.md](decisions.md) names each key and quotes every stored value before it went. A v5 file upgrades on load through the ancestor readers, which no longer name those keys, and the next save writes it without them. The asymmetry runs the other way for an older build: forgectl 0.20.0 reads two of the removed keys as required, so it reads every v6 file as newer and unreadable and skips it. It refuses to save while such a file is present, so nothing is lost, but it sees an empty plan. Every node moves to a v6 build in one step.

## Write Lock

A save holds an `flock` on `<store>.write-lock` for the whole of its work, so two `forgectl`/`workctl` processes never interleave inside one store — the second waits for the first and runs against what it left behind. That lock is advisory: it excludes only builds of this tool, not a human editing a file in the checkout by hand or an older binary on the same machine. Underneath it, per-entity guards do the work the old whole-file `(mtime, length)` stamp check used to do at one coarse grain: `Inspection::of` re-reads every plan file a save means to touch and refuses to write over one that changed since load, naming it as contested; `still_as_inspected` repeats that check immediately before each file's `rename`, closing the gap between the two; and the plan branch itself is the final arbiter — a save publishes with a compare-and-swap on the branch tip it built on, and one that lands after a genuine conflicting write is refused by name, with a retryable exit code, rather than silently overwritten. The two node-local sidecars (`derived.json`, `local.json`, living in `<store>.git/forgectl/`, on no ref — see [Persistence](#persistence) below) get a fourth guard instead of the branch: written, then read back, with any entry that reverted to its pre-write value re-applied. This is the same lost-update guarantee the old stamp check gave, restored at per-file granularity, plus a compare-and-swap the whole-file design never had; `crates/core/src/plan/mod.rs`'s module doc spells out exactly what each guard closes and what it does not. `merge-feature` is the exception to saving around a contested file: it binds its feature to every flake audit, and a contested feature or audit refuses the whole save ([Flake audits](#flake-audits)). The recheck covers every bound audit the save read, one it did not change as much as one it did, and a retry of a refused bound change is refused again, so after one refusal a `forgectl shell` session drops the change, reloads from the disk and its later saves work. A bound save holds its sidecar write until the plan commit has landed. Before the commit it records the derived entries (the cached merge commit above all) in `<store>.git/forgectl/repair.json`. If the sidecar write then fails, the next command that loads the store restores those entries, under the write lock, for every feature the plan shows as archived or as waiting at the recorded commit, and removes the record. The second case keeps the CI exit code and the replaced commit ids of a waiting feature. A save that fails before its commit removes the record.

The forge CLI lives in a **library** (`src/lib.rs`, exposing `run()`) with one thin binary over it: `forgectl` (`src/main.rs`). It used to ship a second, `fctl` (`src/bin/fctl.rs`), as a short alias; retired once every self-description the tool emits — the version banner, clap's usage output, every refusal — turned out to already say `forgectl`, so the alias was teaching agents a name the binary did not actually answer to.

## Installed Binaries Drive the Work

- `target/debug` and `target/release` hold builds **under test**. Tests run them; nothing drives the plan with them.
- The installed release on `PATH` (`~/.local/bin`, written by `scripts/install-release.sh`) **drives the work**, for this repo and every other project on the node.
- A newer build reaches `PATH` only through a release: version bump, build, install, flowd restart (`AGENTS.md`, "The release cycle").

The plugin resolves `$FORGECTL_BIN`, then `forgectl` on `PATH`. It never resolves a build under `target/`.

### Build stamps and flowd's input fingerprint

- The build scripts of `forge-core`, `forge-oci` and `forge-rustc-cache` stamp the git commit into their binaries. They watch only paths that exist: `HEAD`, the ref it points at and the workspace `Cargo.lock`, as `crates/core/build/git_watch.rs` finds them, in a worktree too. A build with no change reruns none of them.
- `forge-core` also bakes in a fingerprint of flowd's inputs: the packages of the `forge-flowd` closure in the workspace `Cargo.lock`. A registry package counts by version and checksum, a workspace member by its git tree. The workspace is the one that holds the crate, which in the monorepo is the repository root. A change to a lock entry outside the closure keeps the fingerprint.
- The stale-flowd check reads equal fingerprints as the same flowd code and accepts the daemon whatever the two commits are. An empty fingerprint falls back to comparing commits by ancestry. It is empty outside a git checkout, when a member of the closure has no directory the workspace names, and when the build script finds an uncommitted change to an input.
- A missing workspace `Cargo.lock` is refused by name and fails the build. It means a wrong path, which an empty fingerprint would hide.
- Not covered: the root manifest's `[profile]` tables, `.cargo/config.toml`, the Rust toolchain and the features other packages in one cargo command turn on are in no fingerprint. Neither the stamp nor the fingerprint is taken again for an uncommitted edit alone. A binary built that way can carry the clean tree's fingerprint, so release builds come from a clean tree (`AGENTS.md`, "The release cycle").

## The hosted plan adapter

`ctl-hosted-plan-adapter`, 22 December 2026. Platform owns the hosted forge, where agents act and humans read (Owner decision, 22 December 2026, recorded in [docs/prototypes/forge-prototype-plan.md](../../docs/prototypes/forge-prototype-plan.md) section 3). Everything below is an engineering choice.

`forgectl-hosted-plan --listen 127.0.0.1:<port> --project <id> --repo <checkout> [--db <store>]` serves one project's plan to Platform. It is package `forge-hosted-plan` (`crates/hosted-plan`), built on the `forgectl` library: a ticket is a feature, and a write is `forgectl::execute_command` followed by `Database::save`, so the plan has no second format and no second set of rules. The wire shapes are `forge_core::hosted_plan`, and the route and the listener are `forge_ci::hosted_plan_adapter`.

- **One route.** `POST /plan/calls`, a JSON body with `schema`, `call_id`, `project` and `call`. `200` carries the reply. Every `4xx` and `501` changed nothing. A `5xx` means the outcome is unknown. Each error body has `error` (a stable name), `detail` and `retryable`.
- **Trust boundary.** The listener refuses to start on any address but loopback. `--credential-file <file>` names a file with one secret of at least 32 characters that not every user of the host can open. Each call must then show it as `Authorization: Bearer`, or it is `401 plan_credential_refused` before its body is parsed. Platform is configured with the same secret (`plan_credential_file`). Both sides read their file again for each call, so a new secret needs no restart. Without the flag every process on the host that can open the port can write the plan, as every process that can write the store's files already can, and the program says so when it starts. The credential is implemented, compile only, untested. `member` and `entered_by` are names Platform authenticated. ctl records them and cannot check them. A request with an `Origin` header is refused, so a page in a browser on the host cannot write.
- **Attribution.** Each write is one plan commit whose body ends in the trailers `Hosted-Call`, `Hosted-Digest`, `Hosted-Member` and `Hosted-Result`.
- **A repeat is the same call.** The commit trailers are the ledger, so the record of a call and its effect land in one compare-and-swap, and a plan sync carries both. A repeat with the same `call_id` and the same body answers what the first one answered and changes nothing. The same `call_id` with another body is `409 call_id_reused`.
- **Several writers.** A write names the `revision` it read. It is a digest of what the contract can show or change, so a sync or a claim does not make it stale. A stale one is `409 stale_revision`. A save another writer overtook is `409 lost_write`, `retryable: true`, with nothing written.
- **The remote.** `--remote <name>` names a Git remote of the checkout: the hosted service's, where agents push. It is off by default, and then nothing is fetched or pushed. With it `queue-enter`, `compose-candidate`, `answer-question` and `close-ticket` first fetch every branch into `refs/remotes/<name>/`, and the branches of the tickets the call is about follow it. After a composition is saved, the candidate's branch `integration/queue-<ticket>` is pushed. Trunk is never fetched over and never pushed: a landing moves it on both sides. A composition while the two trunks differ is `trunks_differ`, `retryable: true`. A remote that does not answer is `remote_unreadable`, `retryable: true`. The credential is the checkout's own Git configuration. The code is `crates/hosted-plan/src/remote.rs`. Implemented, compile only, untested.
- **Closing.** `close-ticket` is `force-close --merged` and nothing else. It asks flowd's gate and marks the close unattested. It needs the ticket's own work on trunk, and a branch tip that trunk holds is not enough: an agent can push one of trunk's commits, or another ticket's, under the ticket's branch name. One of two records has to say so. Either the plan saw that very tip while trunk lacked it, which `queue-enter` records. Or a merge on trunk's own line brought the tip in after `open-ticket`, whose plan commit names trunk's commit in the trailer `Hosted-Trunk`, and that merge is no other ticket's landing. A ticket opened by another program has no such trailer, so only the first record can close it. Changed 22 December 2026, implemented, compile only, untested. Any other ticket is refused `403 close_needs_owner`: dropping work is `--wontfix`, which only the owner runs (`docs/engineering-strategy.md` section 4).
- **Workflows.** `register-workflow`, `resolve-workflow` and `list-workflows` are flowd's calls, passed on under the one session the operator enrolled for this program (`flowd-workflow-registration-by-call`). They need `--flowd`, `--flowd-installation`, `--flowd-trust` and `--flowd-credential`. Without them each is `501 hosted-plan-flowd-not-configured`. flowd decides: its `policy.yaml` must have a `workflow_registration` entry that names the session, and it is `403 flowd_policy_denied` otherwise. Registering grants no secret. These calls read and write no plan, so no plan commit records them. A repeat is safe because the same bytes are the same version. The flags are not the `flowd.*` configuration keys: `flowd.endpoint` there turns off the `flowd.socket` that `admit-candidate` reads. Implemented, compile only, untested.
- **What makes a candidate green.** flowd does, and ctl reads it from flowd itself. By default `admit-candidate` reads flowd's run ledger. With `--landing-workflow <version>` and `--landing-receipt-keys <id>:<hex>,...` a call may also name one protected attempt, by `execution_id`. The name is a pointer and proves nothing. This program reads the attempt over gRPC and wants all of these: a protected installation, the candidate's commit, the operator's landing workflow, every required step passed, and a receipt under a trusted key that is at most 24 hours old (`forge_core::attempt_proof`). So the run that makes a check green for Platform admits the candidate too, and it runs once. flowd shows an attempt to the session that began it, and to a session that `attempt_readers` in flowd's `policy.yaml` names. `--flowd-runs-credential <file>` holds the credential of a session that may read, when this program's own may not. `--landing-closed-account-key <id>` names the one landing key whose `protected-closed-account` receipts count too. Without it only `protected` counts. **Prototype only:** `--prototype-only-landing-unprotected-key <id>` names the one landing key whose `developer` receipts count too, which is a flowd that is not protected (forge prototype plan, owner decisions 12 and 14, and the owner's answer of 23 December 2026). It is off by default and is no product setting. Every other check stays, and the program says at its start that the flag is set. A call that names no attempt, and a program without the two flags, use the run ledger as before. `merge-feature` still asks the policy of `flowd.socket`. A plan with an `executor-trust` policy still wants its own receipts in the ledger. Implemented, compile only, untested.
- **A landing that was cut off.** A landing moves this trunk and then the hosted remote's. `confirm-landing` says whether this trunk already took a candidate, at exactly that commit, on a pass of flowd's. It moves no ref, and the age of the pass does not matter. A candidate this trunk does not hold is `409 landing_not_begun`. Implemented, compile only, untested.
- **A failed run.** `park-failed-run` takes the ticket of a failed candidate out of the line when flowd says that a check failed, by the run ledger or by the named attempt. A run that expired, was cancelled or lost its runtime failed no check, and it is `409 candidate_not_red`. The candidate must hold that one ticket. The head of a serial line always does, so its failure needs no split. The ticket may enter again with a new commit, or after trunk moved. Nothing lands. Implemented, compile only, untested.
- **Reuse predictions.** `read-reuse-predictions` reads what flowd predicted (`flowd-reuse-receipt`), the newest 100 runs, and whether flowd is in `shadow` or `enforce`. Each check is recorded as `decision: run`, beside its real result. A project with no `check_reuse` entry is refused, never answered with an empty list. It enforces nothing. Implemented, compile only, untested.
- **Sharp as the composer.** `--sharp <program>` runs `sharp compose-candidate` in the checkout. Before it composes, Sharp has Git refuse every push to `refs/sharp` and `refs/notes/sharp` there, by `receive.hideRefs` in the checkout's own configuration. A checkout that already holds such a ref without that setting is refused, because nobody can say who wrote it. Sharp's gate runs only in the sandbox launcher that `SHARP_CHECK_SANDBOX` names in this program's environment. Without `--sharp` no Sharp gate runs on a candidate. Implemented, compile only, untested.
  - **With no launcher** Sharp refuses a tree that has a gate (`sandbox_unavailable`). The queue's answer is `composition_failed` with Sharp's reason in full. Nothing composes in Sharp's place.
  - **`--sharp-gate-by-queue-run`** (forge prototype, 23 December 2026) asks Sharp to run no gate. flowd's run of the candidate is the gate then, as the forge plan says in section 4.9 step 6: "The queue tests trunk, plus the tickets ahead, plus this ticket. Sharp merges." A candidate lands only on flowd's pass of that very commit, so the flag needs `--sharp` and `--flowd`. Off by default. `forgectl queue-split --sharp` does not have it: a split still runs Sharp's own gate. Compile only, untested. It ran once on the development host's demo.
- **A ticket behind trunk lands from the hosted queue.** `branch-behind` keeps the local loop from a run of a stale base. The hosted queue's candidate is the merge of trunk and the tickets, and `run-stale` refuses a candidate that trunk moved past. So at the landing the hosted service clears `branch_behind` for the tickets of a candidate that descends from trunk (`admit` in `crates/hosted-plan/src/lib.rs`). Before 23 December 2026 a ticket that entered after trunk moved got a green candidate that never landed. Compile only, untested, ran on the forge demo.
- **A candidate that is not current.** `read_candidate` answers `current: false` for a candidate that has not landed when a ticket of it is not in the line at the commit merged. It is the rule `line_changed` refuses a landing by.
- **The split.** `forgectl queue-split` composes with the composer that made the candidate. The batch record names it when it is not plain git. A split with another one is refused `candidate_composer_differs`. `--sharp <program>` is how a candidate Sharp composed is split. Implemented, compile only, untested.

## Motivation

**Why forgectl instead of `gh`?** Coordinating work through `gh` — issues, PRs, labels, status checks — means every read and write goes through GitHub's API, and in an agent loop it often means an LLM call just to answer something mechanical: is this ready to merge, what's next in the queue. That's slow, and it spends inference on questions that have a deterministic answer. What agent-driven development actually needs from a forge, at this point, is narrower than what `gh` provides: **worker lanes** (what can run in parallel right now), **a ledger** of what's planned and what's done, and **CI gates**. All three are computable locally and deterministically from git and a small dependency DAG — no server round trip, no model call to find out what's ready. forgectl is that minimum coordination layer, running against a local file instead of a hosted API.

### The DAG is a merge queue, extended backwards

The closest existing thing to what `forgectl` does is a **merge queue** — GitHub's, or bors/Zuul/Graphite before it. A merge queue exists because two pull requests can each be green in isolation and broken once both land, so it refuses to trust a green check taken against a stale base: it serializes candidate merges, re-tests each against the trunk it will actually land on, admits them in order, and evicts the ones that fail.

`forgectl` runs that same loop, and the pieces line up almost one to one:

| Merge queue | forgectl | Where |
|---|---|---|
| Queue of candidates | Ready features, in plan order | `dag::ready_features`, `dag::select_next` |
| Admission gate ("is this landable?") | `check-merge-ready` reason codes | [Merge readiness checks](#merge-readiness-checks) |
| Land the head of the queue | `merge-feature` | trunk from `show-default-branch` |
| "Tested against a stale base" | `branch-behind` reason code | rebase before the gate passes |
| Batching entries, with overlaps between *declared* files reported, not refused (forgectl stores and reports; integrators enforce) | `expected_touchpoints`, `depends_on` | `dag::select_batch_with_skips`, `dag::wave_report` |
| Priority insertion / queue jump | `bump-now` | overrides plan order, never dependencies |
| Evicting an entry that keeps failing | Spin detection | `dag::is_spinning`, `SPIN_THRESHOLD` |

Two differences are the point of the thing rather than incidental.

**It is ordered by declared dependencies, not arrival order.** A merge queue is FIFO over whoever finished first, which makes the order an accident of timing. forgectl's order comes from the dependency DAG plus group plan order, so it is the same on every machine and every run, and it is knowable before any of the work starts. That is what makes it answerable without an LLM call: "what is next" is a graph query, not a judgement.

**It extends the queue backwards past the code.** A merge queue only ever orders *finished* work waiting to land. The same ordering machinery here runs from before the work exists — `select-next` hands out what to *build*, and `check-merge-ready` gates what may *land*, off one graph. `forgectl capture` is the on-ramp for work that got started without a queue entry at all; the [trunk guard](#trunk-hygiene) is the refusal to hand out a new entry while the last one is still loose in the working tree.

**It is active, not a PR-review queue.** There is no draft-to-ready-for-review handoff and no default human approval pause. An agent is responsible for completing the feature's required checklist items and test criteria, recording the evidence, and refreshing the branch facts. `forgectl` is deliberately agnostic about how those obligations were satisfied: a checklist may require human review, but that is a feature requirement rather than a universal platform gate. Once the current, conflict-free branch has the required recorded CI and derived review facts, `check-merge-ready` is green and the queue merges it immediately. A claim, an agent's assertion, or a partially checked checklist never substitutes for those recorded merge facts.

The practical consequence is that "worker lanes" and "merge queue" stop being two systems. A conventional setup needs a planner to decide what to work on and a merge queue to decide what may land, and the two share no state, so nothing tells four agents that the four features they were handed all edit the same file. Here both answers are derived from one DAG, and the selector reports, for every pick in a wave, each other pick and each feature another caller has claimed whose `expected_touchpoints` meet it, plus whether it declared any touchpoints at all.

**forgectl stores and reports; integrators enforce.** Owner decisions of 12 November 2026 ([decisions.md](decisions.md)): every feature is presumed parallel safe, anything that must not run beside another needs a `depends_on` edge, and forgectl sets no file-conflict policy of its own. So a wave is bounded only by `-n`, the ready set and the bump prefix. An overlap or an empty declaration is a line in the report (`OVERLAP <id> <with>: <paths>`, `UNDECLARED <id>`, and `overlaps` / `touchpoints_declared` in `--json`), never a reason to leave a feature out. The integrator — `workctl`, the superfield-auto supervisor, a consumer's loop — reads that report and applies its own policy; `workctl`'s is in [Parallel dispatch](#parallel-dispatch). Three limits of the report, all real:

- **The report compares two *declarations*, not two diffs.** A file neither feature listed in `expected_touchpoints` is a collision no selector can see, so a thin declaration buys a thin report.
- **`bump-now` can put more than `-n` features at the head of a wave.** The bump prefix hands out every eligible bumped feature; `next` cuts the wave to `-n` and lists the rest as `beyond -n`, while `select-batch` and `lease-batch` return the whole prefix.
- **The audit does not backstop every undeclared record.** `audit-features` reports `missing expected_touchpoints` from `specced` onward, but `dag::touchpoint_findings` returns early on a `proposed` record and says only `missing acceptance_criteria` about it — which is exactly the shape a bare `add-feature` leaves behind. `validate-feature` and `show-feature` are quiet about it too, so for those records the wave's own `UNDECLARED` line is where the emptiness surfaces.

**Why workctl on top of forgectl?** forgectl deliberately doesn't know an LLM exists. Everything that follows from actually running an agent against the plan it derives needs its own layer: **scripted skills**, so a procedure runs the same way every time instead of the agent improvising it — this is what makes evaluation less stochastic; **isolation stronger than a worktree**, since a worktree scopes where an agent *starts*, not what it can touch (see [Sandboxing](#sandboxing) below) — containers are the actual boundary; **multi-model routing and failover**, since one hardcoded vendor means one bad model or one outage stalls the whole loop; and **integration with the local, offline forge** itself, rather than re-deriving readiness and dependency logic inside the harness. workctl is that layer.

> **Dogfooded here.** `workctl run` (see [The continuous loop: `workctl run`](#the-continuous-loop-workctl-run)) drove `flow-json-report-overrides-style-rules` from claim to merge through flowd with no operator step, recorded as CI run `20261019T104128Z` and merge `4a6084b`. That is the one unattended loop for this repo. The plugin `demo-loop` skill is a single bounded turn, not a loop, and no host surface drives one.

## Usage modes

The two binaries are loosely coupled, Unix-tool style: each is useful alone, and the only thing binding them at runtime is a shared store format (the plan repo — see [Plan Repo](#plan-repo) above) plus a handful of optional subprocess calls, not a compiled dependency in either direction (see [Dependency direction](#workspace) and [Coupling, precisely](#coupling-precisely) below). They can be adopted at three independent levels: **forgectl alone**, **workctl alone**, or **forgectl plus workctl**. Which one fits depends on whether an existing agent harness (Claude Code, say) is already your home base, whether you just need a flow/vendor runner with your own notion of "what's next," or whether you want an unattended loop that owns the whole cycle.

### forgectl standalone — home base is an existing harness

If Claude Code (or another agent harness) is already how work gets organized, forgectl can be adopted purely as its plan/state layer, with no workctl involved at all. Three ways this shows up:

- **a) Custom skills that shell out to `forgectl`.** A Claude Code skill's actions are just shell commands, so a skill can call `forgectl show-ready`, `forgectl select-next`, `forgectl set-status`, and so on to read and mutate the DAG as part of an ordinary session. This is a skill *file* (markdown + instructions read by Claude Code), which is a different mechanism from a workctl "skill" (a registered flow, run — not spliced as text — wherever another flow references it) — see [Skills are flows](#skills-are-flows) below.
- **b) A shared agent plugin that designates forgectl as the way to organize work.** One plugin source at [`plugins/forgectl`](../plugins/forgectl) carries both the Claude Code and Codex manifests plus native `status`/`next`/`add`/`spec`/`replan`/`capture`/`done`/`backup`/`demo-loop` skills. Both marketplaces install that same source root; OpenCode exposes the same skill files through symlinked command names and keeps only its host-specific hook in `plugins/opencode`. This gives each host its native invocation syntax without committing copies of the workflow bodies. `merge-feature` itself pushes forgectl's configured trunk branch (`show-default-branch`) to `origin` after a successful merge (opt out with `--no-push`), so GitHub stays a backup mirror rather than a review gate — this used to be a separate plugin `PostToolUse` hook, folded into `merge-feature` so it fires for every caller (including `workctl` subprocesses), not just Bash commands Claude runs directly.
- **c) Adhoc REPL work against `forgectl shell`.** A human, or an agent in an interactive session, can use the [interactive shell mode](#interactive-shell-mode) to sort, reorder, annotate, and add to forge state by hand, while a separate autonomous loop — `workctl loop`, or something else entirely — drives the actual feature work elsewhere against the same DB. Because forgectl doesn't know or care what's on the other end, this kind of adhoc curation and an unrelated automated loop can share one plan store without either needing to know about the other — see [Write Lock](#write-lock) above for how concurrent writers are actually handled.

### workctl standalone — a flow/vendor harness with no forge involved

workctl can run with no `forgectl` binary on the machine at all. At the Cargo level `workctl` links `forge-core`, `forge-flow`, `forge-agent`, and — since `run:` steps landed — `forge-ci`, for the one type `forge_ci::exec::RunExecutor` and nothing else (see [Dependency direction](#workspace)) — never the `forgectl` crate, and no longer `forge-supervisor` either (`workctl-continuous-loop` moved `run`'s supervision in-process, see [The continuous loop: `workctl run`](#the-continuous-loop-workctl-run)) — and confines its DB use to the `vendors`, `flows`, and `flow_executions` tables. A missing `--db` file just loads as an empty `Database`, so there's nothing to run first to bootstrap one.

What this gets you without forgectl:

- **Flow and vendor management is untouched.** `workctl flow register/list/show/versions/approve/rollback`, `workctl flow start/advance/auto`, `workctl vendor add/list`, `workctl sandbox`, and `workctl supervisor status`/`stop` never reference the forge — they only read/write the tables above (`supervisor stop` shells out to `kill`, not to `forgectl`).
- **`workctl work --feature <id> --no-worktree`** (an explicit `--feature`, `--no-worktree`, and no `--sync`) skips `Database::select_next()` and every forge shell-out — it just needs *some* feature record already sitting in the shared DB. Nothing requires that record to have been put there by `forgectl`; anything that writes a valid `forge_core::Database` file works. `workctl/tests/standalone.rs` runs exactly this list — including a `forgectl`-requiring shape alongside it — with `forgectl` unreachable, so the claim is checked rather than aspirational.

What you give up by staying standalone: DAG-based work selection (`select_next()`, used when `--feature` is omitted), worktree isolation (`--worktree`, on by default for `work`), git/CI-derived readiness (`--sync`, and `loop`'s/`run`'s always-on per-round sync), merge gating (`--merge`), and `workctl run` outright — like `loop`, it always needs a real forge (its round-end sync runs unconditionally on anything it works, the same reasoning `loop` documents in [Coupling, precisely](#coupling-precisely)) and refuses immediately, before its first reload, if `--forge` cannot be run. All of this is described under [forgectl standalone](#forgectl-standalone--home-base-is-an-existing-harness) above and in [Coupling, precisely](#coupling-precisely) below, which also covers what happens when one of these is asked for and no forge can be found: a loud, immediate refusal rather than a crash partway through. Own that yourself, or reach for the next mode.

### workctl + forgectl together — a headless supervisor closing the whole loop

If the goal is unattended, end-to-end automation — a loop that selects work, drives an agent, and verifies the result with no human in it, rather than "Claude Code with forge state on the side" — that's workctl pointed at a real forge. `workctl work`/`workctl loop` (below) delegate the actual coding to a headless agent CLI, which can be Claude Code itself (via the `claude` vendor preset) or another registered vendor, and delegate work selection, worktrees, and readiness back to `forgectl`.

> **Dogfooded here.** `workctl run` (see [The continuous loop: `workctl run`](#the-continuous-loop-workctl-run)) drove `flow-json-report-overrides-style-rules` from claim to merge through flowd with no operator step, recorded as CI run `20261019T104128Z` and merge `4a6084b`. That is the one unattended loop for this repo. The plugin `demo-loop` skill is a single bounded turn, not a loop, and no host surface drives one.

Adopting this combined mode is a different integration shape than either standalone mode, and it comes with prep work they don't need:

- **A skill is a registered flow, not a file.** There's no separate skill type or directory — `@skill:<id>` in a step's prompt runs the flow registered under `<id>` to completion and splices in its output (see [Flow control](#flow-control) and [Skills are flows](#skills-are-flows) below). Bringing existing Claude Code skills into a workctl loop means porting their content into a registered flow (a single-step one, typically) and porting the surrounding procedure into flow YAML with `expect`/`branches`/`goto`, since it's workctl — not the agent — that owns routing between steps once the loop is unattended.
- **Isolation is containers, not the host.** `workctl work`/`loop` refuse to run unsandboxed. The only bypass is `--debug-no-sandbox`, hidden from `--help` and kept for debugging (owner decision 22 October 2026: `--no-sandbox` is retired and refused as unknown), and the unattended `workctl run` refuses even that; the default path requires a Docker image containing the agent CLI (see [Sandboxing](#sandboxing) below). Neither standalone mode above needs this, since a human-supervised session isn't being run unattended.

#### Coupling, precisely

The earlier table still holds: standalone forgectl treats the forge as a library/CLI that any harness — including a human typing into a shell — can call into, and standalone workctl treats the flow/vendor layer as usable with no notion of a forge at all. Put together, the coupling between them is intentionally thin and comes in two distinct forms, neither of which is a compiled dependency:

- **Library-level**: both binaries link `forge-core` for the DB format, and both now link `forge-ci`. The harness links it for exactly one type — `RunExecutor`, which runs a `run:` step's commands (`grep -rn forge_ci workctl/src` is one line) — because the step engine is shared and reimplementing `run:` in the harness would be a second opinion about which kinds exist. Two consequences worth stating plainly: `workctl` reaches `forge-git` transitively through it, since spawning a command *is* `forge_git::run_in("sh", …)`; and it still names no `forge-git`, no `forge-workflow` and no `forgectl` dependency of its own, so it derives no readiness and no verdict. It's coupled to the shared, inference-agnostic data model plus that one deterministic executor — not to the forge binary, and not to anything that decides what is true.
- **Process-level, and entirely opt-in**: `workctl work`/`loop`/`run` shell out to a binary named by `--forge` (default `"forgectl"` for all three, since `workctl-continuous-loop` retired `run`'s old `--vendor`/`--forge` alias along with the child process it used to name) for five things, named once as the `ForgeOp` registry in `workctl/src/forge_binary.rs`: `ensure-worktree`/`find-worktree` and `cleanup-worktrees` behind `--worktree`/`--merge`, `sync-all` behind `--sync` (and, for `loop`/`run`, always — see below), and `merge-feature` behind `--merge`. Plus `select_next()`/`select_batch()` reading forge-populated `features`/`groups` when `--feature` is omitted. Swapping `--forge` to point at anything that implements the same handful of subcommands works exactly as well, which is the point of shelling out instead of linking. `run` no longer shells out to `forgectl auto-loop` at all — see [The continuous loop: `workctl run`](#the-continuous-loop-workctl-run).

  **Which commands need it, and which never do.** `workctl vendor *`, `workctl flow *`, `workctl sandbox *`, and `workctl supervisor status`/`stop` never touch a forge binary at all — they only read/write the `vendors`/`flows`/`flow_executions` tables (`supervisor stop` shells out to `kill`, not `forgectl`). `workctl work --feature <id> --no-worktree` with no `--sync` is the same: an explicit `--feature` skips `select_next()`, and neither flag being set means neither `ensure-worktree` nor `sync-all` ever runs. Every other shape of `work`, and `loop` and `run` outright, do need a real forge: `work`'s default is worktree mode, and `loop`'s/`run`'s round-end `sync-all` runs on anything either works regardless of `--worktree`/`--merge`.

  **The preflight, and what it buys.** Every command above that *might* shell out resolves `--forge` exactly once, via `require_forge` — spawns `<forge> --version` (cheap and side-effect-free: clap's `--version` handling returns before any subcommand runs) — before `work`/`loop` take their first claim and before `run` reloads the plan for its first cycle. A binary that can't be spawned is `EXIT_REFUSED` (6), with a message naming the binary, the flag, and which operations needed it — not the bare "No such file or directory" a `Command::new(forge)...output()` deep inside a run used to surface after a claim had already landed on disk. The two `ensure-worktree` call sites that can still fail *after* that check — a real race, or a forgectl that refuses on its own terms (a dirty trunk, say) — release the claim they were taken under (`release_claim_and_save`) rather than leaving it to sit for a full lease (`ClaimState::lease_secs`, four hours); once an agent has actually started, nothing un-claims automatically, since the worktree may hold a real, if incomplete, attempt. `run`'s own dispatch loop (`dispatch_one_unit`) re-probes `--forge` on every cycle past that initial check too — a forge that stops answering mid-run is a transient failure it retries with backoff, not a crash — see [The continuous loop: `workctl run`](#the-continuous-loop-workctl-run). None of this makes `workctl` standalone in the sense of reimplementing what `forgectl` does — no `forge-git` dependency was added, and worktree/merge/sync logic stays exactly where it was — it only makes the boundary an honest, loud refusal instead of a crash that also happens to have already staked a claim.

## Workspace

The codebase is a Cargo workspace (root `[workspace]` with `members = ["crates/*", "workctl"]`):

| Crate | Path | Purpose |
|---|---|---|
| `forge-core` | `crates/core` | Pure data model, persistence, DAG algorithms, condition evaluation — near-zero *process* I/O (file persistence of its own database is in scope; spawning git, CI, or any other external command is not, with one allowlisted exception: `ssh-keygen`, for key generation and signature verification in `node.rs`/`pairing.rs` — see `db::tests::forge_core_never_spawns_a_process_outside_its_own_tests_and_the_ssh_keygen_allowlist`) |
| `forge-git` | `crates/git` | Git operations via `std::process::Command` — branch, worktree, fetch, rebase |
| `forge-ci` | `crates/ci` | CI suite, review checks — shells out to user command |
| `forge-workflow` | `crates/workflow` | Orchestration: syncs feature state from git + CI into DB |
| `forge-flow` | `../crates/flow` (shared `crates/` directory) | YAML flow definitions, the driver and its ports (control plane); branch conditions re-exported from `forge-flow-model`. Depends on no ctl crate |
| `forge-supervisor` | `crates/supervisor` | Generic subprocess supervision: spawn, backoff restart, tick timeout. No longer a `workctl` dependency as of `workctl-continuous-loop` — `workctl run` drives its own in-process loop now (see [The continuous loop: `workctl run`](#the-continuous-loop-workctl-run)) — but the crate is still a real, tested, self-contained utility, kept rather than deleted |
| `forge-agent` | `crates/agent` | Spawns headless agent CLIs (Claude Code, Codex, …) and extracts replies |
| `forgectl` | `src/lib.rs` | Forge CLI: features, groups, CI, selection, worktrees, tick |
| `workctl` | `workctl/src/main.rs` | Harness CLI: flows (skills included — see [Flow control](#flow-control)), vendors, supervisor |

The forge CLI lives in a **library** (`src/lib.rs`, exposing `run()`) with one thin binary over it: `forgectl` (`src/main.rs`). It used to ship a second, `fctl` (`src/bin/fctl.rs`), as a short alias; retired once every self-description the tool emits — the version banner, clap's usage output, every refusal — turned out to already say `forgectl`, so the alias was teaching agents a name the binary did not actually answer to.

**Dependency direction**: `core ← git`, `ci ← workflow ← forgectl`, `flow ← ci`, `ci ← workctl`. `core ← flow ← workctl`, `core ← agent ← workctl`. No circular dependencies. (`core ← supervisor` still exists — the crate itself is untouched — but nothing depends on `supervisor` any more: `workctl-continuous-loop` dropped `workctl`'s dependency on it, described above.)

Two of those arrows are newer than the rest, and both follow from `run:` being a step kind `forgectl` executes. What this replaced was a flat "`forgectl` does not depend on `forge-flow`, `workctl` does not depend on `forge-ci`" — true until a deterministic step kind existed, and false the moment one did, so what each arrow does and does not buy is written out instead:

- `flow ← ci`: `forge-ci` reads a step definition with `forge_flow::parse_flow_yaml`, because `forgectl ci-exec` is handed one step and the way to write a step down is the flow dialect this project already parses. `forgectl` therefore depends on `forge-flow` **transitively** (`cargo tree -p forgectl` shows it under `forge-ci`). It still does not depend on `forge-supervisor` and still links no `forge-agent`, no vendor and no model code, which is what the old sentence was standing in for; the boundary itself is now enforced in code rather than by a dependency list, in `forge_ci::exec::RunExecutor::supports` — `forgectl` runs `run` steps and refuses `prompt` steps.
- `ci ← workctl`: the harness executes both kinds, so it composes that same `RunExecutor` with its vendor call. `workctl` names no `forge-git` and no `forge-workflow` dependency of its own; `cargo tree -p workctl` does show `forge-git` under `forge-ci`, since spawning a command is `forge_git::run_in`, and that call is the whole of the harness's reach into it. Nothing that judges a feature comes with it: `forge-workflow` stays out, and `workctl` still shells out to `forgectl` for everything that decides whether work is done — see [Coupling, precisely](#coupling-precisely).

### Data flow between the binaries

Both binaries read and write the **same plan store** (`<code-repo-stem>.plan` by default, overridable with `--db`) via `forge_core::Database::load`/`save`. `forgectl` owns the schema; `workctl` calls `forge-core` directly rather than shelling out, and confines itself to the `vendors`, `flows`, and `flow_executions` tables — held in the store's node-local `local.json` sidecar, not committed (there is no separate `skills` table — a skill is just a flow, see [Skills are flows](#skills-are-flows)).

Concurrent writers are an ordinary, expected case, not something the two binaries avoid: `workctl loop` holds a database open for minutes while its own child `forgectl` processes commit to the same store, several worktrees' agents save in parallel, and a sync fans out across features. [Write Lock](#write-lock) above is what makes that safe — the `flock`, the per-entity `Inspection` guards, and the plan-branch compare-and-swap all exist precisely because "the two run concurrently against one store" is the normal case here, not an edge case to be refused.

```
        ┌──────────┐   plan state    ┌──────────┐
        │ forgectl │ ───────────────▶│          │
        │ (forge)  │◀─────────────── │   plan   │
        └──────────┘  features,      │  store   │
                      groups, gates  │          │
        ┌──────────┐                 │(forge-   │
        │ workctl  │ ───────────────▶│  core)   │
        │(harness) │◀─────────────── │          │
        └──────────┘  flows,         └──────────┘
             │        vendors, executions
             ▼
   spawns headless agent CLIs
   (claude / codex / opencode)
```

`forge-core` contains four modules:
- `model` — enums: `FeatureStatus`, `FeatureKind`
- `types` — structs: `Feature`, `Group` (recursive: children are `Feature`s or nested `Group`s, done-ness via a `CompletionRule`), `GroupChild`, `ParallelGroup`, flow types (`FlowStep`, `FlowBranch`, `RegisteredFlow`, `FlowVersion`, `FlowExecution`), governance types (`Budget`, `Spend`, `SpinCheckConfig`, `HaltReason`), `HumanFeedback`
- `db` — `Database` struct, CRUD methods, persistence via the plan store (`crates/core/src/plan`), sync bridge methods
- `dag` — graph algorithms: cycle detection, topological sort, ready features, merge readiness, audits
- `conditions` — deterministic condition evaluation for flow branching, and the only implementation of it in the workspace (`forge-flow` re-exports this one)

## Data Model

```
FeatureStatus
  proposed -> specced -> in-progress -> coded -> qa -> merged
                                                  \-> wontfix

FeatureKind
  feature | dev-scout | chore

Feature
  id:                    String
  problem:               String
  branch_name:           String
  status:                FeatureStatus
  acceptance_criteria:   Vec<String>
  test_plan:             Vec<String>
  agent_handoff:         String

  -- dependency graph --
  dependencies:          Vec<String>     // feature IDs this depends on; the only ordering between features
  kind:                  FeatureKind
  risk:                  u8              // 1-10
  expected_touchpoints:  Vec<String>     // files/modules expected to change
  test_surfaces:         Vec<String>     // where behavior is testable

  -- local branch state --
  branch_sha:             Option<String>   // HEAD SHA of the feature branch
  draft:                  bool             // local draft flag (default: true)
  mergeable:              bool             // from git merge-tree dry-run
   branch_behind:          bool             // feature branch is behind main
   bumped_now:             bool             // bypass group ordering for selection
   adhoc:                  bool             // created from adhoc exploration, not yet integrated

  -- claim/lease --
  claimed_by:              Option<String>   // caller currently holding this feature
  claimed_at:              Option<u64>      // unix seconds; lease expires after CLAIM_LEASE_SECS

  -- CI state --
  ci_checks_green:        bool
  ci_tests_collected:     u32
  ci_tests_executed:      u32

  -- review/gate state --
  spec_quality:           Option<String>

GroupChild
  Feature(String)                        // a feature id
  Group(String)                          // a nested group id

CompletionRule
  AllChildrenDone                        // done iff every child is done (vacuously true for zero children)
  AnyChildDone                           // done iff at least one child is done
  NOfM(u32)                              // done iff at least N children are done

Group                                    // recursive — what used to be Phase and Release
                                          // are just two conventional depths of this one type
  id:                    String
  name:                  String          // human-readable (e.g. "Identity foundation")
  goal:                  String          // what this group achieves
  children:              Vec<GroupChild>
  depends_on:            Vec<String>     // group IDs this group waits on
  completion:            CompletionRule
  scout_feature_id:      Option<String>  // optional dev-scout feature

SelectRecord
  feature_id:            String
  branch_sha:            String
  timestamp:             u64             // unix seconds

Database
  features:              HashMap<String, Feature>
  groups:                HashMap<String, Group>
  select_history:        Vec<SelectRecord>   // last N selections for spin detection
   remediation_attempts:  HashMap<String, u32>  // per-feature attempt counter
   vendors:               HashMap<String, RegisteredVendor> // headless agent CLIs
   flows:                 HashMap<String, RegisteredFlow>  // flow definitions — a skill is just a flow, see Flow control
   flow_executions:       HashMap<String, FlowExecution>   // running flow state — budget/spend/feedback live here too
   ci_command:            String              // deprecated: the pre-config-layering CI command, read-only (see Configuration)
   default_branch:        String              // deprecated: the pre-config-layering trunk, read-only (see Configuration)
```

A group orders nothing among its own features: there is no group-level serial flag. The group's parallel flag, serialization reason and parallel groups, and the feature fields that went with them, were removed at plan format 6 by owner decision (see [Per-File Format Versions](#per-file-format-versions)). A group whose features must run one at a time records that with `depends_on` edges between them.

### How the waterfall works

There is no explicit "waterfall" entity. The execution order is the **implicit result** of the dependency DAG:

1. **Inter-group ordering**: `Group.depends_on` creates a topological order among groups. Group B cannot start until Group A (which B depends on) is complete, per A's own `CompletionRule`.

2. **Intra-group ordering**: Feature `dependencies` creates a per-group DAG. Feature Y cannot start until all features it depends on are closed.

3. **Loop selection**: forgectl reports scores and lists in plan-data order; workctl builds the dev queue (owner decision, 12 November 2026, `docs/decisions.md`). `forgectl scores --json` reports, for every open feature, its dependency facts, claim, `priority_rank`, `priority_weight`, `risk`, open dependents and `downstream_value`. `workctl queue` filters to features whose dependencies are closed and that no one else holds, then orders them by bump, `priority_rank` ascending, `downstream_value` descending, and id (`workctl/src/queue.rs`). `workctl run`'s `pick_wave` and `workctl loop`'s top-up take their candidates from that queue, in queue order. forgectl's own pick commands keep their shape and list eligible work by bump, then `priority_rank`, then id: a listing of the plan's own marks, not a recommendation. forgectl stores and reports; integrators enforce: only eligibility (dependencies, group dependencies, barriers, claims, the spin guard) keeps a feature out of a wave:
   - **Primary**: The head of the order (the dev queue for workctl, the listing for forgectl's commands) among features whose dependencies are all closed and whose group is not blocked — or, when anything eligible carries `bumped_now`, that whole set, which is the one way the head of a wave holds more than one feature. Touchpoints do not enter into either case.
   - **Speculative**: Any feature eligible on the same rules as the primary, taken in the same order until the wave holds `-n` (`dag.rs`, `select_batch_with_skips`; `queue::wave` in workctl). A sibling in the primary's group is a candidate like any other: `depends_on` is the only ordering between features. A pair joined by `depends_on` never reaches a wave together, because the dependent is not eligible while its dependency is open. Touchpoint overlaps between picks, overlaps with a feature another caller has claimed, and empty declarations are reported, not refused: `dag::wave_report` gives each pick an `overlaps` list (`with`, `paths`, `claimed`) and a `touchpoints_declared` flag, and `next`, `select-batch` and `tick` print one `OVERLAP <id> <with>: <paths>` or `UNDECLARED <id>` line per finding. Whether to start an overlapping or undeclared pick is the integrator's call.

4. **Scout model**: A `dev-scout` feature creates decoupling seams (interfaces, stubs). Only features that consume those seams list the scout in their `dependencies`. Unrelated siblings in the same group are selectable immediately, in the same wave as each other.

### Expand-Migrate-Contract

Phases follow a parallel-change pattern across boundaries:

- **Expand** (additive): New columns, endpoints, modules — runs beside other work
- **Migrate** (adoption): Update consumers to use new surfaces
- **Contract** (deprecation): Remove old interfaces

Where a Migrate or Contract step must wait for another, that is a `depends_on` edge. Nothing else serialises work.

### Status lifecycle

```
proposed -> specced -> in-progress -> coded -> qa -> merged
                                           \-> wontfix
            (record from adopt-merged, removed) merged-pending-criteria -> merged
            force-close --merged | --wontfix  -> merged | wontfix (UNATTESTED)
```

`merged` and `wontfix` are terminal, reachable from any non-terminal state, and are the only statuses a command sets rather than derives — `merged` by `merge-feature`, and either one by `force-close`. `set-status` accepts no value since 12 December 2026: it is refused with exit 6 and names `force-close` and `remove-feature`. A feature is "done" when status is `merged` or `wontfix`.

#### Force-close: a close with no gated merge

`forgectl-force-close-unattested`, owner decision of 12 December 2026. `force-close <id> --merged [--commit <sha>] --reason <text>` or `force-close <id> --wontfix --reason <text>` closes a feature for plan cleanup. Exactly one kind and a reason that is not blank are required; argument parsing refuses anything else.

- **It attests nothing.** It runs no CI, reads no CI result, checks no criterion, review or compliance note, and changes no CI field. Open criteria stay open, and a `--merged` feature still reads `merged`, not `merged-pending-criteria`.
- **The one check.** `--merged` needs a commit reachable from trunk that contains the feature's local branch tip when there is one (`forge_core::force_close::check_landed`). Without `--commit` the branch tip itself must be on trunk. Otherwise exit 6, nothing written.
- **The record.** A `ForceClose` fact (kind `force-merged` or `force-wontfix`, the caller, the time, the reason) is appended to `force_closes` in the feature file. A file that carries it is written at format version 8, as the marker `8 upgrade forgectl past 0.23.0: force-closed, not damaged`, so a build that would drop the key refuses the file instead. `--merged` records the commit as `merge_commit`; `--wontfix` sets `wontfix`. The claim is released and the speculative queue entry dropped.
- **Every reader marks it.** `show-feature` prints `UNATTESTED: force-closed (<kind>) by <caller> at <time>: <reason>`. `show --completed` and `archive-status --month` mark the row `UNATTESTED`. `export` and `show --json` write `completion_outcome: force-merged | force-wontfix` in place of the status. `archive-status` counts force-closed features on their own line, never as merged.
- **Dependents.** Merged and wontfix both count as done, so a dependent becomes selectable whichever kind was used. `reopen` takes a force-wontfix feature back, stamps the fact `reopened_at` and keeps it as history, and the dependent is blocked again.
- **Who may run it.** It is in flowd's gate family: flowd's policy decides it, and its audit line names the id, the kind, the caller and the reason. A policy refusal exits 3 and changes nothing. The plan write stays in forgectl. In the monorepo an agent may run `--merged` for work already on trunk, and only the owner runs `--wontfix` (`docs/engineering-strategy.md`, "Rules that keep the loop honest").

Reaching either one moves the feature's file out of `features/` and into
`archive/<YYYY>/<MM>/features/<id>.yaml`, partitioned by the month it completed
in, in the same commit as the transition that caused it. The move is a pure
move: the same id, the same schema, and the same bytes plus the two keys that
record *that* it happened (`outcome` and `completed_at`). `reopen <id>` is the
inverse for `wontfix`, and it gives back the file it started with.

#### A merge with open criteria

`adopt-merged-respects-open-criteria`. A criterion can be one that only runs after the merge, such as three passes on `main`. Until its removal (`forgectl-adopt-merged-removed`, owner decision of 12 December 2026, shipped after 0.24.0) `adopt-merged` on a feature with any pending item in its [checklist](#checklists), the acceptance criteria included, recorded the commit and did not complete the feature. No command writes such a record now. Records written before the removal load as they did, keep their state, and complete when their last item is ticked. Acceptance criteria count as open until their items are ticked, also when the feature added a group of its own and has no `legacy-acceptance-criteria` group.

- **Open items.** Criteria are counted from checklist items, never from a group's name. A criterion with no item of its own text in `legacy-acceptance-criteria` is open, also under an empty group of that name added by hand. Ticking an item of that group adds the missing items.
- **The record.** The commit goes into the feature file as `pending_merge`, and `merge_commit` stays empty. It is in the plan file, not in `derived.json`, so losing the cache loses nothing.
- **The state.** Status is `merged-pending-criteria`. It is not done. Dependents stay blocked, its group and barriers stay incomplete, and its file stays in `features/`.
- **No selector offers it.** `next`, `show --ready`, the selection commands and `workctl queue` leave it out, because there is nothing to build. `show` lists it under `MERGED, CRITERIA OPEN` with its open items, and `show-feature` prints the recorded commit. `claim <id>` still takes it by name, and `lease-batch` neither renews nor reports that claim. `check-merge-ready` answers `merged-pending-criteria`.
- **Completion.** `complete-checklist-item` on the last open item moves the commit to `merge_commit`, sets `merged`, releases the claim, archives the file and releases the build folders. The completion date is the last tick's, not the merge commit's. `dag::recompute_status` applies the same rule on every load.
- **No other way out.** `set-criteria` with no criterion is refused on such a feature. The queue neither promotes nor reconciles it. `queue-reconcile` saves the removal of a stale entry it drops.
- **Correcting it.** `force-close <id> --wontfix --reason <text>` applies. `reopen` then gives the feature back as it was, `merged-pending-criteria` with its recorded commit, or `merged` if no item is open.
- **A feature already `merged`** stays merged, with or without open items.

#### Older builds and a waiting feature

All hosts that write one plan upgrade together. A build up to 0.23.0 cannot be taught a new message, so the format marker is one it cannot parse. While a waiting feature is in the store, such a build does the following (checked against the 0.23.0 build of 28 November 2026).

- It refuses the whole load, so every command that reads the plan fails, and it saves nothing.
- The refusal names the feature's file. It calls the file damaged, which is that build's fixed wording. The parser lines under it quote the marker, which says to upgrade and that the file is not damaged. Do not edit the file.
- Its plan merge driver cannot read the file either, so a plan merge that changes it on both sides stops with a conflict and the record is not dropped.
- A waiting feature set to `wontfix` keeps its record and the marker in the archive. Such a build loads the plan and refuses only the commands that read that record.

#### Completion facts on client surfaces

Completion time is a stored plan fact, not something a client should recover
from git. For each done feature, `export` and `show-plan --json` expose
`completed_at` (Unix seconds), `completion_outcome` (`merged` or `wontfix`),
`completion_source` (`established`, `guessed`, or `unknown`), and
`completion_resolution` (`exact` or `month`). Unfinished features omit the
four fields. The older `archived_at` field remains in exports for compatible
readers, but it describes where the record is filed; new clients should use
the completion fields for the event itself.

The value comes from the single completion-date policy in `Dates::resolve`.
That resolver first preserves a date already pinned by this process or stored
in the archive, then asks the recorded merge commit and the trunk merge
subject. When no source can establish a merged feature's time, its final plan
HEAD/clock fallback is marked `guessed`; the marker is retained with the date,
so a later reader does not promote a fallback into an established fact.

Resolution is separate from provenance. A thawed archive record supplies its
stored instant and therefore has `exact` resolution. A dormant record for
which only the `archive/YYYY/MM` slot has been read supplies only that month
and has `month` resolution; its source is `unknown` until the file reveals
whether the exact value was established or guessed. Clients must render the
month-resolution value as a month, not as an invented midnight on its first
day. `show-feature` follows the same rule when it prints a completion date.

**`wontfix` is a verdict, not a delete.** It says a decision was taken about
real work: the record stays, `archive-status` counts it, and `reopen` undoes the
decision. A record that should never have existed — a mistyped id, a throwaway
from exercising the CLI, a duplicate filed by two sessions — is not a decision,
and marking it `wontfix` makes both of those answers about work nobody planned.
`remove-feature <id>` is the verb for that one: it deletes the file in a single
commit that names it, so the plan repository's own history is the undo.

That split is what keeps a load proportional to open work. `plan::load` reads
every active file and only the *directory names* under `archive/`, putting a
stub in the map for each archived id — enough for `feature_deps_closed` and
`group_complete`, which is all the DAG ever asks of finished work, and not one
archived file opened. The commands that need the record itself — `show-feature`,
`plan-position`, `export`, `reopen` — go back for that one file by name.

Reading one back does not make it writable. A read replaces the stub with the
real record and stops there; the file stays out of the projection and out of
the save's baseline, so the save that follows leaves it byte for byte as it
found it. Only a *mutation* — `reopen`, or any `set-*` aimed at an archived id
— admits the record to the projection, which is where it is re-emitted from the
model and where the archive move becomes a rename. Without that split an `forgectl
export` would rewrite every archived file this build's emitter did not itself
produce, and relocate any whose `completed_at` disagreed with its directory.

Every non-terminal status is **derived**, not hand-advanced. `dag::recompute_status(feature, now)` re-evaluates it from the feature's own fields, first match wins:

1. `acceptance_criteria` empty and no `branch_sha` yet -> `proposed`.
2. Claimed with an unexpired lease -> `in-progress`.
3. No `branch_sha`, **or** a branch that is still `draft` (no commits of its own) -> `specced`.
4. A `branch_sha` with real commits (`!draft`), but CI/review aren't both green *and* fresh against that exact SHA -> `coded`.
5. Otherwise (commits exist, CI is green and fresh, review is acceptable and fresh) -> `qa`.

**A live claim is the only thing that says work is underway.** Rule 3 used to
read the other way — a `branch_sha` with a draft branch derived `in-progress` on
its own — and that made an abandoned branch indistinguishable from an active
one, because `draft` means `ahead == 0`: the branch has no commits. The fact
that most strongly says nobody has done anything was being read as somebody is
working, and the state had no exit, since `release-claim` deliberately leaves
status as found, `set-status` accepted only `wontfix` (and since 12 December 2026 nothing), and every `sync-*`
re-derives the same value. A feature sat `in-progress` with no worker and no
commits, offered by `select-batch` the whole time.

The cost is real and worth stating: work started without a claim now reads as
`specced` until it has a commit. That is the honest reading — the ledger does
not invent a worker it has no evidence for — and it is why claiming is the
worker's own responsibility rather than something `ensure-worktree` does for
them.

A branch that is gone and left no merge marker has its `branch_sha` cleared
rather than kept: an unmerged feature's pointer to a deleted branch is stale,
not historical, and leaving it in place meant deleting the branch was not a way
to correct a record that pointed at it. A *merged* feature keeps its SHA, which
is the record of what landed.

This deliberately does **not** go through the forward-only transition check: it's reading reality back, not an agent hand-stepping status, so it may legitimately move a feature backward too (a rebase that makes CI stale can drop a `qa` feature back to `coded`). It runs at the end of `sync-branch` (enough is known there to separate proposed/specced/in-progress) and again at the end of `sync-all`/`sync-all-features`, after CI and review have all run — only then is there enough fresh state to potentially reach `coded` or `qa`. Either call reports a `status: X -> Y` line when it actually changes something.

A group is done per its `CompletionRule` evaluated over its direct children, recursively — a `Feature` child is done via its status, a `Group` child is done via its own completion rule. This is what used to be two separate rules ("a phase is complete when all its features are done", "a release is complete when all its phases are done") — the same `AllChildrenDone` rule, now expressed once and applying at any depth.

### Claims and leases

`claimed_by`/`claimed_at` record who currently holds a feature and when they took it — what keeps two concurrent sessions (or a human and an agent) from being handed the same feature by `select-next`/`select-batch`. A claim blocks every caller except the one holding it; it stops blocking once its lease (`CLAIM_LEASE_SECS`, 4 hours — long enough for a real single-session run, short enough that a crashed or abandoned session doesn't block a feature indefinitely) has elapsed, at which point it's selectable by anyone again, including the original caller.

`select-next --claim` and `select-batch --claim` (only the primary pick, not the speculative ones — those stay open for whoever actually selects them) are how a caller actually takes a feature: on a successful selection they stamp `claimed_by`/`claimed_at` for the resolved caller (the agent id — see [Node identity](#node-identity)) and advance status to `in-progress` — but only if the feature hasn't started yet (`proposed`/`specced`); reclaiming or resuming a feature already at `coded` or further never regresses it. A plain select (no `--claim`) stays a pure read, same as before. `show-ready` filters out anything currently claimed by someone else, so a feature another caller holds doesn't look available; `status-summary`'s raw ready count does not filter by claim — it's meant to answer "how much is left", not "what can I personally start right now".

`claim <id>` and `release-claim <id> [--force]` are the same two acts without the selector attached. `claim` exists because every other way to take a feature picks the feature for you: `select-next` and `select-batch` take no id, and `tick`/`auto-loop` choose for themselves, so an operator fanning out across a wave they picked by touchpoint — the method the workflow skill prescribes, and one `select-batch` computes only for the wave it proposes itself — could reach their features only by claiming everything ahead of them in the ready order first. On 2026-08-24 three features were worked in parallel worktrees while the ledger showed all three unclaimed; the workaround was hand-writing `claimed_by`/`claimed_at` into `<store>.git/forgectl/derived.json`. `claim` stamps the same two fields `--claim` does, on the same terms (no regression past `in-progress`), and refuses — exit 6, nothing written — when someone else's lease is still live, naming the holder and the time left. Finished work is refused too: a claim on a merged feature is the state releasing-on-merge exists to prevent.

`release-claim` is the deliberate exit from a claim. Before it, the only two ways out were `merge-feature` and the lease running out, so an agent that ended a session without finishing left its feature locked to itself for four hours. It clears both fields and leaves `status` exactly as found — giving up the claim is not giving up the work, and a feature that reached `coded` still reads `coded` with nobody holding it. Releasing what nobody holds exits 0 (the caller asked for a state that already obtains); releasing a claim somebody else still holds is refused without `--force`, while an expired one needs no force, because it was blocking nobody. "Somebody else" is decided by comparing agent ids, so for a caller that named no agent it includes the `forgectl` process it was a minute ago — see [Node identity](#node-identity). Neither command is subject to the dirty-trunk refusal below: they hand out no work and create no branch or worktree.

**Claiming is the worker's job, not the forge's** (operator ruling, 2026-08-24). `ensure-worktree` stays a pure git operation and takes no claim, so "a worktree exists but nobody claimed it" is a real state — which is why `worktree-status` names each worktree's claim state beside git's own verdict on it, and why a missed claim is meant to be caught by a guard reading that, not by a command claiming as a side effect.

### Node identity

Per `docs/technical/multimaster-forge.md` §7. A node's identity is **one Ed25519 key**, generated by `forgectl node init` and living at `node.key_path` (default `~/.config/forgectl/node.key`). Implementation: `crates/core/src/node.rs`.

- **The node id is the key's SHA-256 fingerprint** — the same 32 bytes `ssh-keygen -lf` prints, spelled as 64 lowercase hex characters. Hex rather than OpenSSH's `SHA256:<base64>` because a node id is a path segment: it sits before a `/` in an agent id, and §2 puts it inside `refs/forge/<node-id>/claim/<feature-id>`, and OpenSSH's base64 alphabet contains `/`. `forgectl node show` prints both spellings so an operator can match one against the other.
- **The human label is an alias**, never the id. `node.label` in the global config; nothing compares it, nothing keys off it, and `node show` says so on the line that prints it.
- **The agent id is `<node-id>/<agent-name>`.** The name half is the `agent_name` config key — `$FORGECTL_AGENT` is its environment layer, a global `agent_name:` is this node's default — and when *neither* names anything the name half is a **per-process nonce** (`anon-` plus 16 hex characters from `/dev/urandom`). That is what closed the `unidentified` gap: two anonymous sessions used to resolve to one literal, so a claim by the first excluded nobody and the second was handed the same feature. Two processes now cannot share an agent id, so the collision is structurally impossible rather than discouraged.
- **The same key is the ssh key and the signing key.** One secret, three jobs — peer traffic (`ssh -i <key> -o IdentitiesOnly=yes`, printed by `node show`; the public line is what a peer puts in `authorized_keys`), git's native `gpg.format=ssh` signing of this node's plan and CI commits, and the namespace half of every agent id. No second identity system to keep in sync.
- **Single-player needs no key, and claims changed anyway.** Nothing in forgectl creates a key except `node init`, and nothing requires one: with no key, selection, merges and saves behave exactly as they did, commits are unsigned, and an agent id is the bare name half. Claims are the exception, and it is the bullet above seen from the other side. An unnamed caller is now a *process*: a second unnamed `forgectl` on this node is refused a claim the first still holds, and — because `release-claim` and a lease refresh compare the same agent id — an unnamed caller cannot release or refresh its own claim from a later process either, since every `forgectl` invocation is a new one. `release-claim --force` is the way out, and naming yourself with `$FORGECTL_AGENT` or a global `agent_name:` is the way to not need it. `merge-feature` releases a claim without asking whose it is (`dag::release_claim`), so a merged feature is never stuck. Running `node init` early is what makes a later `node join` a config change rather than a re-identify.

**Signing is attribution, not defense.** This is the property most easily assumed the other way round, so it is stated here, in `crates/core/src/node.rs`'s module docs, in `node::SIGNING_IS_ATTRIBUTION`, and in `forgectl node show`'s own output. A signature records *which node* produced a plan or CI commit. It does not decide whether that record is believed: per §10, a CI result from a peer is trusted exactly as much as a local one, and the only gate is **admission** — an operator pairing a node into the fleet. Nothing verifies one: `git verify-commit`, `--verify-signature`, `%G?` and `gpg.ssh.allowedSignersFile` are greppable in the workspace only where this paragraph, `node.rs`'s module docs and one plan-store test comment name them in order to say they are unused. Exactly one function reads a signature back at all — `node::signature_carries_key`, which is `cfg(test)` and answers *which key signed*, so that the plan-store test can tell this node's signature from any other node's. A signature that cannot be made therefore costs the attribution and nothing else: `record_one_commit` retries the commit unsigned and says so on stderr, rather than failing the save.

### Admission and the roster

§7's other half is implemented too: `forgectl node` ships `init`, `show`, `pair`, `join`, `list`, `remove` and `reconcile-keys`, not just the first two.

- **Pairing admits a node into the fleet.** `forgectl node pair` opens a one-time listener — loopback-only unless `--listen` opts into more, a ten-minute TTL by default, one claim and then closed — and prints a code. `forgectl node join <addr> --code <code>` presents it and, on success, both sides learn about each other from the one exchange: the pairing node commits `peers/<joiner-id>.yaml` to its own plan store and reconciles its `authorized_keys`, and the joiner does the same for the pairing node — trust is symmetric, not something a second step has to complete separately. A `cluster.secret_env`-backed **unattended door** (`node pair --allow-unattended`, `node join --unattended`) admits with a shared secret read from an environment variable instead of an interactive code, for cloud-init and fleet automation. Implementation: `crates/core/src/pairing.rs`.
- **The roster is an ordinary tracked file per node.** `peers/<node-id>.yaml` in the plan repo (`crates/core/src/roster.rs`) — committed the same way any other plan file is, so "gossip" needs no protocol of its own: it is whatever the plan store's own sync already does. `forgectl node list` prints the committed roster and classifies this project's `.forgectl.yaml` bootstrap seeds (`peers: <node-id>=<location>`, "enough to find the fleet from a fresh clone") against it — a seed naming an id the roster has never heard of is refused, the same shape as an unrecognized `known_hosts` entry. `forgectl node remove <id>` revokes by removing the roster entry and committing the removal; that fact spreads with no further human step, but turning it into a live `authorized_keys` change on every *other* node is a second, separate action each of them must still run — `forgectl node reconcile-keys` — since there is no sync daemon in this workspace yet. `git-serve` and `reconcile-keys` are `crates/core/src/access.rs`.
- **`forgectl git-serve` is the forced command an admitted peer's `authorized_keys` line names.** It restricts that ssh session to `git upload-pack`/`git receive-pack` against forge repos, and a `receive-pack` gets a `pre-receive` hook that confines writes to `refs/forge/<that peer's node id>/*`. This is namespace ownership for multi-writer-ref correctness among peers who are already trusted, per the [signing paragraph above](#node-identity) — not a suspicion check.
- **The roster is not yet wired into the peer-acknowledged claim protocol.** `forgectl node claim <task> --peer <node-id>=<path>` (`crates/core/src/claim_ack.rs`) is the multi-node counterpart to the single-store `claim`/`release-claim` documented under [Claims and leases](#claims-and-leases) above — it writes this node's own `refs/forge/<node-id>/claim/<task>`, asks every named peer, and holds only once every peer that answered has acknowledged, so the loser of a race never starts work it was refused. A claim by another node already in the claimant's own store before it writes is never displaced: the claimant yields without writing, whatever the `(since, tiebreak)` order says, because that claim may already hold and its job may already run. The `(since, tiebreak)` order decides only between claims that race. `ci-worker` stamps `since` from the clock when it claims, not when its pass started. Both close a step running twice under load (`tests-flaky-under-load-round-two`). Today it still takes peers by explicit `--peer`/`--peer-repo` rather than reading them off the roster `node list` now knows about, so admission and discovery exist without yet giving this one caller automatic peer discovery — a real gap, not a documentation one.

### Protocol version

A project's committed `.forgectl.yaml` declares `forge_protocol_version` — not a data format version like `format_version` or `SCHEMA_VERSION` above, but a version of the *conversation* between two nodes: ref layout, claim-ack semantics, outcome shape, merge rules. Two nodes on different `forgectl` builds can silently disagree about that even when every file either one writes parses fine on its own, which is what this closes. `PROTOCOL_VERSION` (currently `1`) is the newest protocol a build speaks; `MIN_COMPATIBLE_PROTOCOL_VERSION` (currently `1` as well, so the window has had only one value so far) is the oldest it will still sync with — a peer whose declared version falls anywhere in that closed range is accepted, so a release that only widens the window never needs a whole fleet upgraded in lockstep before any two nodes can talk again; one outside it, in either direction, is refused. Implementation: `crates/core/src/protocol.rs`.

`forgectl node peer-status` writes this node's resolved protocol version into its own plan store, at `refs/forge/<node-id>/protocol-version`, and prints it alongside the compatible range; `forgectl node sync-plan` is what reads that ref back out of a peer's store. It is named to match `docs/technical/multimaster-forge.md`'s own `ssh <peer> forgectl peer-status`, though nothing here dials ssh yet — the ref stands in for that channel today, announcing this node's own version into its own store rather than reaching out live, the same interim shape [`claim_ack`](#claims-and-leases)'s `--peer` takes above.

### Dependency cycles

Adding a feature dependency that would create a cycle is rejected (`has_cycle`, a DFS from the dependent feature through its transitive dependency graph). The same DFS shape exists for groups — `has_group_depends_cycle` over `Group.depends_on` edges, and `has_group_containment_cycle` over `Group` nesting itself (a group cannot contain itself, directly or transitively) — but group mutations don't preventively reject a cycle; `validate-group`/`audit-groups` is what surfaces one, matching how feature-dependency cycles are only ever caught by `validate-feature`, not blocked at `add-dependency` time. The one exception is direct self-containment (`group-add-child a a`), rejected inline since it's a free check and never legitimate.

### External dependencies

`add-dependency` takes only an id this plan holds. A feature that waits on a feature of *another* plan or repo (a backend in this plan whose UI lives in a separate web repo's plan, say) records it with `add-external-dependency <feature> --on <plan-or-repo>:<feature-id>` (`forgectl-external-plan-dependency`). The ref is stored in the feature file's `external_dependencies` list, each entry `ref` plus optional `evidence`, a key added at format version 5 and omitted when empty.

forgectl never reads the other plan. An entry stays unresolved until someone runs `resolve-external-dependency <feature> --on <ref> --evidence <text>` with the evidence that the other feature landed, such as its merge commit or tag. Empty evidence is refused, so a dependency nobody can prove met never passes silently. While any entry is unresolved:

- `dag::feature_deps_closed` is false, so `ready_features`, `ready_ordered`, `select_next`, `next` and `show --ready` leave the feature out, and it cannot start stacked.
- `view::waits_on` names each ref as `external:<ref>`, so `show` prints `waits on: external:<ref>` and `next` prints `SKIP (blocked) <id>: waits on external:<ref>`.
- `check-merge-ready` reports `external-dependency-unresolved` and prints a line naming the refs. `merge-feature` refuses with exit 6 on the same reason.

The plan merge driver unions the list by `ref`, so refs added on two branches both survive, and a ref one side resolved keeps its evidence. Out of scope: resolving a ref automatically by reading another plan, cross-plan cycle detection, and making `check-merge-ready` enforce same-plan dependencies.

### Derived group parents

There is no stored parent pointer (no `Phase.release_id` equivalent). A group's parent(s) are derived on demand by scanning `Database.groups` for any group whose `children` lists it — `Database::group_parents`. `group-add-child`/`group-remove-child` only ever touch the child list on one side, so there's no bidirectional link to keep in sync (the old `Phase.release_id`/`Release.phase_ids` pair required exactly that, in both `release-add-phase` and `release-remove-phase`).

## Persistence

- **Format**: One human-readable YAML file per feature, group and roster entry, plus `plan.yaml`, inside the plan repo — see [Plan Repo](#plan-repo) above. Not a single binary blob.
- **Store**: default `<code-repo-stem>.plan`, a sibling of the code repo; configurable via `--db <path>`. `crates/core/src/plan/paths.rs` has the exact resolution rules.
- **Write strategy**: every mutating command computes a full projection of the database, diffs it against what it loaded, and writes and commits only the files that actually changed — one plan-branch commit per save with a non-empty diff. A save whose diff is empty (most `sync-*` calls, a claim refresh that changed nothing) still persists the two node-local sidecars but makes no commit at all.
- **Atomicity**: each changed file is written to a fresh temporary, hashed and staged into git's index directly (`update-index --cacheinfo`, never `git add` against the checkout), and the whole set is published by one compare-and-swap on the plan branch tip. See [Write Lock](#write-lock) above for what guards this against another writer.
- **Read-only commands**: never touch the store.
- **Startup**: a store that does not exist yet loads as an empty `Database` and creates nothing; the first *mutating* save bootstraps the bare repo and its checkout. A missing store is not an error.

### Schema versioning

Every plan file's own `format_version` — not a whole-store version — decides how it is read; see [Per-File Format Versions](#per-file-format-versions) above for the same/older/newer dispatch table. `SCHEMA_VERSION` (`crates/core/src/db_header.rs`) is a different, narrower thing now: the version of the **export envelope**, `{"schema_version": N, "db": {...}}`, that `export` writes and `import` reads. It used to be the on-disk schema version, stamped into a positional bincode blob that could not fail cleanly on a mismatch on its own; the plan store retired that failure mode, so this integer no longer gates anything on the ordinary load path.

**`export`/`import` is still the practical way to move or restore a whole plan.** `export` writes every feature and group as JSON, including the completion facts on done ones (`completed_at`, `completion_outcome`, `completion_source`, `completion_resolution`; an older envelope with only `archived_at` is still accepted on the way in). `import <file>` (or stdin) parses that JSON into a `Database` and saves it — through the same plan-store save path any other mutation uses, not a separate bincode writer. A `schema_version` mismatch between the export and the running binary is not a hard refusal: JSON tolerates a field-removal bump on its own (extra keys are ignored) and a field-addition bump as long as the new field carries `#[serde(default)]`, so a version mismatch prints a note rather than refusing. Deserialization failure is the actual arbiter. `import --force` adopts the store's current contents as the database's baseline before overwriting, so restoring a backup taken after a feature was deleted brings that feature back rather than leaving it stranded; without `--force`, `import` refuses to clobber an existing store.

### Crash safety

| Scenario | Data loss |
|---|---|
| Clean exit | None |
| SIGINT (Ctrl+C) | None (last committed save survives; an interrupted save is refused or reconciled on the next load, never left half-written — see [Write Lock](#write-lock)) |
| SIGKILL / OOM kill | Same as above |
| Crash during write | None: a save publishes by moving the plan branch ref last, after every file is staged, so a crash before that leaves the checkout and the branch in agreement on the old state |

## Configuration

Settings are **files, not database writes** — split in two along the line between what a project is and what an operator's machine is, per `docs/technical/multimaster-forge.md` §4. The resolver is `crates/core/src/config.rs`.

| File | Scope | Committed | Holds |
|---|---|---|---|
| `.forgectl.yaml` at the code repo root | project | **yes** | `trunk`, `ci.command` / `ci.capabilities` / `ci.workflow` (the path of the gate flow file) / `ci.required_checks` / `ci.image` / `ci.env` / `ci.docker_args`, `sandbox.image`, `peers`, `arbiter`, `forge_protocol_version`, `plan_path` |
| `$XDG_CONFIG_HOME/forgectl/config.yaml` (`~/.config/...`) | operator + node | never | `node.key_path` / `node.label`, `agent_name`, `sandbox.image`, `state_dir`, `credentials.env`, `cluster.secret_env`, `logs.*`, `capability_grants` |

The project file is committed rather than local because the requirement is multi-host: a fresh clone on a new node has to find the same trunk, the same image and the same peers without being told separately. Log retention (`logs.retention_days`, `logs.grep_horizon_days`, `logs.compress_beyond_horizon`) is operator-scoped because it describes this node's disk, not the project.

**Secrets are in neither file.** Both hold *pointers* — the name of an environment variable, never its value — which is git's own `.gitmodules`-plus-credential-helper split. A `credentials.env` entry containing `=` is refused.

**Precedence**: CLI flag → environment (`FORGECTL_TRUNK`, `FORGECTL_CI_COMMAND`, `FORGECTL_DB`, `FORGECTL_AGENT`, …; an empty value counts as unset) → project file → global file → built-in default. Every resolved value carries the layer that supplied it, which is what `show-ci-command`/`show-default-branch` print on **stderr** — their stdout stays the bare value, because the plugin's hooks parse it.

**A key valid in only one layer is refused in the other**, by name and with the reason, rather than ignored: a `trunk:` in the global file is a setting that silently does nothing on a machine whose operator believes they set it. Unknown keys are refused too, at this build's format version and **at any depth** — `ci.comand` is named by its full path, because serde drops a field it has never heard of without a word and the writer re-renders the whole struct. A file declaring a *newer* `format_version` still loads (unknown keys ignored, nested ones included) but becomes unwritable, the same asymmetry the plan store applies.

**Which repo, and which store.** The project file belongs to the working tree the command is run in — `git rev-parse --show-toplevel`, so an agent in a linked worktree reads its own branch's file — with one exclusion: the plan checkout is a working tree too, and standing in `monorepo.plan` resolves to the code repo it is the ledger for, not to itself. Outside any working tree (`forgectl --db /srv/x.plan` from `~/scratch`) the store names the repo instead, by inverting the sibling rule. `plan_path` is resolved by `config::plan_store_path`, which **both** binaries call, so `forgectl` and `workctl` in one directory cannot end up editing two different ledgers.

**A repo with no `.forgectl.yaml` works with defaults** — trunk `main`, no CI command — and nothing is created until a `set-*` command writes one, so single-player needs no setup.

**Named build contexts for a `dockerfile:` CI image** (`forgectl-ci-image-named-build-contexts`). A CI image can copy an input that lives outside the feature worktree, such as a host-built artifact, without any network or credential in the build. The project names each extra context in `ci.image_contexts` (a list of names, never paths). The node grants a name by mapping it to a host directory: `build_contexts: {<name>: <dir>}` in the global config for `forgectl run-ci`, and the same `build_contexts:` map in flowd's `config.yaml` for registered projects, whose policy entry carries its own `image_contexts:` list. The build then passes `--build-context <name>=<dir>` for each name, and the Dockerfile reaches it with `COPY --from=<name> <path> <dest>`. A name the node does not grant, or a granted directory that is not an existing directory, refuses the build by name before docker runs. The image tag hashes the Dockerfile bytes plus, for each named context, its name and a SHA-256 digest of its content (sorted relative paths, kinds and bytes), so two builds with the same Dockerfile and different context content get different tags and each run uses its own image. With no named contexts the tag is the Dockerfile hash alone, so existing tags are unchanged. The main context (the worktree directory) is not digested. The flowd confined builder resolves the same names, mounts each granted directory read-only at its own path in the builder container, and passes the same `--build-context` arguments. Code: `crates/sandbox/src/build_contexts.rs`, `resolve_image_held_with`, `AttemptEngine::run_confined_builder`.

`set-ci-command` and `set-default-branch` are the writers: they read-modify-write `.forgectl.yaml` atomically (staging file, `fsync`, rename), re-render the whole struct — so comments and hand-chosen key order are **not** preserved — and clear the deprecated `ci_command`/`default_branch` copies still sitting in the plan store's `plan.yaml`. Those two keys are now the lowest layer above the built-in default: readable so pre-split stores keep answering, written by nothing.

## CLI Modes

### Single-shot mode

```sh
forgectl [--db <path>] <command> [args...]
```

Loads the DB, executes one command, saves if mutated, exits. Suitable for scripting and one-off queries.

### Interactive shell mode

```sh
forgectl [--db <path>] shell
```

Loads the DB on startup, then presents a REPL. Each line is parsed as a command. The DB is saved after every mutating command. Type `help` for available commands, `exit` or `quit` to quit. The `help` listing is derived from the same clap parser the prompt feeds every line to, so it is the command surface rather than a description of it; optional arguments collapse into `[opts]`, and `<command> --help` expands them.

Every subcommand works at the prompt, including the two the command line answers before the plan store is loaded — `import` and `shell`. Both behave slightly differently there, and say so on the line: `shell` refuses to nest a session inside a session, and `import` with no file refuses because it would otherwise read the export from stdin, which in a session is the command stream. `import <path>` runs, and reloads the session's copy of the plan so the next save cannot write the pre-import plan back over the restored one.

A command that fails at the prompt reports on its own line and the session goes on. That is a property of the dispatch rather than of each command: every arm hands back an outcome instead of exiting, so a failure costs the line and not the session — `set-ci-command` outside a git working tree used to exit 1 from inside the arm, which ended the session and dropped whatever it had not saved yet.

### Exit codes

Both binaries are driven by other programs far more often than by a human — `workctl` shells out to `forgectl` across six subprocess boundaries, the supervisor restarts a loop on what it thinks it sees, and the plugin's command files and hooks branch on what they get back. For all of them the exit status *is* the report; nobody parses prose. The table is defined once, in `forge_core::exit`, so `forgectl` and `workctl` cannot come to mean different things by a number.

| Code | Meaning |
|---|---|
| `0` | The command did what it was asked, **or** answered the question it was asked — including when the answer is "no". |
| `1` | The operation was attempted and failed unexpectedly: git refused, a subprocess died, a file would not open. Also `check-clean`/`tree-status` on a dirty trunk, and `backup` when the push did not land. |
| `2` | The tool could not start: unparseable arguments or configuration. Nothing was read and nothing was written. |
| `3` | flowd's gate policy refused a gate-family command (`merge-feature`, `force-close`, `pr merge`). See [Gate authority](#gate-authority-flowd-not-an-environment-variable). Nothing in forgectl gates plan edits. |
| `4` | The work happened in memory and the store **refused** the write. Running the same command again is the fix. |
| `5` | The work happened in memory and the write **failed**. Running it again will not help. |
| `6` | The command started, checked, and **correctly refused**. A precondition was not met and nothing was done. |
| `7` | A resident loop found that the build it is running is no longer the build installed at its own path. It stopped dispatching and exited for a supervisor to restart it on the new one. See [Restarting on a new build](#restarting-on-a-new-build). |
| `128` | The question does not apply here: no plan store, or not a git repository. |

Three lines separate the codes that are easy to confuse:

- **Refused (6) versus failed (1).** 6 says the tool is fine, the world is fine, and the answer is no: the feature is not merge-ready, the id is not in the plan, the trunk has uncommitted work. 1 says something went wrong that neither the tool nor the caller predicted. Scripts want the split because 6 is a normal branch in a workflow and 1 is an incident.
- **Refused (6) versus could-not-start (2, 3).** 2 and 3 fire before the command runs, so they say nothing about the plan. 6 is a verdict about the plan. An argument the *command* validates rather than clap — `archive-status --month bogus`, a risk outside 1-10, an unknown `--completion` — is 6 for the same reason: the process started and the store loaded, and then the command looked at what it was handed and said no.
- **Refused (6) versus a negative answer (0).** A command whose job is to *do* something exits non-zero when it did not do it — `merge-feature`, `capture`, `ensure-worktree`, `set-*`, `bump`. A command whose job is to *answer* something exits 0 when it answered, however unwelcome the answer — `check-merge-ready`, `check-group-complete`, `validate-feature`, `audit-*`, `show-*`, `list-*`. Naming an entity the plan does not contain is the one case where an inspection command still refuses, because then it did not answer: there was nothing to look at.

Two deliberate asymmetries, both long-standing:

- A push that fails **after** the work already landed locally is exit 0 for the command that landed it: `merge-feature` (the merge happened, and it has to stay happened regardless of network state) and `capture --push` (the commit is on the branch either way). It is exit 1 for `backup`, whose entire job is the push. `forgectl backup` is the retry for all three. The same holds when flowd has no push configuration or the push key is unusable: the merge lands locally and the command exits 0, because a backup failure must never interrupt work. A supervisor such as `workctl run --merge` treats the pending push as neither a refusal nor a stall.
- `check-clean` and `tree-status` predate this table and keep the numbers their callers already match on (1 for a dirty trunk, 128 for "not forge-managed"). `plugins/forgectl/scripts/trunk-clean-check.sh` matches 1 exactly and blocks the session on it. Both answer 128 for all three states in which the question does not apply — not a git repository, a linked worktree, or a HEAD that is not on the trunk — because "clean" and "never looked" are the two answers a caller must never confuse. `check-clean` used to print `<trunk> is clean.` and exit 0 for every one of them.

**A refusal is not a crash, and a supervisor must not treat it as one.** `workctl run` makes exactly this split for a feature that refuses to merge or hits a transient infra failure: a refusal that retrying identically cannot fix (a missing capability grant, a real merge conflict) is needs-operator immediately, never retried with backoff — spending the retry budget on a condition re-running cannot change would just relabel a deterministic "no" as "failed N times in a row" — while an infra hiccup (the forge binary briefly unreachable) *is* retried, capped, exactly because it might resolve on its own. See [The continuous loop: `workctl run`](#the-continuous-loop-workctl-run). The retired process-supervision design (`forge-supervisor`, spawning `forgectl auto-loop` as a child) drew the identical line at the process-exit-code level: `EXIT_REFUSED` (6) ended the supervision without spending a restart, rather than backing off five times and reporting "Forge failed 6 times in a row" for a vendor that checked a precondition and correctly said no.

**`sync-all` and `sync-all-features` report a gate that could not run**, the way their single-gate siblings (`sync-branch`, `run-ci`) always have. A gate that *ran* and said no — CI red, a branch that does not exist yet — is exit 0: that is the answer, and it is now on the feature. The difference is load-bearing rather than tidy: `workctl`'s loop shells out to `sync-all` and refuses to merge a feature whose refresh did not happen, since `check-merge-ready` would otherwise be answering from state the harness already knows is stale.

Anything a command changed is saved **before** the process reports a failure, never instead of it: an operation can both fail and leave work worth keeping, and losing that work is the worse of the two outcomes. `forgectl shell` is the exception to reporting at all — a refusal inside the session is printed on the line that caused it, and the session's own exit code answers one question only, "is anything still in memory that never reached the disk?"

## Commands

### Capabilities

**Nothing in forgectl gates plan edits.** Any process that can run forgectl can add, rewire, reopen and delete features. The plan is a git-tracked store, so every change shows in its history — but history is not a gate.

forgectl used to gate plan edits behind three capability families, `spec`, `plan` and `replan`, read from an environment variable. The owner removed them on 4 November 2026 (`docs/engineering-strategy.md`, "Capabilities", at the repository root): any caller could set the variable for itself, so the families protected nothing, and the refusal path trained agents to hunt for the value to type. `show-capabilities` and `show-plan`'s capability footer went with them. A better gate for forgectl agents is future work and needs a new owner decision; [`technical/capability-grants.md`](technical/capability-grants.md) records the options already weighed.

A stale script may still export the old variable. forgectl reads it only to say so: when it is set and not empty, forgectl prints one line to stderr saying the variable is ignored and naming the owner decision, once per process, and the command runs exactly as it would without it. Nothing parses the value, so a typo or the long-retired `gate` token no longer exits 2.

One family is left, and it is not forgectl's: `merge-feature`, `force-close` and `pr merge` are decided by flowd's policy file. `release-tag` left it on 15 December 2026, removed with the command (`forgectl-groups-are-not-releases`). `force-close` joined on 12 December 2026 (`forgectl-force-close-unattested`): flowd answers `done` and writes the audit line with the kind, the caller and the reason, and forgectl writes the plan, as for `merge-feature --no-push`. `set-ci`, `adopt-merged`, `set-default-branch` and `import` left it on 14 November 2026 (`forgectl-gate-authority-not-caller-chosen`): flowd only answered `done` and forgectl writes the plan itself. `adopt-merged` was then removed (`forgectl-adopt-merged-removed`): flowd refuses a gate request that names it as an unknown command, and wire value 7 stays reserved in `flowd.proto`. The family is advisory on a developer host, because `FLOWD_SOCKET`, `XDG_CONFIG_HOME` and `HOME` let the caller pick the daemon. `is_gate_command` (`src/fragments/capabilities.rs`) is an exhaustive match over every command, so a new command is a compile error until it is classified. No gate command is sent to flowd before the plan store is loaded: `merge-feature`, `release-tag` and `force-close` need plan data to build their request and are resolved inside their own arms. The interactive shell routes every dispatched line the same way, so entering the shell is not a way around flowd.

`FORGECTL_AGENT`, if set, names the caller in claims and refusal messages. It grants nothing — it is a label for the log, not an identity check. [Node identity](#node-identity) and [admission](#admission-and-the-roster) answer *who this is*; they grant no plan edit either.

#### Gate authority: flowd, not an environment variable

Before `flowd-gate-authority`, `gate` was a fourth token of the old capability variable, exactly like the other three — which meant any process that could set its own environment could grant itself the power to merge, push, and gate its own work. That defeated the point of every other boundary this document describes: a compromised or careless agent process is, by definition, a process that can set its own environment.

`merge-feature` and `force-close` send a `gate` request to flowd over its unix socket (`docs/technical/daemon.md` §4, §7) instead. flowd checks the request against its own `~/.config/flowd/policy.yaml` — re-read from disk on every single request, so a revoked grant takes effect on the very next call, not at the next restart — and either performs the action itself under its own identity (`merge-feature`: the real merge and push, from flowd's own private clone under `~/.local/state/flowd/repos/<project>`, gated on flowd's own run-ledger match for the head sha and workflow hash, pushed with `git push --force-with-lease` using flowd's own key) or grants the caller permission to do the local write itself while flowd handles policy and audit (`merge-feature --no-push`, which never advances shared trunk). Either path appends one line — time, caller uid and pid, command, feature id, outcome — to a flowd-owned audit log the caller's own uid cannot modify.

With no matching `~/.config/flowd/policy.yaml` entry, every gate-family command refuses with exit 3, naming the exact `policy.yaml` stanza an operator needs to add. The caller's environment does not grant it, but it does choose which daemon answers: `FLOWD_SOCKET`, `XDG_CONFIG_HOME` and `HOME` can point at a daemon the caller runs, so the gate is advisory on a developer host (CTL-N-5). An expired policy entry is named as *expired* in the refusal, not treated as absent — an operator debugging "why was this refused" sees the date. flowd not running refuses cleanly by name (the fixed `docs/technical/daemon.md` §4 message), with no fallback to any local check. A push flowd rejects because trunk moved returns an error carrying git's own message, changes nothing in the caller's repo or plan store, and names `forgectl sync-all <id>` as the retry.

`merge-feature` is the one gate command whose request needs data only the plan store has (the feature's head sha, its branch, the caller's expected trunk tip), so unlike the other four it is not checked at the same early, pre-load point — it is resolved inside `execute_command`'s own `MergeFeature` arm, once the store is loaded and the readiness/re-verify checks (unchanged by this feature) have already passed. `workctl`'s own merge path (`workctl/src/governance.rs`) reads no environment grant and threads no `granted_gate` parameter at all — it always attempts `forgectl merge-feature` and trusts flowd's answer, the same two-check contract (exit status and stdout announcement) it always has.

Operator setup, once, out of band: a `policy.yaml` stanza naming the uid(s), project, gate commands and (optionally) an expiry and feature scope — see `docs/technical/daemon.md` §5.2 for the exact shape.

#### What flowd does, and does not, protect against

flowd is the one system-level daemon in this system — a per-node process, its own uid, holding the things that must never sit inside the agent's uid (secret plaintext, the docker socket, the node's push credential) and performing the actions that need them, on behalf of `forgectl` and `workctl` (`docs/technical/daemon.md` §1). Its own boundary claims (§2), stated precisely rather than aspirationally, since `SO_PEERCRED` tells it *which uid* is asking and never *whether that uid is the operator or an agent acting as the operator*:

**Prevented** — the agent's uid cannot do these at all: read a secret's plaintext (sources live in `secrets/` beside flowd's `config.yaml`, `0600`, owned `flowd` on the system install of `docs/technical/daemon.md` §9.0); reach the docker socket on the CI/flow path (flowd is in the `docker` group, the agent's uid is removed from it — `docker inspect`'s `Config.Env`/`Mounts` leak `flowd.md` named is closed, not merely mitigated); advance shared trunk (the push credential is flowd's; `merge-feature` pushes only a sha flowd's own run ledger recorded as having passed CI); edit the gate audit log or the run ledger (both under flowd's `log_root`, owner `flowd`, append-only from flowd's side).

**Made visible and deliberate, not prevented** — the agent's uid can still do these, but only through policy the operator wrote and with a record it cannot alter: perform any gate action `~/.config/flowd/policy.yaml` allows (an agent under a policy-covered uid that decides to merge will be allowed to, and the audit line says so); write `set-ci`/`set-default-branch`/`import --force` into its own local plan store (files the agent's uid already owns — flowd's role there is policy plus audit, and their fleet-level effect is bounded by trunk staying behind the run-ledger check above).

**Not gated at all**: plan edits. forgectl gates none of them (see [Capabilities](#capabilities)) — reshaping a plan the agent can already edit by hand is not what a boundary is for; the plan store, worktrees and the code repo stay the agent's files, flowd never writes into them.

**Explicitly out of scope** (`docs/technical/daemon.md` §11), so this umbrella does not get read as protecting more than it does: any status, health, metrics or query endpoint; any cross-node behaviour (grant registry, remote grant query, revoke-everywhere, peer discovery — flowd is node-local, holding nothing another node needs); secrets for `prompt` steps, or any path by which an agent vendor's own credentials pass through flowd; TLS termination or content inspection anywhere in the egress path (the self-provisioned proxy is SNI-peek only); moving `workctl sandbox` (the agent's own container, above) behind flowd; holding the node's Ed25519 identity key or serving `git-serve`, flowd holds the *push* credential only; a schema/format-version mechanism for `secrets:` on committed YAML.

### Feature commands

| Command | Mutates | Description |
|---|---|---|
| `add-feature <id> <problem> <branch> [opts]` | yes | Create a feature (risk 1-10, validated; the problem statement may not be blank). Every feature is presumed parallel safe; record an ordering with `add-dependency`. `--parallel-safe` is a hidden stub that refuses, exit nonzero, nothing written (owner decision of 12 November 2026, [decisions.md](decisions.md)) |
| `set-status <id> <status>` | no | Removed (owner decision, 12 December 2026): refused with exit 6 for every value, naming `force-close <id> --wontfix --reason <text>` and `remove-feature <id>`. Every status is derived, see [Status lifecycle](#status-lifecycle) |
| `force-close <id> --merged [--commit <sha>] \| --wontfix --reason <text>` | yes | Close a feature without a gated merge, for plan cleanup only. Marked UNATTESTED everywhere it is read and never counted as a gated merge; gate family, decided by flowd's policy. See [Force-close](#force-close-a-close-with-no-gated-merge). `wontfix` is a verdict, not a delete — for a record that should never have existed, see `remove-feature` |
| `remove-feature <id>` | yes | Delete a feature's record outright — one commit, whose subject is the invocation, so `git -C <store> log` says what went and `git revert` puts it back. Refused while another feature depends on the id, a group lists it as a child or names it as its scout feature, or a barrier lists it as a prerequisite — the refusal names the holder. There is no `--force`, because the selectors (`feature_deps_closed`, `group_complete`) read a deleted id as work that has not finished: the dependent never becomes ready, the group never completes, and neither stall says why. `validate-feature` *does* name a dangling dependency, but only for the one record you ask it about. Works on an archived record too |
| `reopen <id>` | yes | Take a `wontfix` feature back out of the archive and into the active set, at `proposed`, or as it was if it was [waiting on open criteria](#a-merge-with-open-criteria) (`merged` is refused — merged-ness is read back from git, so it would not stick). The inverse of `force-close --wontfix`, and it keeps the force-close fact as history |
| `set-branch <id> --sha <sha>` | yes | Link a feature branch (sets `draft` to false) |
| `set-ci <id> [--green] [--collected N] [--executed N]` | yes | Update CI state (all args optional, omit keeps current). Needs `gate`: a green stamp is a claim, not a record of git/CI reality on its own |
| `add-dependency <feature> --depends-on <dep>` | yes | Declare feature dependency (rejects cycles) |
| `remove-dependency <feature> --depends-on <dep>` | yes | Remove a feature dependency |
| `add-external-dependency <feature> --on <plan-or-repo>:<feature-id>` | yes | Declare a dependency on a feature of another plan or repo. A ref with no colon or an empty part is refused. See [External dependencies](#external-dependencies) |
| `remove-external-dependency <feature> --on <ref>` | yes | Drop an external dependency |
| `resolve-external-dependency <feature> --on <ref> --evidence <text>` | yes | Mark an external dependency met, with the evidence that shows it. Empty evidence is refused |
| `set-parallel-safe`, `set-parallel-group` | no | Hidden stubs that refuse, exit nonzero, nothing written: removed by owner decision of 12 November 2026 ([decisions.md](decisions.md)). Record an ordering with `add-dependency` |
| `set-kind <id> <feature\|dev-scout\|chore>` | yes | Change feature kind |
| `set-risk <id> <1-10>` | yes | Set risk level |
| `set-handoff <id> <text>` | yes | Update agent handoff text |
| `set-problem <id> <text>` | yes | Rewrite the problem statement (rejects an empty one) |
| `set-spec-quality <id> <quality\|none>` | yes | Set spec quality rating |
| `set-touchpoints <id> <t1,t2,...>` | yes | Set expected touchpoints |
| `set-test-surfaces <id> <s1,s2,...>` | yes | Set test surfaces |
| `list-features` | no | List all features with status |
| `show-feature <id>` | no | Show full feature details, including its checklist |

### Checklists

`acceptance_criteria` is prose: a list of strings nothing can mark done. `checklist` is its structured, stateful counterpart — see `crates/core/src/types.rs`'s `ChecklistGroup`/`ChecklistItem`. A feature holds zero or more named groups; each group holds an ordered list of items; each item is `pending` or `completed`, and a completed item carries who completed it, when, and an optional evidence reference (a PR url, a test name, a log path, free text).

**Ordering.** A group is `ordered` or `unordered` at creation and never changes:

- `unordered` — any pending item may be completed independently of the others.
- `ordered` — an item may be completed only once every item *before* it in the group's own list order is already complete. `complete-checklist-item` refuses out-of-order completion and names the earliest pending item that is actually blocking it; `show-checklist`/`show-feature` name the same item as "next required".

A group's own completion is derived, never a stored flag: `is_complete` holds when the group has at least one item and every item is complete. An empty group is never "complete" — the same reasoning `Group::completion` in the plan DAG applies to a group with no children.

**Reopening.** `reopen-checklist-item` moves a completed item back to pending, clearing who completed it and when. In an `ordered` group this cascades forward: every later item that is also complete is reopened too, since it could only have been completed because the reopened one was. Evidence is left untouched either way — it is a reference to what was looked at, not a claim that lives or dies with completion.

**Migration from `acceptance_criteria`.** A feature whose `checklist` has never been touched — every plan written before this feature existed, and every feature nobody has run a checklist command against since — reads its `acceptance_criteria` as a single synthesized `unordered` group instead: one pending item per criterion, in order, with the criterion's full text preserved verbatim as the item's text, under the fixed id `legacy-acceptance-criteria`. This is computed on demand by `Feature::effective_checklist` (what `show-feature`, `show-checklist` and the dashboard export all read) and is **not** written back to the plan file merely by loading and re-saving it — an idle load-then-save of an old plan stays byte-identical, so upgrading to this feature does not rewrite every feature file that happens to have acceptance criteria. The synthesized group is materialized into the real, persisted `checklist` the first time a checklist command actually acts on it — e.g. `complete-checklist-item <id> legacy-acceptance-criteria legacy-1` — which is already a real, save-worthy mutation. No criterion text is ever lost or reworded by this migration, and no item is ever fabricated as already complete.

**The boundary with merge-readiness.** Checklist completion is a record of an agent's or operator's own account of its progress. It never makes a branch ready to merge: `check-merge-ready` does not consult it, and neither does anything `sync-*` or `dag::recompute_status` derives before a merge. The one use is after a merge: a merge recorded with items open completes when none is left (see [A merge with open criteria](#a-merge-with-open-criteria)). Merge-readiness continues to come only from real git/CI/review facts (branch linked, CI green, review passed, not behind trunk) exactly as it always has. Completing every item in every checklist group does not make a feature merge-ready, and does not change its derived `status`. (`acceptance_criteria` being *non-empty* is still one of `check-merge-ready`'s existing reasons — `acceptance-criteria-empty` — because that is a fact about whether the spec says anything at all, not about checklist completion; this feature does not touch that check.)

**CLI.** `add-checklist-group`/`add-checklist-item` reshape the spec, like `set-criteria`. `complete-checklist-item`/`reopen-checklist-item`/`set-checklist-evidence` record progress against obligations that already exist. None of them is gated — see [Capabilities](#capabilities) above. `show-checklist` is a read-only query, ungated like `show-feature`.

| Command | Mutates | Description |
|---|---|---|
| `add-checklist-group <feature-id> <group-id> --title <t> [--ordering ordered\|unordered]` | yes | Create a checklist group (default `unordered`). Refused if the group id already exists on the feature |
| `add-checklist-item <feature-id> <group-id> <item-id> <text>` | yes | Append a new, pending item to a group, at the end of its list — the position that decides completion order in an `ordered` group |
| `complete-checklist-item <feature-id> <group-id> <item-id> [--evidence <text>]` | yes | Mark an item complete, recording the caller (`$FORGECTL_AGENT` or a generated name, the same identity `claim` records) and the current time. Refused if already complete, or — in an `ordered` group — out of order, naming the item actually blocking it |
| `reopen-checklist-item <feature-id> <group-id> <item-id>` | yes | Move a completed item back to pending, clearing its actor and timestamp (cascades forward in an `ordered` group) |
| `set-checklist-evidence <feature-id> <group-id> <item-id> <evidence>` | yes | Attach or replace an item's evidence, independent of completion state |
| `show-checklist <id>` | no | List every checklist group on a feature: ordering, item state, actor, timestamp, evidence, and the next required item for an `ordered` group |

### Priority management

| Command | Mutates | Description |
|---|---|---|
| `bump <id>` | yes | Move feature to earliest group where deps are closed |
| `bump-now <id>` | yes | Mark feature for immediate parallel execution (bypasses group ordering) |
| `clear-bump-now <id>` | yes | Clear the `bumped_now` flag |

### Adhoc work

| Command | Mutates | Description |
|---|---|---|
| `adhoc-start <id> --branch <branch>` | yes | Create adhoc feature (no group, minimal metadata, for exploration) |
| `adhoc-status` | no | List all adhoc features |
| `adhoc-integrate <id> --group <group>` | yes | Assign adhoc feature to a group after exploration |

### Group commands

What used to be separate `phase-*`/`release-*` command trees is one `group-*` tree — a "phase" is just a group whose children are features, a "release" is just a group whose children are groups (see [Generic grouping](#generic-grouping)).

**Plan groups organize work only** (`forgectl-groups-are-not-releases`, owner concern of 15 December 2026). A group, whatever its shape, is not a release and names no tag. No forgectl command derives a tag name from a group, and `forgectl release-tag` is removed. Each repo names and cuts its own releases. `forgectl backup` pushes trunk and the tags reachable from trunk that match `release_tag_patterns` in `.forgectl.yaml`. No pattern set means no tag is pushed.

| Command | Mutates | Description |
|---|---|---|
| `add-group <id> --name <name> --goal <goal> [--completion all\|any] [--n-of-m N]` | yes | Create a group (`--completion` default `all`; `--n-of-m` overrides to `NOfM(N)`) |
| `group-add-feature <group> <feature>` | yes | Add feature to group |
| `group-remove-feature <group> <feature>` | yes | Remove feature from group |
| `group-add-child <parent> <child>` | yes | Nest one group inside another (rejects direct self-containment) |
| `group-remove-child <parent> <child>` | yes | Un-nest a child group |
| `set-group-depends <group> --depends-on <dep>` | yes | Declare group dependency |
| `remove-group-depends <group> --depends-on <dep>` | yes | Remove a group dependency |
| `set-group-scout-feature <group> <feature\|none>` | yes | Set scout feature for group |
| `set-group-parallel`, `set-group-serialization-reason`, `add-parallel-group`, `remove-parallel-group` | no | Hidden stubs that refuse, exit nonzero, nothing written: removed by owner decision of 12 November 2026 ([decisions.md](decisions.md)). No group-level serial flag replaces them; record an ordering with `add-dependency` |
| `list-groups` | no | List groups, status, and child counts |
| `show-group <id>` | no | Show group with children, dependency info, and derived parents |

### Query commands

| Command | Mutates | Description |
|---|---|---|
| `show [--ready [--include-claimed]] [--completed] [--claimed] [--unclaimed] [--blocked] [--group <id>] [--status <s>] [--all] [--json]` or `show --full [--json]` | no | The plan as a tree of the groups and features that are not done; filters compose by intersection; the header counts are those of the rows printed. See [The unified read commands](#the-unified-read-commands-show-and-next) |
| `show-ready` | no | Deprecated alias of `show --ready`. Prints a deprecation note on stderr |
| `show-plan [--json]` | no | Deprecated alias of `show --full [--json]`. Prints a deprecation note on stderr |
| `show-waterfall` | no | Deprecated alias of `show`. Prints a deprecation note on stderr |
| `check-merge-ready <id>` | no | Evaluate if a feature is mergeable (all gate checks) |
| `check-group-complete <id>` | no | Check if a group is done per its `CompletionRule` |
| `archive-status [--month YYYY-MM] [--json]` | no | Report what is archived per completion month, and how much is still active; `--month` lists one month by id. Counts merged, wontfix and force-closed features on separate lines (a force-close is never counted as merged), and `--month` marks a force-closed row `UNATTESTED`. Reads the archived files it counts |
| `export` | no | Dump full DB as `{"schema_version", "db"}` JSON to stdout; done features carry completion time, outcome, provenance and resolution |
| `import [file] [--force]` | yes | Restore a database from `export`'s JSON (stdin if no file given); refuses to overwrite an existing file without `--force`. Needs `gate`: `--force` replaces every feature and group the store holds, the strongest rewrite forgectl offers |
| `node init` | writes a file, not the plan | Generate this node's Ed25519 key if it has none, and print the identity; idempotent |
| `node show` | no | Print this node's id, fingerprint, label, public key, and this process's agent id |
| `shell` | n/a | Enter interactive mode |

### Worktree lifecycle

| Command | Mutates | Description |
|---|---|---|
| `ensure-worktree <id>` | yes | Create worktree + branch from main if not exists |
| `find-worktree <id>` | no | Show worktree path for a feature |
| `cleanup-worktrees` | yes | Remove worktrees for merged/wontfix features |
| `worktree-status` | no | Show dirty/detached status for all feature worktrees, each with its feature's claim state |

### Build output folders and their logs

A host build folder under `$HOME/tmp/monorepo-ci-user` is registered with `build-output register <id> <dir>` and freed by a landing (`merge-feature`, single or `--batch`), by the `complete-checklist-item` that completes a recorded pending merge, or by `build-output release`, only for a merged or wontfix feature, only when no process uses it, and never by age. A folder with no record is reported as unowned and kept. The path guards and the ledger are `crates/core/src/build_output.rs`.

A batch's folder, built for several features in one gate job, is registered with `build-output register --batch <name> --feature <id>... <dir>` (`forgectl-build-output-owns-batch-dirs`). Each member must be in the plan, and the name must not be a plan feature id. The record keeps the name in `feature` and the ids in `members`. It is freed only once every member is merged or wontfix: any active member keeps it, and so does a member missing from the plan. Its logs move to `logs/adopted/<name>/`. A ledger line with no `members` is a one-feature record, and one is written without it, so the old format reads and writes unchanged.

**A worktree owns the folder it builds in** (`build-output-owned-by-worktree`). `build-output register --worktree <path> <dir>` records the plan feature whose branch the worktree has checked out, and plan state then decides as above. When no feature has the branch, the record's `worktree` field names the worktree, and its `feature` is `worktree-<name>`, which must not be a plan feature id. The path must be the top of a checkout of this repo. A folder that has a record keeps it unchanged.

- A worktree-owned folder is freed only when the worktree's path does not exist and no `<common>/worktrees/*/gitdir` entry names it. Entries are matched by directory name, because a folder is named after its worktree wherever that lies: a live worktree of the same name in another place keeps it. Anything that cannot be read, other than by not existing, counts as live.
- A landing releases the landed features' folders, then considers every worktree-owned folder. It prints one line with a reason for each. A release problem never changes the landing's exit code.
- A ledger line with no `worktree` field reads and writes unchanged. A forgectl older than the field keeps a worktree-owned folder as "not in the plan". It also drops the field when it rewrites the ledger, and then the folder is kept until it is registered by hand again.

**In use** means that a process has a file, `cwd`, `root` or mapping under the folder, or has the folder or one below it mounted at any path. A container shows its open files under the mount point, such as `/target`, so `/proc/<pid>/mountinfo` is matched by device number and by path inside the filesystem. A folder with something mounted inside it is in use too. No docker command is called. A container that mounts only a parent of the folder is not seen.

**A folder that cannot be removed whole** loses everything that can go. The release prints the bytes freed and the paths left with their errors, keeps the record, goes on with the next folder and exits 0. The next release tries again.

**A completing feature's release keeps the logs** (`adopt-merged-keeps-build-logs`, `crates/core/src/build_logs.rs`). Right before it deletes a folder, it moves the folder's logs to `<state_dir>/<repo>/logs/adopted/<feature>/<folder name>/`, keeping each relative path. `<state_dir>` is the `state_dir` key, by default `$XDG_STATE_HOME/forgectl`.

- A log is a file directly in the folder or in its `target/` with the extension `log`, `out`, `txt`, `md`, `json`, `jsonl`, `tsv` or `xml` (hidden files excluded). It is also any file under a directory there named `logs`, `ccsd-evidence` or `nextest`. A `FORGECTL_CI_REPORT` file written at one of those places is kept like any other.
- Everything else is deleted with the folder. A log written anywhere else, inside or outside the folder, is not collected. Symlinks are never followed.
- `logs/adopted` has one size cap of 512 MiB over all features together, so each feature's directory is under it too. Over the cap, the files with the oldest modification time are deleted first. A single file larger than the cap is not kept, and the command says so.
- The command prints the path and appends a dated note naming it to the feature's handoff. The path is on this node only.
- A folder whose logs cannot be moved is not deleted. Its ledger record stays and the reason is printed. A symlink at `logs/adopted`, at the feature's directory, or below it on the way to a log's new place is such a reason. The error names the link. Each directory below `logs/adopted` is made one at a time and never through a link, so nothing is created behind one (`build-logs-kept-on-every-cleanup-path`).
- `build-output release` run by hand moves the logs the same way, prints the path and notes it on the handoff of each feature it frees. A dry run moves nothing. After a failed move run `build-output release` for the feature.
- `scripts/ci-image-hand-run.sh` copies the same files to `~/tmp/monorepo-hand-run-logs/<worktree name>/<UTC time>-<pid>/` before it removes its build folder, and prints the path. A failed copy keeps the folder. The script never prunes that directory.
- `logs.retention_days` and `ci prune` do not touch `logs/adopted`: they walk `logs/ci`.

### The unified read commands: `show` and `next`

Owner decision, 31 October 2026 (`forgectl-unified-show-and-next`): "we should just have a subcommand called show and then have various filters we can apply. The default shows a full tree view of INCOMPLETE tasks. Then we can have filters like --ready --completed etc. Plus, the next task should have an (n) variable which would pick the next N non-conflicting parallelizable tasks. The next task command should call the same internal functions as show and they should always be coherent with one another."

The reason: ten read subcommands disagreed about what was ready. `status-summary` counted with `Database::ready_features`, which ignores claims, while `show-plan` and `show-ready` used claim-aware orderings. On 31 October 2026 one plan read three ready and zero ready in the same minute, and the dashboard's "up next" was empty while three unblocked features sat claimed.

- **One definition of ready.** `forge_core::view` (`crates/core/src/view.rs`) owns it: not done, dependencies closed, group dependencies clear, barriers complete, no live claim held by another caller, not spinning (the spin guard). Every unblocked feature is in exactly one `ReadyState`: `ready`, `claimed` (unblocked, held by someone else), `spinning`, or `blocked`; or `done`; or `pending-criteria` ([a merge with open criteria](#a-merge-with-open-criteria)). `show --ready --include-claimed` is the explicit wider variant, and it is a superset by construction.
- **`show` and `next` call the same functions.** `show` calls `view::show_view`, `next` calls `view::next_n`, and both draw their ready set from `view::ready_ids`. `next` is `dag::select_batch_with_skips` with `max_speculative = N - 1`, the rule `select-batch` always used. The header counts of `show` are computed from the rows it prints (`ViewCounts::of`). The coherence tests in `crates/core/src/dag_tests/view.rs` prove, over generated plans, that `next` is a subset of `show --ready`, that counts equal rows, and that the include-claimed set is a superset.
- **Filters compose by intersection.** `--ready --unclaimed`, `--claimed --blocked`. With none set, `show` lists the incomplete work. `--completed`, `--all` or a done `--status` lift the done filter.
- **`show --full` is the whole report, and `show-plan` is exactly that.** `show --full` (no filters, `--json` allowed) prints what `show-plan` always printed: counts, `NEXT`, `READY NOW` with the wave width, the new `UNBLOCKED BUT CLAIMED` list, `STACKABLE`, the tree with group paths and archive markers, open flake audits, scheduled and tag-triggered runs and the command loop. The `RELEASE DUE` line is gone since `forgectl-no-release-due-for-groups` (owner decision, 15 December 2026). `show-plan` prints the deprecation note on stderr and then calls the same function (`full_report` in `src/cmd/plan.rs`), so the two are byte-identical (`show_plan_is_show_full_plus_the_alias_note`). The shape of the `READY NOW`, `NEXT` and tree lines is kept because tests and older scripts parse it. Their content comes from `view::ready_ids` and `view::next_n`: `NEXT` is the first row of `next -n 1` (`the_next_line_of_show_plan_is_the_first_row_of_next`). JSON features and groups are now sorted by id so two runs print the same bytes.
- **The other old read subcommands route to the shared functions.** `show-ready` and `status-summary` use `view::ready_ids`. `idle-work` uses `view::ready_ids` and the blocked list of `view::next_n`. `show-waterfall` and the tree markers use `view::unblocked`. `select-next` is the head of `ready_ordered`, which `view::ready_ids` returns. `select-batch` and `lease-batch` call `dag::select_batch_with_skips`, as `next` does. `plan-position` prints a group position, which is not a readiness claim. Each prints a one-line deprecation note on stderr, so stdout and `--json` stay machine-readable.
- **No shell-completion list exists.** `forgectl` generates no completion script and holds no list of subcommand names (`src/cmd/completion.rs` is a dispatcher for unrelated commands), so there was nothing to update.
- **Removal of the aliases is a later release.** They stay across the ctl release gap so the cheap-loop skill, the forgectl plugin and older dashboards keep working.

Final read and selection subcommand list: `show`, `next`, `show-feature`, `list-features`, `list-groups`, `show-group`, `show-barrier`, `list-barriers`, `check-merge-ready`, `check-group-complete`, `check-clean`, `tree-status`, `worktree-status`, `archive-status`. Selection that writes: `claim`, `release-claim`, `lease-batch` (unchanged), and `next --claim`. Deprecated aliases (removal pending): `show-plan`, `show-waterfall`, `show-ready`, `status-summary`, `idle-work`, `plan-position`, `select-next`, `select-batch`.

### Selection

Selection and [merge readiness](#merge-readiness-checks) are the two halves of one queue — see [The DAG is a merge queue, extended backwards](#the-dag-is-a-merge-queue-extended-backwards) for how the pieces map onto a conventional merge queue.

forgectl reports scores and lists in plan-data order; workctl builds the dev queue (owner decision, 12 November 2026, `docs/decisions.md`). forgectl stores and reports; integrators enforce. Every pick command below lists eligible work in one order: bump first, then `priority_rank` ascending, then id (`crates/core/src/rank.rs`). That order is a listing of the plan's own marks, not a recommendation, and each command's `--json` says so in an `order` field. The dev queue is `workctl queue`, built from `forgectl scores`. `depends_on` (with group dependencies and barriers, its other forms) is the only ordering between features. Touchpoints are reported on each pick — overlaps with the other picks and with features claimed by another caller, and an empty declaration — and never enforced by forgectl.

| Command | Mutates | Description |
|---|---|---|
| `scores [--json]` | no | Every open feature, sorted by id: `depends_on_open`, `external_open`, `barriers_open`, `group_gates_open`, `deps_closed`, `claimed_by`, `claim_active`, `bumped`, `priority_rank`, `priority_weight`, `risk`, `dependents_direct_open`, `dependents_transitive_open` and `downstream_value`. Plan data only; no filter, no sort beyond id; writes nothing. The numbers `workctl queue` orders by |
| `next [-n N] [--claim] [--allow-dirty] [--json]` | with `--claim` | List the next N eligible features in listing order (default 1) from the same ready set `show --ready` lists; each pick reports `overlaps` and `touchpoints_declared` (`OVERLAP` and `UNDECLARED` lines in text); `--claim` claims every pick as picked; prints why a feature was left out (claimed, spinning, beyond -n, blocked) |
| `select-next [--allow-dirty] [--claim]` | with `--claim` | Deprecated: prefer `next`. The head of the listing (bumped first, then rank, then id, deps-closed), excluding anything claimed by someone else |
| `select-batch [--max-spec N] [--allow-dirty] [--claim] [--explain] [--json]` | with `--claim` | Deprecated: prefer `next -n N`. Primary + N speculative features, the next eligible ones in listing order, with the same overlap report as `next`; `--claim` claims only the primary |
| `lease-batch [--capacity N] [--allow-dirty] [--json]` | yes, unless nothing was owned and nothing was claimed | Atomically reconcile the caller's existing claims (a feature waiting on its checklist is left alone), renew whatever leases it still owns, select a `select-batch`-equivalent wave, and claim every feature the wave returns as picked (primary and speculative alike), each assignment carrying the same `overlaps` and `touchpoints_declared` report — an integrator that holds one back releases its claim; `--json` reports assignments/merge-ready/renewed/blockers and one overall outcome (`dispatch`/`merge-ready`/`wait`/`needs-operator`), the last two carrying retry timing where a live claim explains the wait |
| `claim <id>` | yes | Claim the feature named, rather than the one the selectors would pick; refuses a live claim held by anyone else |
| `release-claim <id> [--force]` | yes | Give up a claim without merging or waiting out the lease; `--force` is needed for any live claim whose agent id is not the caller's, which for an unnamed caller includes its own |
| `plan-position <id>` | no | Deprecated: prefer `show --group`. Show where a feature sits in the execution queue |
| `status-summary` | no | Deprecated: prefer `show`; its ready count is now `show --ready`'s. Dashboard: counts by status, group completion, uncommitted trunk paths |
| `check-clean` | no | List uncommitted trunk paths and who claims them; exits non-zero when dirty |

**Scores.** `downstream_value(t) = w(t) + Σ w(d)` over every open feature `d` that reaches `t` through one or more `depends_on` edges or a barrier whose prerequisites name `t`, each `d` counted once however many paths reach it. `w(f) = priority_weight(f) + risk(f)`. `priority_weight(f) = L - i(f)`: the distinct `priority_rank` values of the open features sorted ascending, `i(f)` the 0-based index of `f`'s rank, `L` the number of distinct ranks, so the highest priority gets `L` and the lowest gets 1. Done features and external dependencies are never edges, so no value flows through them. Group dependencies gate `deps_closed` and are left out of value. Neither group ids nor `risk` order forgectl's listing any more: the legacy plan score (`group_index * 10 + risk`) lives on only as the migration preview's private copy (`crates/core/src/migrate.rs`), which previews the legacy selector by definition.

`--claim` is how a caller actually takes a feature: it stamps `claimed_by`/`claimed_at` and, if the feature hasn't started yet, advances it to `in-progress` — see [Claims and leases](#claims-and-leases). Without `--claim`, selection stays a pure read, as before.

`bump-now` jumps the queue, forgectl's listing and workctl's dev queue alike: both put bumped work first, and both still require closed dependencies and still apply spin detection. A bump reorders work; it does not make ineligible work eligible.

### Trunk hygiene

Work is supposed to reach trunk through a feature branch, never by accumulating in trunk's working tree. Two commands enforce that mechanically:

| Command | Mutates | Description |
|---|---|---|
| `capture <id> [-m msg] [--push] [--dry-run] [-- <paths>]` | yes | Commit trunk's working tree onto a new branch, register it as an adhoc feature, leave trunk clean |
| `check-clean` | no | Report uncommitted trunk paths, attributed to the features whose touchpoints cover them |

`select-next`, `select-batch`, `ensure-worktree`, `tick` and `auto-loop` refuse to hand out work while trunk is dirty, naming `capture` as the way out; `--allow-dirty` overrides. The refusal goes to **stderr** and exits 6, like every other refusal that carries a status: `workctl` builds its account of a failed forge subprocess out of stderr, and with the refusal on stdout the only thing there was the version banner — which duly became the harness's explanation of why `ensure-worktree` failed. The guard fires only in the main checkout with HEAD on the configured trunk — a dirty *feature* worktree is work in progress, not a problem.

`capture` runs `git add`, which makes it the most destructive thing forgectl does, so every refusal path returns before anything is staged or switched: clean tree, HEAD off trunk, linked worktree, in-progress merge/rebase/revert/cherry-pick, existing feature id or branch, or pathspecs matching nothing. Ignored files never reach the commit.

### Merge readiness checks

`check-merge-ready` evaluates these reason codes:

| Reason code | Meaning |
|-------------|---------|
| `already-done` | Status is `merged` or `wontfix` (short-circuits) |
| `merged-pending-criteria` | The merge is recorded and checklist items are open (short-circuits) |
| `branch-has-no-commits` | `draft == true` (branch has no commits of its own yet) |
| `acceptance-criteria-empty` | `acceptance_criteria` is empty |
| `branch-behind` | `branch_behind == true` (feature branch is behind main) |
| `checks-not-green` | `ci_checks_green == false` |
| `tests-did-not-execute` | `ci_tests_executed == 0` (skipped for `proposed` status) |
| `ci-report-missing` | `ci_tests_collected == 0` (unknown test-execution evidence), and only when `ci.require_test_evidence: true` in `.forgectl.yaml` — default `false`, so this never fires unconfigured (`ci-zero-tests-blocks-merge`). Not named on a red run, where the missing report only hides the failure |
| `ci-stale` | `ci_head_sha != branch_sha` (only once CI has run at least once), and no docs-only trunk merge carries the green |
| `docs-ci-needed` | `ci_head_sha != branch_sha`, but `sync-branch` recorded `ci_code_sha`: the head moved past a green only by clean trunk merges whose delta the `docs` profile takes (`ci-green-survives-docs-only-trunk-merge`). The code stays covered by that green, and `run-ci` runs the `docs` profile alone on the merged head |
| `no-branch` | `branch_sha` is None |
| `branch-not-mergeable` | `mergeable == false` (only when branch is linked) |
| `external-dependency-unresolved` | An entry in `external_dependencies` has no recorded evidence. The output names each unresolved ref. See [External dependencies](#external-dependencies) |

### Landing a batch

`forgectl-merge-feature-lands-batch-local`. One gate run tests one tree. A batch of finished features is composed into one tip, tested once, and lands whole or not at all. No member lands alone on the batch's evidence. `forgectl-batch-ci-through-flowd` adds the flowd half: `run-ci --batch` and the push path.

| Command | What it does |
| --- | --- |
| `batch-compose <NAME> --feature <ID>...` | Starts at the trunk tip. For each member in order it runs `git merge-tree --write-tree` and `git commit-tree` with the message `merge: <id>` (`speculative_queue::compose_chain`, shared with the queue). It points `integration/<NAME>` at the tip and stores the record. It creates no worktree. Run again, it replaces the composition and clears the evidence |
| `show-batch <NAME> [--json]` | Members (id, branch, branch sha, position, own merge commit), tip, tip tree, expected trunk, evidence, verdict (`green`, `red`, `untested`) and state (`composed`, `landed`) |
| `batch-record <NAME> --evidence <FILE>` | Reads the last `gate-packages` or `gate-lane` line of the file. A `gate-lane` line is a lane proof: `docs/technical/ci-strategy.md` at the repository root, "Landing evidence", holds its format, how the needed lane is decided from trunk, and its refusals. The record keeps its `lane` and an empty package list. For a `gate-packages` line, a `pass` counts only when its `sha` and `tree` are the tip's and its `packages` hold every package trunk's selector chooses for the diff from trunk to the tip (the check needs a checkout at the tip). A `fail`, `void` or `refused` line is stored and reads red. The record is marked `hand-run`, and a project with an executor trust policy refuses it. It sets no member's CI fields |
| `run-ci <NAME> --batch [--no-fail-fast]` | Runs the project's CI command on the tip through flowd, as `run-ci <id>` does for a branch, with the tip taken from the record (never composed again). The profile and package selection are computed for the diff from trunk to the tip, read from trunk. flowd writes the ledger line under the tip sha with trunk's workflow hash. A green run stores a `pass` marked `flowd` with the run id and the tip tree; a red run stores a `fail`, and the batch stays composed with nothing ejected. A lost run stores nothing. It sets no member's CI fields. It refuses, exit 6 and no run started, for an unknown or landed batch, `batch-tip-moved` and `run-stale` |
| `check-merge-ready <NAME> --batch` | Prints every reason below, in the words `merge-feature --batch` refuses with. Exit 0 |
| `merge-feature <NAME> --batch [--no-push]` | Lands the batch, with or without a push |
| `queue-reconcile` | Also finishes a batch whose tip is on trunk but whose save never happened |

`batch-compose` refuses, with exit 6 and nothing written: a merge conflict (it names the member and the paths), an unknown, done or draft member, a member of another live batch or of the merge queue, a member listed before an open dependency, a member whose branch moved since its last `sync-branch`, and a name that is a feature id. `queue-add` refuses a member of a live batch.

The landing refuses, with exit 6 and nothing changed, on `batch-tip-moved` (`integration/<NAME>` is not at the recorded tip), `batch-not-green`, each member's `check-merge-ready` reasons except the CI ones (`ci-interrupted`, `checks-not-green`, `docs-ci-needed`, `ci-stale`, `required-check-missing`, `tests-did-not-execute`: the batch evidence answers those), `open-criteria` for a member with an open checklist item, `batch-member-moved: <id>`, `run-stale` (trunk is not the expected trunk) and `trunk-checkout-dirty`. A green flowd run and a passing hand-run record both clear `batch-not-green`; under an executor trust policy only the flowd run does, and the receipt of that run on the tip stands in for each member's own receipt (`executor_trust::sha_blockers`): a member is not refused `executor-receipt-missing`, `executor-receipt-untrusted` or `executor-job-evidence-refused`, while the batch is refused them for its tip. An unreadable policy still refuses every member. With `--no-push` it then sends one flowd `merge-feature` gate request with `no_push`, the batch name and the member ids. flowd checks its policy for every member and writes one audit line naming the batch and each member. A refusal there exits 3. Without `--no-push` the request carries the tip sha as `head_sha`, `integration/<NAME>` as the branch, the expected trunk, trunk's workflow hash, the batch name, the member ids and `land_commit` (`docs/technical/daemon.md` §7.1). flowd requires a passing ledger run for the tip; a hand-run record does not satisfy it, and its no-passing-run refusal exits 6. flowd moves the remote trunk from the expected trunk to the tip commit and writes one audit line naming the batch and every member. A push flowd could not make leaves a pending push naming the tip, and `forgectl backup` retries it. Trunk moves once: `git update-ref refs/heads/<trunk> <tip> <expected trunk>`, after `lanes::TrunkRef::promote`. A lost race refuses `run-stale`. Every member then reads `merged` with its own `merge: <id>` commit, and its claim is released, in one save that binds every member. The record reads `landed` with a `lanes::AdmissionRecord`. Each member's worktree and branch, `integration/<NAME>`, and every build dir registered to a member or to the batch are freed.

Batch records live in the node-local `local.json`, under `batches`, merged by name. A batch write rewrites no feature file. A landed record is kept. A crash after the ref move (`FORGECTL_CRASH_AFTER_PROMOTION`) leaves trunk at the tip and every member open: `queue-reconcile` completes them. A crash before it changes nothing.

One queued feature on the push path takes the same route: `merge-feature <id>` for a feature in the speculative queue sends its `speculative_commit` as `head_sha` and the queue's `expected_trunk_parent` as the expected trunk, with `land_commit`. flowd finds the queue's ledger run under that commit and pushes that commit, and the feature leaves the queue. A feature that is not queued sends its branch sha as before. `lanes::split_failed_batch` is still not wired to a red `run-ci --batch`: the caller composes a smaller batch by hand.

## Flow control

`forge-flow` provides YAML-based control flow for a flow's steps — and a flow's steps are no longer only inference. A step has one of **two kinds**, read off which key it sets (`FlowStep` in `../crates/flow/src/types.rs`): a `prompt:` step, unchanged from before — sent to an inference agent, routed on the parsed reply — and a `run:` step, one or more shell commands, deterministic, the same step shape [CI and review](#ci-and-review) above runs through `forgectl ci-exec`/`RunExecutor`. A flow also runs in one of **two scheduling modes**: **routed**, today's model, where `goto`/`branches`/`default` pick one next step at a time off what the model just said, natural for agent flows; or **scheduled**, where steps declare `needs:` and the engine runs the resulting DAG, fanning independent steps out in parallel (and, across a fleet, via the `ci-worker` pull loop above). A flow mixing `needs:` with `goto`/`branches` is refused at registration — the two modes don't compose within one flow, though a routed flow may still call a scheduled one as a nested `@skill:` reference. Both modes are the same engine underneath: a routed flow is, formally, the scheduled flow where every step needs the one before it — `../crates/flow/src/scheduler.rs`'s own module doc makes exactly this claim, over the one `forge_core::dag::ready_among` call. That claim described a `Scheduler` that was deleted; `Database::flow_advance` now calls `ready_among` directly.

**Which binary runs which kind.** `workctl` drives the routed, prompt-carrying path end to end (`flow start`/`advance`/`auto`, below) and composes in `forge-ci`'s `RunExecutor` for any `run:` step it meets along the way, rather than reimplementing `run:` itself. `forgectl` runs the other side: `ci-exec`/`run-ci` execute a `run:` step and refuse a `prompt:` step by name — the inference-agnostic boundary this project has kept since `forge-core` was first split out survives a shared engine because it's enforced at the executor trait (`RunExecutor::supports`), not by which crate happens to link what.

A skill is just a flow, referenced by convention — see [Skills are flows](#skills-are-flows) below. There is no separate skill type, table, or command tree.

### Flow commands

| Command | Mutates | Description |
|---|---|---|
| `workctl flow register <id> --file <yaml>` | yes | Register a flow from a YAML file, as a new live version |
| `workctl flow list` | no | List all registered flows |
| `workctl flow show <id>` | no | Show a flow definition |
| `workctl flow prompt <id> [--vendor <v>]` | no | Print the current prompt for an execution; `@skill:` references are resolved (run to completion) only if `--vendor` is given |
| `workctl flow start <id> [--vendor <v>] [start flags]` | yes | Start or resume a flow execution, prints first prompt |
| `workctl flow advance <id> --response <resp> [--vendor <v>]` | yes | Feed agent response, evaluate conditions, route to next step |
| `workctl flow auto <id> --vendor <v> [start flags]` | yes | Run a flow end to end automatically — see [Running a flow autonomously](#running-a-flow-autonomously) |
| `workctl flow run <file> --once --log <path> --vendor <v>` | no | Run one flow file on the driver against an event log, with no registered flow and no plan store write — see [Running one flow file](#running-one-flow-file-flow-run---once) |
| `workctl flow feedback <execution-id> --outcome ok\|bad [--note] [--by]` | yes | Record a human verdict on whether an execution succeeded — see [Human feedback](#human-feedback) |
| `workctl flow versions <id>` | no | List a flow's versions (status, origin, note) — see [Versioning](#versioning) |
| `workctl flow approve <id> --version <n>` | yes | Promote a pending draft version to live |
| `workctl flow rollback <id> --version <n>` | yes | Reactivate a previously-live version |

**Why `flow prompt`/`start`/`advance` only resolve `@skill:` references when `--vendor` is given.** Resolving a reference now means *running* the referenced flow to completion (see [Nested flow execution](#nested-flow-execution) below), not splicing in static text — that spends real time and, potentially, real money. These manual, single-step commands leave references as literal, unresolved `@skill:<id>` tokens unless a vendor is explicitly supplied to actually run them.

"start flags" are the governance/rewrite flags shared by `flow start` and `flow auto` — `--budget-tokens`/`--budget-usd`, `--spin-check-vendor`/`--spin-check-every`, `--apply-to`/`--apply-var`/`--draft` — covered in [Governance](#governance) and [Agent-driven rewriting](#agent-driven-rewriting---apply-to).

### Running one flow file: `flow run --once`

`workctl flow run <file> --once --log <path> --vendor <id>` parses one flow file and runs it on `forge-flow`'s driver. The driver takes three ports and no `forge_core::Database`: a `PromptPort` (here the vendor CLI), a `RunPort` (here the `run:` executor) and a `LogStore` (here `forge_flow::FileLog`, the `events.jsonl` file). All transition logic is `forge-flow-model`'s `reduce`. The command registers no flow, starts no execution in the plan store and saves nothing to it. The plan store is read for the registered vendor only. `--log` is required, so the command writes no file the caller did not name.

Running the same command again with the same `--log` resumes. The driver replays the log, a finished step is not run again, and a step that was issued with no reply is issued again under the attempt key the log recorded. Exit codes: 0 when the flow ended well, 1 when its last step failed or the log could not be written, 6 when the run was refused. Refused before any step starts, by step name: a `wait:` step (a one-file run has no feature to watch), an `@skill:` reference (there is no flow registry), and a log that began from a different flow file (its execution id carries the digest of the file).

A port reply is `Finished`, `Refused`, `Failed` or `Pending`. `Refused` ends the run and is never retried. `Pending { handle }` starts outside work that has no answer yet. The driver appends `StepPending` to the log, runs whatever else is in flight, and returns `Waiting` to its host, which chooses when to call it again. The next driver replays the log and issues the step again under its original attempt key with the recorded handle, and the port adopts the work. If the process died before the `StepPending` append, the reissue carries the key and no handle, and the port finds its work by the key. A port that answers `Pending` must therefore look up work by key, start none twice and spend nothing twice. A pending step that later answers `Refused` is never retried, and one that answers `Failed` is retried under a new key. A resume whose budget is spent halts before the port is called. No workctl port answers `Pending` outside the parallel batch's collect phase, so `workctl flow run --once` and the other loops refuse a `Waiting` return by name. A `Failed` step is retried only when its strategy is `retry`, which is set from Rust and not from the flow file.

**Which ports honour the attempt key.** After a crash between a port's effect and the log append, the driver reissues the step under the same key. A port honours the key when it recognises work it already did under that key and adopts it.

| Port | Honours the key | Why |
|---|---|---|
| `FileLog` | yes | An append of a record whose `seq` is already in the file adds nothing. A different record under that `seq` is refused. |
| A port with a reply journal keyed by the attempt key | yes | It answers a seen key from the journal. The driver tests use one. |
| The vendor CLI prompt port | no | A vendor process has no idempotency key. If the command dies while the vendor runs, the step runs again. |
| The `run:` executor port, in `flow run --once` | no | The executor's exactly-once record is a sidecar of the plan store, and this command writes nothing there. If the command dies after the commands ran and before the append, they run again. |

A port that cannot honour the key must say so in its own documentation and must never claim an adoption it cannot prove. Everything the log already holds is never run again.

### Flow YAML schema

```yaml
name: feature-intake
steps:
  - id: classify
    prompt: "Classify. Reply with JSON: {\"novel\": true, \"existing_feature\": null}"
    expect: json
    branches:
      - condition: .novel == true && .existing_feature == null
        goto: deep-research
    default: quick-triage
    output: classification

  - id: deep-research
    prompt: "Research deeply."
    expect: text
    goto: create-feature

  - id: quick-triage
    prompt: "Quick triage."
    expect: text
    output: summary

  - id: cleanup
    prompt: "Tidy up."
    expect: text
    if: always()
```

`if:` on a step is a condition over the previous step's outcome. False means the
step is **recorded as `skipped` and never run** — recorded rather than omitted,
so "the guard was false" and "nothing happened" stay distinguishable
afterwards — and the execution moves to the step's `default:`, or failing that
the step written after it. It is checked at `flow register` time like a branch
condition, and for a sharper reason: an unreadable branch condition falls
through to `default:`, while an unreadable `if:` evaluates false and removes the
step from the flow.

### Step results

Each entry in an execution's `executed[]` carries the two-level result model,
which is GitHub's, deliberately — the contract is well understood and agents
already know it:

- `status` — `queued`, `in_progress`, `completed`
- `conclusion` — `success`, `failure`, `cancelled`, `skipped`, `timed_out`,
  `halted`

`halted` carries the existing `HaltReason`, so budget exhaustion and
judged-stalled stay distinguishable. Each entry also records `started_at`,
`finished_at` and the `node` that ran it; a step's start is the finish of the
step before it, and the first step of an execution has none, because nothing
observed it. `Database::flow_advance_on` is the surface that records the clock
and the node — `flow_advance` is it with neither, for callers that have neither
to give.

This record is what generalises `ci_checks_green`: `check-merge-ready` can ask
whether every *required* step at this SHA concluded `success`, where a missing
result and a result against another commit both count as not successful. Today a
feature carries exactly one implicit check and the gate reads it from
`ci_checks_green`/`ci_head_sha`; the general predicate lives beside it in
`forge_core::required_steps_not_successful`, with a test that it returns the same
verdicts on the same inputs.

### Condition language

Evaluated on the previous step's **outcome**, not on its raw reply. A prompt
step's outcome is the parsed JSON reply when `expect: json` — which is why every
`.field` condition means exactly what it always did — and `{"text": "…"}` when
`expect: text`, which is what makes a text step routable by anything other than
`default:`. Every step kind produces an outcome, so the same conditions route a
`run` step or a nested flow when those arrive.
- `.field == value` — equality (`true`, `false`, `null`, string, number)
- `.field != value` — inequality
- `!cond` — negation, where `cond` is itself a comparison or a `(group)`
- `cond1 && cond2` — both true
- `cond1 || cond2` — either true
- `(cond)` — grouping
- `success()`, `failure()`, `always()` — the upstream outcome's **conclusion**,
  rather than any field of its value. `always()` is the cleanup idiom and
  `failure()` the triage one. They are terms like a comparison, so
  `failure() && .retryable == true` and `!success()` mean what they look like.
- `default:` — fallback when no branch matches

**Precedence is the ordinary one**: `||` binds loosest, then `&&`, then a
leading `!`, and a comparison binds tightest. So `.a == 1 && .b == 2 || .c == 3`
means `(.a && .b) || .c`, and parentheses are how you say the other thing.

`!` negates the whole comparison to its right — `!.ok == true` is
`!(.ok == true)`, not C's `(!.ok) == true`, which is not expressible here
because the left side of `==` is a path into the response rather than a boolean.

A comparison's expected value is bare, unquoted text, so it may contain spaces
and `=` (`.status == in progress`, `.expr == a=b`) but **not** `&&`, `||` or a
leading `!` — those are operators wherever they appear outside parentheses.

**There is no truthiness.** A bare path is not a condition: `.ok` does not mean
"`.ok` is present and truthy", because that would mean this language deciding
what `0`, `""` and `[]` are worth in somebody else's JSON. Write `.ok == true`.
Negation follows from that: `! .field` is not a condition either, since there is
no bare path for it to negate — write `!(.field == true)` or `.field != true`.

`flow register` refuses a bare path and a `!` on one, with the reason, along
with a condition whose parentheses do not balance and one whose grouping puts a
parenthesis on the left of a comparison (`(.a == 1) == 2`). Each of those is a
condition no reader can assign a meaning to, and the refusal happens at
registration because that is the last moment a human is still watching. A flow
registered before the check takes its `default:`, and note that one unreadable
operand is enough: an unreadable fragment poisons the whole condition rather than
counting as locally false, so `.a == 1 || .ok` matches nothing even when `.a`
is `1`. Half-working is how a mistyped branch sits in a flow for months
looking correct.

### Skills are flows

A skill used to be a separate type: an inert prompt fragment, stored in its own DB table, spliced verbatim into a flow step's prompt wherever `@skill:<id>` appeared. That distinction is gone. **A skill is just a flow, referenced by convention** — any registered flow can be pointed at with `@skill:<id>` from another flow's step. There is no separate `RegisteredSkill` type, no `skills` table, and no `workctl skill` command tree; `workctl flow register`/`list`/`show` is the only registration surface.

The consequence that makes this more than a rename: referencing a flow now means *running* it, and running means spawning a vendor (I/O). `forge-core` is deliberately zero-I/O (see [Data flow between the binaries](#data-flow-between-the-binaries)), so this can't be the pure DB-layer string substitution the old skill injection was — it's a real recursive execution engine, living in `workctl` (`flow_engine.rs`), not `forge-core`. See [Nested flow execution](#nested-flow-execution) below.

A `RegisteredFlow` gained `description`/`tags` (migrated from the old skill type, for discoverability) and an optional `vendor` field — a flow can name its own default vendor for when it's nest-run as a reference, overriding whatever vendor the referencing execution is using. Left unset, it inherits the caller's vendor.

### Nested flow execution

When a step's prompt contains `@skill:<id>`, `workctl` starts a fresh execution of flow `<id>`, drives it to completion (its own steps, its own branching, its own vendor calls), and splices its final output into the parent prompt at that position — the last executed step's `output` variable if it named one, otherwise its raw response. This is recursive: the nested flow's own steps go through the same resolution, so `A` referencing `B` referencing `A` is not a special case, just execution.

**Self-reference and cycles are allowed on purpose.** There is no cycle detection and no depth limit as a product feature — an intentionally repeating flow (a loop that runs until some condition inside it says stop) is a supported shape, not a bug to guard against. What actually bounds such a flow is a budget, not structure — see [Governance](#governance) below.

One narrow exception exists for stack safety, not as a cycle limit: resolving `@skill:` references happens on the Rust call stack, and a flow whose entire prompt is just a reference to itself can recurse without ever completing a vendor call — meaning no spend ever accumulates for the budget check to catch, before the process stack-overflows. A hard-coded depth valve (`MAX_RESOLVE_DEPTH = 200` in `flow_engine.rs`), far above any legitimate nesting, catches only this specific degenerate case. A flow that loops via its own branches within one execution — the realistic "loop that doesn't end" — is untouched by this and governed entirely by budget.

A nested execution that ends **halted** (budget exhausted or judged stalled — see [Governance](#governance)) is not treated as a successful reference: its half-finished output is never spliced into the parent prompt. The whole containing run aborts instead, the same way a vendor error already aborts `flow auto` today.

### Governance

Two independent mechanisms bound a flow execution and everything it nest-runs — one hard, one soft.

**Budget — the hard backstop.** Set once, on `flow start`/`flow auto`, with `--budget-tokens <n>` and/or `--budget-usd <f>`. Persisted on the *root* execution; every nested execution it triggers via `@skill:` shares that same wallet rather than getting its own, so a deeply nested loop can't dodge its parent's ceiling. Checked before every vendor call (`Database::flow_check_budget`); once exceeded, the execution halts with `BudgetExhausted` rather than making another call. Spend accumulates (`flow_record_spend`) after any vendor call that reports usage, via a vendor's optional `usage_tokens_field`/`usage_cost_field` (extracted from JSON output the same way `error_field` already is — see [Agent vendors](#agent-vendors)), set with `--usage-tokens-field`/`--usage-cost-field` on `vendor register`. The `claude` preset sets `usage_cost_field` to `total_cost_usd` automatically, since that CLI's `-p --output-format json` envelope exposes it at the top level; `codex`/`opencode` don't report a top-level cost or token count today, so budgets against those vendors need a manually registered field or stay enforced on wall-clock/step limits alone.

**Spin-check — a soft, model-judged signal.** Set with `--spin-check-vendor <id>` (and optionally `--spin-check-every <n>`, default 5). Every `n` steps, the named vendor is asked to judge a transcript of the execution's last few steps — *"is this making progress, or stuck/repeating without progress?"* — and the execution halts with `JudgedStalled` if the answer is no. This deliberately reuses the ordinary vendor mechanism rather than being bespoke ML plumbing: the judge can be an LLM, a cheap classifier, or any other registered vendor — swapping one in is a registration, not a code change. A broken or unreachable judge logs a warning and the run continues; a spin-check must not be able to kill otherwise-healthy work. Unlike budget, spin-check is per-execution, not root-scoped: a nested loop that's genuinely stuck is a fact about that loop, judged on its own transcript, whether or not the outer flow is fine.

### Human feedback

`workctl flow feedback <execution-id> --outcome ok|bad [--note "..."] [--by "..."]` records a human's verdict on whether that execution succeeded — one current verdict per execution (recording again overwrites it; it's not an append-only log), and not gated on the execution having finished, since a human watching the real world can flag a stalled or still-running execution too. `workctl flow feedback` is deliberately out-of-band from `flow auto`/`work`/`loop`, which stay fully unattended — a human reviews at their own pace, separately, rather than the loop pausing for one.

`flow_feedback_for(flow_id)` — used when assembling a rewrite prompt, see below — returns every execution of that flow with recorded feedback, oldest first.

### Versioning

A `RegisteredFlow` keeps its full edit history as `versions: Vec<FlowVersion>`, each tagged `Live`, `Pending`, or `Superseded`. Exactly one version is `Live` at a time; that's the only one `flow_start`/`flow_current_prompt`/`flow_advance` and nested `@skill:` resolution ever see. A `Pending` version — a draft, not yet approved — never touches the flow's live content; this is what makes "a draft can never be served" true by construction rather than by an added check.

`flow approve`/`flow rollback` (table above) both flip status on the existing version entry in place — they don't create a new version number or duplicate content. `approve` requires the target be `Pending`; `rollback` requires `Live` or `Superseded` (rejecting `Pending`, pointing at `approve` instead) and treats "already live" as a harmless no-op.

Every version records its `origin`: `Human` (registered/edited directly) or `Rewrite { vendor_id }` (proposed by an agent — see below).

### Agent-driven rewriting: `--apply-to`

There is no separate "rewrite" command. `--apply-to <flow-id>` (plus `--apply-var <name>`, default `revised_yaml`, and `--draft`) on `flow start`/`flow auto` is what turns "run a flow" into "run a flow as a proposed rewrite of another flow" — the entire feature is those three flags plus the versioning and feedback machinery above, not bespoke code.

When such a run finishes cleanly (not halted), `workctl` reads the named output variable, validates it with `forge_flow::parse_flow_yaml` (in `workctl`, not `forge-core` — see [Dependencies](#dependencies) below), and on success calls `flow_apply_version` on the target: `Live` by default, `Pending` if `--draft` was passed. A parse failure aborts with nothing written, the same contract `flow register` already has.

Whenever `--apply-to` is set, `{{target.id}}`, `{{target.raw_yaml}}`, and `{{target.feedback}}` (a rendered bullet list of that flow's recorded feedback, or `(none)`) are available in every prompt this execution builds — the rewrite-only counterpart of `{{feature.*}}` in `workctl work` (see below). An unbound `{{target.*}}` reference is a hard error before the agent is spawned, the same rule feature placeholders already follow.

`flows/meta-improve.yaml` is a shipped reference flow — a minimal, single-step illustration of the pattern (the same "reference, not the thing you run as-is" status as `docker/agent.Dockerfile`):

```
workctl flow register meta-improve --file flows/meta-improve.yaml
workctl flow auto meta-improve --vendor claude --apply-to my-flow --apply-var revised_yaml [--draft]
```

### Architecture

```
YAML file → parse_flow_yaml → Flow { steps[] }
                    ↓
        flow_start / flow_current_prompt
                    ↓
   flow_engine::resolve_flow_references (nested @skill: runs)
                    ↓
              build_prompt() → agent
                    ↓
              flow_advance(response) → evaluate conditions → route
```

`workctl` is the control plane — it evaluates conditions and routes between steps. The inference agent is the data plane — it just replies to each prompt.

Every workctl command that advances a flow calls the `forge-flow` driver (`../crates/flow/src/driver.rs`, in the shared `crates/` directory), the one loop that performs a step through a port and records what came back. That covers `workctl flow auto`, `work`, `loop`, `loop --parallel` and `run`, and the executions a prompt nests with `@skill:`. `workctl/src/drive.rs` is the host: it supplies the three ports and calls the driver, and it holds no transition logic.

- `AgentPort` is the `PromptPort`. It walks the vendor policy, binds `{{feature.*}}`, `{{target.*}}` and `{{steps.<id>.output}}` (outputs last), adds the carry-forward, re-asks for a missing json verdict, redacts secrets, stores the reply, and imports a sandbox's work.
- `ToolPort` is the `RunPort`. It runs a `run:` or `wait:` step through `tool_step`.
- `RowLog` is the `LogStore`. An execution's record in workctl is its `flow_executions` row, written after every recorded step. The driver is seeded from the row (see "Executions recorded before the driver" in `workctl/src/drive.rs` and decision 6 in `technical/store-formats.md`), so an execution that was in flight when this build started finishes on the driver exactly once.

Because the budget check, the spend record and the spin check are the driver's, a budget on a `work`, `loop` or `run` execution halts it with `BudgetExhausted` before the next paid step, and a spin check can halt it as `JudgedStalled`. A halted feature is a failed round and is not synced. The parallel batch keeps its own duties around the driver: the claim renewal per round, the checkpoint after each save, the step limit per item, and the model calls of one round running at the same time. Each item's driver performs its `run:` steps, stops at the next model call, and finishes the reply once the threads return.

These are the workctl source files, tests excluded, that call `flow_advance(` outside a comment:

<!-- flow-advancing-files:begin -->
- `workctl/src/harness.rs`: the `workctl flow advance` subcommand, which advances one step by hand and holds no loop.
<!-- flow-advancing-files:end -->

The transition owner is `forge_flow_model::reduce::reduce`, one pure function from a flow, a state and an event to a new state and the commands to perform. It holds the routing, the strategies (`once`, `retry`, `fan-out`, `wait-until`), the budget check and the rule that a `Refused` step is never reissued. `Database::flow_advance_on` calls it and stores the `FlowState` it projects, so no host carries transition logic of its own. An execution's record in `forge-flow`'s own file log is an event log whose state is a fold through `reduce` (`forge_flow_model::event_log`, format in `technical/store-formats.md`). `Spend` and `Budget` are defined in `forge-flow-model` and re-exported by `forge-core`.

**CI runs on the same engine, with the `fan-out` strategy (design step 13).** `forge-ci` has no loop of its own that decides which job or step runs next. A job workflow (`mode: scheduled`) goes through `forge_flow::run_jobs`. The scheduler (`forge_flow_model::job_sched`) decides what is ready and what blocks, `forge_flow_model::fan_out::job_flow` turns each admitted job attempt into a routed flow of run steps (an entry step that takes the slot, makes the workspace and verifies the inputs, the job's own steps, and a collect step when the job declares outputs), and the driver performs each step as a `run` command and appends its event to `events.jsonl` in the job run directory. One run is one log, in sections, one section per job attempt. `forge_flow_model::fan_out::replay` folds the sections through `reduce` and gives the scheduler back, so the job states and attempt numbers are never a second record. `forge_ci::fan_out_host` supplies the ports: `CiJobHost` (slots, workspaces, artifact copy and digest checks) and a `StepRunPort` over `RunExecutor`. After a restart a finished job is not run again and a job that was in flight reruns as its next attempt in a fresh workspace, which is CI's requeue rule and not the replay rule of a single flow (open question 4 of the design). The older `job-state.json` is not read: a run directory with it and no `events.jsonl` starts over and the old file is removed. `forgectl run-ci` on a node with no v2 listener issues its CI commands as the run steps of one chain on the same driver (`forge_workflow`'s `command_walk`), and a `ci.workflow` step list runs the same way (`forge_flow::run_commands`). `crates/ci/tests/ci_one_engine.rs` holds the log fold check and a source scan that refuses a `job_driver` module, a `ci_exec_workflow` function, or a call of the scheduler's `admit` or `report` from `forge-ci` or `forge-workflow`.

`tests/control_flow_docs_match_code.rs` refuses this list when it drifts from the source. `crates/core/src/flow_run.rs` (it left `forge-flow` so that crate names no `forge-core`) still declares `run_to_completion` and `StepRunner`, and `FlowRunError`, which workctl uses as its `RunError`. No workctl command calls `run_to_completion` any more. The standalone second driver, the scheduled-flow wave runner, and the sequential job runner were removed, and `tests/flow_engine_names.rs` refuses their return.

## Dependencies

### Workspace crates

One row per ctl package in the root `Cargo.toml` workspace members list, and one row for each of the two shared crates `forge-flow-model` and `forge-flow`, which live in the repository's `crates/` directory and which ctl links. The second column lists only the package's `[dependencies]` path edges to other workspace packages. Dev-dependencies, build-dependencies and third-party crates are left out. `tests/control_flow_docs_match_code.rs` refuses this table when it drifts from the manifests.

| Crate | Internal deps |
|---|---|
| `forge-uds` | none |
| `forge-flowd-protocol` | none |
| `forge-flow-model` | none |
| `forge-core` | `forge-uds`, `forge-flowd-protocol`, `forge-flow-model` |
| `forge-git` | none |
| `forge-sandbox` | `forge-core`, `forge-uds` |
| `forge-flow` | `forge-flow-model` |
| `forge-agent` | `forge-uds`, `forge-core`, `forge-sandbox` |
| `forge-oci` | none |
| `forge-rustc-cache` | none |
| `forge-rust-hygiene` | none |
| `forge-test-skip` | none |
| `forge-eval` | none |
| `ctl-compat` | none |
| `contextctl` | none |
| `contextctl-governance` | `contextctl` |
| `contextctl-retention` | `contextctl` |
| `flowd-authority` | `forge-flowd-protocol`, `forge-flow-model` |
| `flowd-watchdog` | `forge-uds` |
| `forge-flowd-proto-grpc` | `forge-flowd-protocol`, `flowd-authority` |
| `forge-flowd-client` | `forge-uds`, `forge-flowd-protocol`, `forge-flowd-proto-grpc` |
| `forge-flowd` | `forge-uds`, `forge-oci`, `forge-core`, `forge-sandbox`, `forge-git`, `forge-flowd-protocol`, `forge-flow`, `forge-flow-model`, `flowd-authority`, `contextctl`, `flowd-watchdog`, `forge-flowd-proto-grpc` |
| `forge-ci` | `forge-uds`, `forge-core`, `forge-flow`, `forge-git`, `forge-rustc-cache`, `forge-sandbox`, `forge-flowd-protocol`, `forge-flowd-client` |
| `forge-workflow` | `forge-core`, `forge-git`, `forge-ci`, `forge-flow`, `forge-sandbox`, `forge-flowd-protocol` |
| `forgectl` | `forge-uds`, `forge-core`, `forge-git`, `forge-ci`, `forge-sandbox`, `forge-rustc-cache`, `forge-workflow`, `forge-flow`, `forge-flowd-protocol`, `forge-flowd-client`, `ctl-compat` |
| `forge-hosted-plan` | `forgectl`, `forge-core`, `forge-git`, `forge-ci`, `forge-workflow`, `forge-flowd-client`, `forge-flowd-protocol` |
| `workctl` | `forge-uds`, `forge-core`, `forge-flow`, `forge-ci`, `forge-agent`, `contextctl`, `forge-eval`, `forge-sandbox` |

### External crates

| Crate | Used by | Purpose |
|---|---|---|
| clap (4) | `forgectl`, `workctl` | CLI argument parsing, derive-based |
| serde (1) | `forge-core`, `forge-flow`, `forge-ci` | Serialization framework |
| serde_json (1) | `forge-git`, `forge-ci`, `forge-core`, `forge-agent`, `workctl` | JSON parsing (workctl: parsing a spin-check judge's verdict; `forge-core`: the plan store's node-local sidecars, `derived.json`/`local.json`) |
| serde-saphyr (1) | `forge-core`, `forge-flow` | YAML parsing — for `forge-core` this is the plan store's own file format (see [Plan Repo](#plan-repo)); `serde_yaml` was retired workspace-wide after upstream archived it in 2024 |
| shlex (1) | `forgectl` | Shell-style quoting for interactive input |

No third-party C libraries: every crate above is pure Rust, so the binaries link nothing beyond the platform's own — `ldd target/release/forgectl` prints `libc`, `libgcc_s` and the loader, and that is the whole list. They are not static builds and do not claim to be. What they do depend on at run time is programs on `PATH` — `git` throughout, `docker` and (inside the container it starts) `sh -c` for the CI command, and `ssh-keygen` for `forgectl node init` (and for `node show` on a key whose `.pub` is missing). A host with no `docker` on `PATH` is refused by name rather than falling back to running the CI command directly (`ci-runs-unconfined`; `forge_sandbox::refuse_without_docker`). Reading a node key needs no subprocess: `crates/core/src/node.rs` computes the fingerprint itself, which is why it carries its own SHA-256 and base64.

## CI and review

CI is not hardcoded to any language, framework, or tool. The unit of CI work is a **run step** — a step definition in the same flow-YAML dialect [Flow control](#flow-control) below uses, with `run:` as one or more shell commands. A project's single configured `ci.command` is not a separate mechanism; it desugars into exactly this shape, a one-step flow whose one step is that string (`ci_command_flow`/`ci_command_step`, `crates/ci/src/exec.rs`) — so everything below applies to it too, not just to a project that has written its own multi-step workflow.

### How it works

1. User sets the CI command: `forgectl set-ci-command "cargo test"`. That writes `ci.command` into the committed `.forgectl.yaml` at the code repo root — not into the plan store — so a second host cloning the repo runs the same CI without being told (see [Configuration](#configuration)). The edit is left uncommitted for review, like any other change to the working tree.
2. User names an image the command runs in — `ci.image` in the same file (a local image, a remote reference, or `dockerfile:<path>` naming a Dockerfile the harness builds), or nothing at all, in which case `sandbox.image` (the agent's) is used (see [Sandboxing](#sandboxing) and "Why Docker only" below). With neither set, `run-ci`/`ci-exec` refuse by name rather than falling back to the host.
3. `run-ci <feature>` checks out the feature branch, confines the step's commands inside a container built from the resolved image — mounting *only* the worktree, forwarding *no* ambient environment variable that `ci.env` does not name — records the conclusion, switches back to main. This is the push path: one node, run in place, against one feature's branch. Grant resolution for that container happens over flowd's socket (`crates/core/src/bound.rs`); if flowd is not already reachable there, the client auto-spawns it from whatever `flowd` binary resolves (`$FLOWD_BIN` → `<repo-root>/target/release/flowd` → `flowd` on `PATH`) before the request, waits briefly, and only falls through to the fixed "flowd is not running" refusal if that spawn attempt still leaves nothing listening — see [`technical/lazy-spawn.md`](technical/lazy-spawn.md) for the full lifecycle (this is what lets a rebuilt `flowd` take effect on the next confined run with no manual restart, and what lets a host run flowd without a standing systemd service at all).
4. The step's commands can be anything a plain `sh -c` inside that image can run: `cargo test`, `make ci`, a project's own test runner. They cannot reach a binary, a file, or an environment variable the image and the mount do not already provide, and they cannot start containers of their own unless the step explicitly opted into `nested_containers` (see "Nested containers" below).

`.forgectl.yaml`'s `ci.workflow` is the repository path of the gate flow file (`flowd-gate-steps-from-pinned-flow-file`), such as `ci.workflow: .forgectl/gate.yaml`. The file's `run:` steps are the gate's only step list. A node with a flowd v2 listener lets flowd read the file from the trunk object and check its sha256 against the digest an operator pinned in flowd's `policy.yaml`; a changed file takes effect only when the operator pins the new digest (`flowd-transports.md` 7.1). A node with no v2 listener runs the same steps from the commit under test (`forge_flow::gate`, the parser flowd uses), so both paths give the same ordered ids and commands. An inline list of steps under `ci.workflow` is refused, and so is a project that sets both `ci.command` and `ci.workflow`. `ci.command` stays for a node with no v2 listener. `run-ci` with a v2 listener refuses a project that sets only `ci.command`, naming `ci.workflow`.

### Running one step anywhere: `ci-exec`

`forgectl ci-exec --sha <sha> --step <step.yaml|-> --image <image>` is the stateless executor underneath `run-ci`: given a commit, a step definition, and an image, it makes a throwaway worktree, runs the step confined the same way, and reports the conclusion — reading no plan and accepting no `--db` (refused if passed), so it can be dispatched anywhere a shell can reach, including over ssh: `ssh builder 'cd /srv/ctl && forgectl ci-exec --sha <sha> --step -' < step.yaml`. `run-ci` and `ci-exec` share the one `RunExecutor` (`crates/ci/src/exec.rs`) that knows how to run a `run` step and refuses a `prompt` step by name — the same executor/step-kind split described under [Flow control](#flow-control) below.

### Pulling work across a fleet: `ci-enqueue` and `ci-worker`

Beyond running one step on one node, a step can be **queued** for any capable node to claim, rather than dispatched to a specific one — the pull side of `docs/technical/multimaster-forge.md` §6:

- `forgectl ci-enqueue --sha <sha> --step <step.yaml> --image <image> [--workflow <name>] [--peer-repo <node-id>=<path>]...` publishes a job. Every named peer's *code* repository is pushed the commit first, and only once every push has succeeded is the queue entry written (`forge_core::ci_queue::enqueue`) — reversing that order is exactly the "job visible but its tree unreachable" race this ordering exists to prevent.
- `forgectl ci-worker [--peer <node-id>=<path-to-its-plan-store>]... [--slots N]` is one pass of the pull loop: it folds candidate jobs from this node's own store and every named peer's, keeps the ones whose `runs-on` labels this node satisfies and for which it has a free slot, races for the earliest unclaimed one via the same peer-acknowledged claim protocol `forgectl node claim` uses (the job id standing in for the task), and on winning runs it through the identical `ci_exec` internals `ci-exec` itself calls. An operator keeps capacity fed with a loop around it (`while true; do forgectl ci-worker …; done`) — the command itself is one pass, the same short-lived shape every other forgectl command has.

### Importing a GitHub Actions workflow

`forgectl ci lint <file>` reads an existing `.github/workflows/*.yml` and reports, per construct, whether it maps onto a `run:` step or not — a third-party `uses:` gets checked against a small shim table (`actions/checkout` and `actions/cache`/`Swatinem/rust-cache` are no-ops here, `setup-*`/`dtolnay/rust-toolchain` are checked against what the image already provides, `rustsec/audit-check` maps to `cargo audit`; anything else is reported unsupported, never silently dropped — `forge_flow::parse::action_shim`). `forgectl ci import <file>` emits the equivalent flow YAML, or the same list of reasons it could not. Coverage is partial and honestly reported as such: `strategy`/`matrix` (no expansion yet), per-step `timeout-minutes`, `services`, job-level `needs`, an array `runs-on`, and top-level `env`/`permissions` are all still flagged unsupported by the importer today, even though a `run:` step written directly (not imported) already has its own `timeout-minutes`/`env`/`container`/`working-directory` fields — the gap is in what the importer maps, not in what a hand-written step can express.

### Results keyed by configuration

A step's result is not read off `ci_command`/`ci_head_sha` alone once more than one workflow exists. Every result is stored as a plan-repo YAML file, keyed by `ResultKey { sha, workflow, workflow_hash, image }` (`crates/core/src/plan/results.rs`), at `ci/<sha>/<workflow>-<hash of (workflow_hash, image)>/<step>.yaml`, written and committed through the same compare-and-swap every other plan-store write uses (see [Write Lock](#write-lock) above) — never a plain `git commit`. Reading a result under a key that never ran, or ran under a *different* configuration, both come back as absent by construction, not as an explicit comparison a caller could get wrong. `run-ci`'s own write and `ci-worker`'s own "already done, don't re-claim" check both go through this one store and key. `WORKFLOW_NAME = "ci"` is the one workflow name a plain `ci.command`/`run-ci` run ever produces; the legacy `ci_checks_green`/`ci_head_sha` fields remain the verdict of record for a project that has declared no `required_checks`, and the generalized predicate that reads the keyed store lives beside them (`forge_core::required_steps_not_successful` — see [Step results](#step-results) below).

This is a different store from the **cost-log** key below, deliberately: a step result is a plan-store fact keyed *with* a sha because "did this exact commit pass" is the question a merge gate asks; a cost sample is a node-local performance observation keyed *without* one, because "how expensive does this step tend to be" should survive the feature that first produced it.

### Cost accounting

The full profiling contract and its distributed-placement boundary are in
[`technical/ci-cost-accounting.md`](technical/ci-cost-accounting.md).

Every completed CI run appends a self-contained `ci_cost` event to its existing
node-local JSONL log. The event carries the verdict and the configuration key
`(workflow, workflow_hash, step, image)`; it deliberately carries no feature or
sha in that key, so an estimate survives the feature that first produced it,
while a changed workflow definition never gets blended with the old command.
The measurements are nullable: unavailable is JSON `null`, never numeric zero.

The confined executor reads CPU usage and peak memory from the command
container's cgroup at exit. It retains the stopped container just long enough
to read Docker's writable-layer `SizeRw`, removes it, and sums that with the
allocated-byte growth of the bind-mounted worktree. A multi-command step uses
one container per command, so CPU and writable-layer bytes are summed, memory
is the greatest peak, and wall/worktree growth cover the whole step. An
unconfined library caller can still record wall and worktree growth, but its
container-only fields stay unknown.

Raw cgroup CPU microseconds remain in the event as an auditable counter, but
they are not treated as equal work across heterogeneous processors. Average
CPU demand in millicores (`cpu / wall`) is a node-local packing observation.
Cross-machine efficiency uses the exact keyed CI step itself as the reference
workload: successful steps per CPU-hour. Two hosts that have both observed the
same step can therefore be compared without pretending cycles, instructions,
clock frequency, or a synthetic microbenchmark mean the same thing for a
compiler and test suite. A sample is never transferred to an unseen hardware
class as though the destination had measured it.

`forgectl ci cost <step>` scans every retained plain or compressed log, groups
samples by the full configuration key, and reports median, nearest-rank p90,
and the sample count for wall, raw CPU, average CPU demand, successful-step CPU
efficiency, peak memory, worktree disk, container disk, and their disk total.
Unknown values are omitted from that metric's percentile rather than changed
to zero. A step with no retained samples prints `no data` and invents no
default.

**Confinement is real, not an example an operator has to reproduce.** Before `ci-runs-unconfined` that `sh -c` ran on the host and inherited the caller's entire environment — the gap [`technical/universal-isolation.md`](technical/universal-isolation.md), adopted 2026-08-24, rules must close, and which this section now describes as shipped: a gate verdict no longer depends on the shell that invoked it (a `sync-all` carrying `FORGECTL_AGENT` returns the same verdict as one under `env -u`, because the container never receives either), and a CI run cannot reach or modify host state outside the worktree it was given.

### Review

Review is a derived gate — it computes a verdict from stored CI test counts and feature status. No script execution. It evaluates whether tests ran and whether coverage meets a threshold.

### Examples

```sh
# Rust project — .forgectl.yaml
ci:
  command: 'cargo check && cargo clippy && cargo test'
  image: 'rust:1'   # omit to fall back to sandbox.image
```

A `ci_command` that itself runs `docker`, `docker compose`, or the like needs
the `nested_containers` capability — nothing does this by default, and
mounting the host's docker socket is never how it works, however it is
requested. See "Nested containers" below.

## Agent vendors

A **vendor** is a headless agent CLI the harness spawns as a subprocess: give it a prompt, get back text. `workctl` drives Claude Code, Codex, OpenCode, and anything else with a non-interactive mode this way.

Vendors are **user-registered configs, not hardcoded integrations** — the same choice made for the CI command. Supporting a new agent CLI is a registration, not a code change.

### Vendor commands

| Command | Mutates | Description |
|---|---|---|
| `workctl vendor preset` | no | List built-in presets |
| `workctl vendor preset <id> [--as-id <id>]` | yes | Register from a preset |
| `workctl vendor register <id> --binary <b> --args=<a,b,c> [--prompt-via arg\|stdin] [--output text\|json] [--json-field <f>] [--error-field <f>] [--usage-tokens-field <f>] [--usage-cost-field <f>]` | yes | Register manually |
| `workctl vendor list` / `show <id>` | no | Inspect registrations |
| `workctl vendor delete <id>` | yes | Remove a vendor |
| `workctl vendor invoke <id> --prompt <p> [--timeout <s>]` | no | One-off call, to check a registration |
| `workctl vendor breaker show [<id>]` | no | Read the provider-scoped breaker every run on this plan shares: open or closed, when it reopens, the failure class that opened it, recorded spend — see [Vendor outages, parking, and the two sidecar stores](#vendor-outages-parking-and-the-two-sidecar-stores) |
| `workctl vendor breaker reset <id>` | no | Close one vendor's breaker and clear its recorded spend. A running `workctl run` calls that vendor again on its next recheck |

Pass `--args` as `--args=--bare,-p,{prompt}` — the values start with hyphens, so the `=` form is required.

### Prompt delivery and output

| Setting | Meaning |
|---|---|
| `--prompt-via arg` | The literal `{prompt}` in `--args` is replaced with the prompt. Registration is rejected if no placeholder is present. |
| `--prompt-via stdin` | The prompt is written to the process's stdin, which is then closed. |
| `--output text` | Stdout, trimmed, is the reply. |
| `--output json --json-field result` | Stdout is parsed as JSON and this top-level field is the reply. |

Vendors are spawned with `execve` directly, **never through a shell**, so prompt text containing quotes, newlines, `$(...)`, or backticks is inert and needs no escaping.

A non-zero exit is treated as an error rather than a reply — agent CLIs report real failures that way, and feeding a diagnostic back into a flow as if it were model output would corrupt the run. Stdout and stderr are drained on separate threads, so a vendor emitting more than a pipe buffer cannot deadlock the poll loop.

### Built-in presets

| Preset | Command | Confidence |
|---|---|---|
| `claude` | `claude -p --output-format json` (prompt on stdin) → `.result`, error `.is_error` | **Verified** — ran a real flow end to end |
| `opencode` | `opencode run --auto -m opencode/nemotron-3.5-lightning-free` (prompt on stdin) → text | **Verified** — ran a real flow end to end |
| `codex` | `codex exec --skip-git-repo-check` (prompt on stdin) → text | **Partly verified** — see below |

All three ship on `--prompt-via stdin`, not `arg`: argv is visible to any other process on the host through the process table (`ps`, /proc), which a prompt carrying task or repo context should not be. Confirmed directly, not assumed — claude and opencode by a real invocation with the prompt argument omitted and piped on stdin instead, codex the same way its own `--help` documents ("if not provided as an argument, instructions are read from stdin").

Confidence is recorded per preset and shown when listing or installing one:

- **Verified** — run against the real CLI, reply extracted correctly end to end.
- **Partly verified** — subcommand and output plumbing checked, but a successful reply was not observed (e.g. the account was out of credits).
- **Unverified** — best-effort defaults, never run.

**Pin the model.** The `opencode` preset names a model explicitly, and a free one. Leaving it out used whatever the account default happened to be — a default that rotates and has been a paid model, so adopting the preset could bill someone who never chose a model. Free models exist only on the `opencode/` (Zen) provider; nothing under `opencode-go/` is free. The `claude` and `codex` presets are marked as billing your account, since neither has a free tier.

Notes from verifying these against the installed CLIs:

- Where the `claude` login comes from is configuration, not code (`workctl-credential-config`): `${XDG_CONFIG_HOME:-~/.config}/workctl/config.yaml` may carry `credentials: { claude: { kind: file, path: ... } }`; without an entry the source is `$CLAUDE_CONFIG_DIR/.credentials.json` when that variable is set, else `~/.claude/.credentials.json`. Kinds are `file`, `vault` (KV v2, fetched per run into the run's own login directory and removed when the run ends) and `ccsd` (configuration-complete, fails closed until CCSD ships secret release); an unknown kind is refused by name. See `docs/technical/credential-sources.md`. The sandbox mounts exactly the resolved file and sets `CLAUDE_CONFIG_DIR` in the container to the mount directory. `workctl work --dry-run` prints the resolved login and refuses if it is missing, naming the file and what chose it. See `crates/agent/src/credentials.rs`.
- The `claude` preset deliberately omits `--bare`. It skips hook/plugin/MCP discovery, which is desirable unattended, but requires `ANTHROPIC_API_KEY` and so breaks the common OAuth login. Add it yourself for API-key setups.
- `opencode run` needs `--auto` to approve permissions unattended, or a run can block.
- `codex exec` sends its banner, model info, and logs to **stderr**, leaving stdout as the final message. Failures (including usage limits) exit non-zero, so the exit-code check catches them.
- **Both `codex --json` and `opencode --format json` emit JSONL event streams, not a single object.** Do not point `--output json` at them; use text.

Antigravity has no preset — its headless invocation was not confirmed, and guessing flags would produce a spawn failure rather than a useful default. `vendor register` covers it.

### In-band failures

Some agent CLIs report failure inside their output while still exiting 0. A vendor may declare `--error-field <name>`: if that top-level JSON field is truthy, the run is an error even on a clean exit. The `claude` preset sets it to `is_error`. Without this, an error message would be fed into a flow as though it were a model reply — the failure mode that makes an autonomous loop untrustworthy.

### Usage tracking

`RegisteredVendor` also carries optional `usage_tokens_field`/`usage_cost_field`, set with `--usage-tokens-field <name>`/`--usage-cost-field <name>` on `vendor register` and extracted from JSON output the same way `error_field` is. These feed the budget mechanism in [Governance](#governance). `workctl vendor preset claude` sets `usage_cost_field` automatically; other presets and manually registered vendors need it set explicitly if their CLI reports usage.

### Running a flow autonomously

```
workctl flow auto <flow-id|execution-id> --vendor <id> [--max-steps 25] [--timeout 300] [--verbose]
```

This closes the loop: build the current step's prompt (with `@skill:` references resolved by nest-running them — see [Nested flow execution](#nested-flow-execution)) → spawn the vendor → feed its reply back through `flow_advance` → evaluate branch conditions → repeat until the flow completes or halts.

- The DB is saved **after every step**, so an interrupted run leaves a resumable execution rather than losing progress.
- Passing an execution id instead of a flow id resumes that execution rather than starting a new one.
- `--max-steps` is a runaway guard; hitting it stops the run and prints the resume command.
- A vendor failure, a timeout, or a reply the step cannot use (e.g. prose for an `expect: json` step) stops the run and reports why. The failed step is **not** recorded as executed.

#### Opt-in context for `flow auto` (shipped)

```
workctl flow auto <flow-id|execution-id> --vendor <id> --context-store <dir> [--context-log <file>]...
```

- Off by default. Without `--context-store` no store is created and the run is unchanged.
- `--context-store <dir>` names the contextctl namespace store. Each prompt step is pinned before the agent runs, its continuation from earlier captures is handed in front of the prompt (redacted), and after the reply the step captures the delivered receipt, the reply, any `--context-log` files and one tool outcome, all under the vendor that answered.
- `--context-log <file>` is repeatable and needs `--context-store`. A missing or unreadable log is recorded as unreadable, never skipped.
- A pin or continuation that cannot be taken refuses the step before the agent runs. A capture that fails stops the run with the step's reply not checkpointed, so a retry is handed the same context.
- The checkpoint advances only after a durable capture. Switching `--vendor` on resume hands the retry the same continuation.
- Coverage limits (truncated events, unreadable logs, sequence gaps) print as `context limit:` lines and are never folded into the reply.
- Not shipped: `workctl work`, `loop` and continuous runs do not take these flags; the prompt does not receive the pinned advice text; there is no service transport, so disconnect and service backpressure are covered only at the library level. No production qualification or coding outcome is claimed. Those belong to `ctx-continuation-qualification`.
- Design and evidence: [contextctl architecture §11.1](contextctl/architecture.md).

## The forge/harness bridge: `workctl work`

`flow auto` drives an agent, and the forge decides what to work on — `work` joins them.

```
workctl work --vendor <id> --flow <id> [--feature <id>] [--sync] [--dry-run]
```

1. **Select** — asks the forge via `select_next()`, or takes `--feature <id>`.
2. **Bind** — substitutes `{{feature.*}}` placeholders in each step's prompt, so the agent receives the forge's decision as real context.
3. **Run** — drives the flow through the vendor, exactly as `flow auto` does.
4. **Observe** (`--sync`) — shells out to `forgectl sync-all <id>`, then reloads the DB, but only when the round earned it (below).

### What a round earns (`workctl-round-outcomes-honest`)

`work --sync`, `loop` and `run` decide what a finished round earned before they pay for a sync and a CI run (`workctl/src/round_outcome.rs`). A round whose last reply opens a line with `BLOCKED`, or whose feature branch head did not move during the round, is **no progress**: it runs neither `sync-all` nor CI. `work` exits non-zero and releases its claim, `loop` counts it as a stall, and `run` counts it toward `--max-stalls`. A round that moved the branch head is synced as before. When the branch head cannot be read (no such branch in the checkout), the round is synced as it always was, and the log says why. The reply can only withhold a sync. It never moves a feature, so the rule below still holds.

A trunk merge that conflicts (`trunk_merge.rs`) stops the sync before `sync-all`, so no CI run is spent on a branch that cannot take trunk.

The first step of the next round is told what the last one left, whatever placeholders the flow uses: the failing test names and their first assertion lines from the last red CI run, read from that run's log under the node's CI log root by `ci_run_id` (`workctl/src/ci_digest.rs`, falling back to `ci_output`), and the paths a trunk merge conflicted on.

Every agent reply is stored in full, after redaction, one file per step attempt under `<store>.replies/features/<id>/` (or `flows/<flow>/` for `flow auto`). The progress line ends with `[full reply: <path>]`, and `workctl status` lists each feature's newest reply and names it on that feature's row (`workctl/src/reply_store.rs`).

### Prompt placeholders

| Placeholder | Value |
|---|---|
| `{{feature.id}}` `{{feature.problem}}` `{{feature.branch}}` | Identity |
| `{{feature.status}}` `{{feature.kind}}` `{{feature.risk}}` | Classification |
| `{{feature.handoff}}` | The agent handoff note |
| `{{feature.criteria}}` `{{feature.test_plan}}` `{{feature.touchpoints}}` `{{feature.test_surfaces}}` `{{feature.dependencies}}` | Rendered as bullet lists; empty ones render `(none)` |

| `{{feature.blockers}}` `{{feature.ci_status}}` `{{feature.ci_output}}` | The forge's current verdict — see below |

An unknown placeholder, or any placeholder with no feature bound, is a **hard error before the agent is spawned**. A literal `{{feature.problem}}` reaching an agent would silently produce nonsense work.

### The feedback loop

The verdict placeholders are what let a retry differ from the first attempt. Without them the loop re-prompts a stalled feature with **byte-identical text**: the agent is asked to do the same thing again, with no indication that its last attempt failed or why, and the stall detector gives up two rounds later having taught it nothing.

`{{feature.blockers}}` renders the current `check_merge_ready` reasons; `{{feature.ci_output}}` renders what the CI command actually printed, which `run_ci` now records on the feature (capped at 4000 characters, since it is persisted and pasted into prompts). The context is rebuilt before every step, so a repair prompt reflects the verdict as it stands now rather than when the run began.

A flow that includes them turns the loop from grinding into converging. Demonstrated with a CI check whose failure message is the *only* place the required filename appears:

| Iteration | What happened |
|---|---|
| 1 | The agent has only a vague handoff, flails, and times out. CI fails: `required file VERIFY_TOKEN_9f3.txt is missing` |
| 2 | That output is now in the prompt. The agent creates the file, commits, and CI passes. |

The agent could not have guessed the name; it came from the feedback.

### Why the agent cannot report its own success

`work` never writes feature status from the agent's reply. The forge derives state from **git and CI** — deterministic checks — so a model asserting "done" cannot move a feature. `--sync` asks the forge to re-observe reality instead.

This is the layering that makes the split worth having: the harness supplies context and drives the agent, and the forge independently verifies the result. It is also why `workctl` shells out to `forgectl` here rather than deriving the answer itself. The harness names no `forge-git` dependency and no `forge-workflow` dependency, and it links `forge-ci` for `RunExecutor` — which runs a `run:` step's commands and produces an exit code, judging no feature and reading no git state — and to find a CI run's log by its id, which it reads only to tell the next agent round what failed (see [Dependency direction](#workspace)). Verdicts stay the forge's, so the forge remains the only thing that decides what is true.

Because `forgectl sync-all` rewrites the DB file, `work --sync` reloads it afterwards and does **not** save its own in-memory copy, which would otherwise undo what the forge just wrote.

## The autonomous loop: `workctl loop`

`work` handles one feature. `loop` works the plan until it runs out.

```
workctl loop --vendor <id> --flow <id> [--max-iterations 10] [--worktree] [--max-stalls 2]
```

Each iteration: ask the forge to select → run the agent through the flow → sync so the forge re-observes git and CI → decide whether anything actually moved.

It stops when the forge has nothing ready, the iteration budget is spent, or every remaining feature has stalled.

**Features the forge already considers ready are not re-worked.** Selection scores by group and risk, not by merge readiness, so a finished feature stays selectable — and without a guard the loop pays an agent to redo work that is already done. With `--merge` such features are merged and the loop moves on; without it they are reported once and the loop goes idle rather than spinning on them.

### Parallel dispatch

```
workctl loop --vendor <id> --flow <id> --parallel 3
```

Each iteration takes up to `--parallel` features — the primary from `select_next`, topped up with speculative candidates from `select_batch` — and drives them together.

**The file-conflict policy is workctl's, not the selector's.** forgectl stores and reports; integrators enforce (owner decisions of 12 November 2026, [decisions.md](decisions.md)), so a forgectl wave may hold two picks whose touchpoints overlap, or one with none. workctl keeps the refusal as its own integrator policy, `beside_running_refusal` in `workctl/src/continuous.rs`: a candidate with no `expected_touchpoints`, a candidate beside a unit with none, and a candidate whose touchpoints overlap a unit's all wait. A pick whose report names an overlap with a feature another caller holds a live claim on (`claimed: true`) waits too (`claimed_overlap_refusal`), as it did when forgectl's selector dropped it. Plan groups play no part. `workctl loop`'s top-up (`loop_top_up` in `workctl/src/governance.rs`) and `workctl run`'s `pick_wave` both check each pick against everything already taken *as the batch grows* — not against a snapshot from before the wave — and print a `SKIP <id>: <reason>` line naming the overlap or the empty declaration for each pick held back.

**Only the agent calls run concurrently.** Prompt building, flow advancement, and saving stay serial: they all touch one `Database`, which is a single file rewritten wholesale, so concurrent writers would clobber each other. Worktree creation is serial too, since `git worktree add` mutates shared repo state.

Features advance in lockstep, one step per round. A fast feature waits for the slowest in each round — some wasted wall clock in exchange for no shared mutable state during the agent calls, which is where the time actually goes.

Measured on three features whose agent takes 2s each: **2.3s wall clock at `--parallel 3` against 6.4s sequential**, with each branch containing only its own work.

Both selectors are needed. `select_batch` alone is not enough: its primary pass walks groups, so a feature belonging to no group would never be picked and the loop would go idle with work outstanding.

### Merging

With `--merge`, a feature the forge certifies as ready is merged and its worktree cleaned up. **Off by default**, because merging rewrites `main` and that should be a deliberate choice.

The harness never decides readiness. It asks `check_merge_ready`, and shells out to `forgectl merge-feature`, which re-checks readiness itself — so a harness bug cannot talk the forge into merging something unready, and an agent claiming success has no influence at all.

`merge-feature` needs gate authority (see [Gate authority: flowd, not an environment variable](#gate-authority-flowd-not-an-environment-variable)), which nothing in the caller's environment can grant. `workctl` reads no local grant and never has one to self-grant — see [Merge capability: flowd's policy, not workctl's environment](#merge-capability-flowds-policy-not-workctls-environment) under [The continuous loop: `workctl run`](#the-continuous-loop-workctl-run), which covers `loop --merge` and `run --merge` both (they hit the same flowd policy the same way). Nothing else `--merge`/`--worktree`/`--sync` shell out to needs any capability: `ensure-worktree`, `find-worktree`, `cleanup-worktrees` and `sync-all` are all ungated.

### Stall detection

The loop compares a feature's forge-observable state before and after an iteration:

| Tracked | Not tracked |
|---|---|
| `status`, `branch_sha`, `ci_checks_green` | Anything the agent said about itself |

If nothing changed, that is a **stall**, not progress. After `--max-stalls` consecutive stalls the feature is skipped for the rest of the run, and the loop moves to the next candidate. Without this a feature the agent cannot move — a missing dependency, an impossible spec, a broken test harness — would be retried until the budget or the account ran out.

Progress resets the counter, so a feature that advances slowly is not punished.

### Worktree isolation (on by default)

Each feature's agent runs in that feature's own git worktree, obtained by shelling out to `forgectl ensure-worktree` and `find-worktree`. `--no-worktree` opts out.

This is the default because the alternative silently does nothing useful: the agent commits to whatever branch happens to be checked out, while the forge looks for the *feature's* branch and sees no change. Observed in testing — the agent really did write the code, the forge reported `branch 'feature/add' does not exist`, and the loop correctly scored it as a stall. Only use `--no-worktree` when the feature's branch is already checked out.

The harness never computes worktree layout itself — that is the forge's business; it only needs the resulting directory to run the agent in.

**A worktree scopes where the agent starts, not where it can act** — on its own. An agent has a shell and can write anywhere it has permission to; a live agent working in `wt-greet` committed to `main` as well. Confinement therefore comes from the OS, via the sandbox below, and running without one is a deliberate opt-out rather than the default.

### Gates run inside the worktree

Because a branch held by a worktree **cannot be checked out again** in the main repo, `run_ci` runs its command *in* that worktree instead of switching branches. Getting this wrong is invisible rather than loud: git refuses the checkout, the gate errors, and `ci_checks_green` stays false forever, so no feature can ever become merge-ready.

For the same reason `sync_all_feature` reports every gate's failure instead of dropping it — the original `if let Ok(..)` form hid this bug entirely.

## Merge readiness

`check_merge_ready` returns the reasons a feature cannot merge; empty means ready. Getting these wrong is expensive in both directions — too strict and nothing ever merges, too loose and unfinished work lands.

| Reason | Meaning |
|---|---|
| `branch-has-no-commits` | The branch is level with main; there is nothing to merge |
| `acceptance-criteria-empty` | No criteria recorded — set with `forgectl set-criteria` |
| `branch-behind` | Main has moved on; rebase (`forgectl remediate` attempts this) |
| `checks-not-green` | The CI command failed |
| `tests-did-not-execute` | Tests were **collected but none ran** |
| `ci-report-missing` | Test-execution evidence is **unknown** (`ci_tests_collected == 0`) — only when `ci.require_test_evidence: true` |
| `branch-not-mergeable` | A dry-run merge conflicts |

Two of these were previously unsatisfiable, so **no feature could ever merge**:

- **`branch-is-draft` was self-contradictory.** `draft` was `ahead > 0 && !merged`, so a branch earned "draft" precisely by having the commits that make it worth merging — and it was `sync_branch`, the call used to *verify* a feature, that set it. `draft` now means `ahead == 0`: no commits of its own, nothing to merge. (`merged` is deliberately not consulted — a fresh branch sitting on main's commit reports as merged, and is still a draft.) The reason is now named `branch-has-no-commits`.
- **`tests-did-not-execute` fired on absent counts.** The CI command is an arbitrary user shell command, so nothing populates `ci_tests_collected`/`executed` unless someone sets them with `set-ci`, or the `ci_command` itself writes them to the path named in `FORGECTL_CI_REPORT` (`run_ci`; `ci-zero-tests-blocks-merge`). Zero collected now means *unknown*, not *failed*; the gate only fires when tests were collected and none ran. Parsing counts out of arbitrary CI output would mean re-hardcoding pytest/cargo assumptions, which is what making CI a user command was meant to avoid — so a command that never writes the report (every `ci_command` before this feature) keeps reporting *unknown*, and *unknown* stays non-blocking unless `ci.require_test_evidence: true` opts a project into treating it as a reason to refuse (`ci-report-missing`, above).

### The CI test report

`ci-shell-gate-writes-no-test-report-reads-as-executed-zero`. A consumer's `ci_command` reports its test counts by writing one JSON object to the path forgectl names in `FORGECTL_CI_REPORT` (`forge_ci::CiEvidence`). The shape is `{"collected": N, "executed": M}`: `collected` counts every test the run found (passed, failed and ignored), and `executed` counts the tests that ran (passed and failed). An optional `skipped` list holds `{"test": "...", "reason": "..."}` entries. forgectl reads only this file, never the command's output. A command that runs `cargo test` sums each libtest `test result:` line into the two counts and writes the file itself; Melt's scaffolded gate (`melt new --ci forgectl`) does this with awk. A run that writes no report keeps both counts at `0`, which means unknown. `show-feature` and `check-merge-ready` print it as `collected=unknown executed=unknown (no FORGECTL_CI_REPORT report)`, and a green `run-ci` with no report warns with this shape. Set `ci.require_test_evidence: true` to refuse the merge of such a run (`ci-report-missing`).

### Lost runs: infrastructure classes and one rerun

`ci-infrastructure-failure-classes-and-per-check-outcomes`. A CI run that ends without a verdict is classified by `forge_ci::classify_infrastructure_failure`: `memory` (the memory guard's OOM line, whatever the status), and, for a failed run with no report that says tests ran, `eagain`, `executor`, `report_path` (a `FileNotFoundError` on the `.forgectl-ci-report-` file itself), `sandbox_image` (the run's `forge-sandbox/*` tag was missing at container creation, named with its tag, `ctl-sandbox-build-prunes-live-run-tags`), or `lost` (a signal, or no status). The four stderr classifiers sit in one table, `forge_ci::CLASSIFIERS`, and a defeat test removes each in turn and shows its log read as a plain red. `forge_workflow::run_ci_with` records the first loss as interrupted with its class (`ci_infrastructure_class` on the feature, `infrastructure_class` on the step result) and runs CI once more. The second step result keeps both attempts under `attempts`, each with its run id. A second loss is red, keeps the class, and its log says so. flowd adds `flowd: run stopped: <reason>` (`forge_flowd_protocol::RUN_STOPPED_PREFIX`, re-exported by `forge_flowd::run_cancel`) to a run it stopped on purpose, and that run, or one over its output budget, is lost with no class, so a cancel is never undone by a rerun. The test report's `per_check` key (package, test binary, passed, failed, ignored) is stored on the step result as `per_check`. `show-feature` prints `infrastructure=<class>` on the CI line, one `CI attempt` line per attempt, and one `CI failing check` line per check with a failed test.

### A caller that is cut off

`forgectl-sync-all-survives-caller-timeout`. forgectl uses a **detached recorder**, not cancel-on-disconnect: a caller's timeout never throws away a run. `run-ci`, `sync-all` and `sync-all-features` split before the plan is loaded (`src/cmd/recorder.rs`). The process the caller started is only a client: it relays the output and exits with the command's status. A recorder in its own session, outside the caller's process group and process tree and holding none of its descriptors, runs the command in a worker, which records the verdict and saves the plan. Killing the client with any signal, `SIGKILL` included, changes nothing else. On `SIGINT`, `SIGTERM` or `SIGHUP` the client first says that run `<pid>` keeps going and where its output is, under `<state_dir>/ci-recorder/`; a client that relayed everything removes those files. `forgectl ci cancel <pid>` is how a run is stopped, and the recorder records it as lost, not failed. A command typed inside `forgectl shell`, and the syncs other commands run, are not detached.

The report never enters the worktree. The command still writes `FORGECTL_CI_REPORT` inside flowd's private clone. forgectl also sets `FORGECTL_CI_REPORT_DELIVERY=git-dir`, and flowd then copies the report to `forgectl-ci-reports/` in the checkout's git directory (`forge_git::ci_report_delivery_path`), where forgectl reads and removes it. Only if flowd cannot write there does it copy to the named worktree path, which forgectl reads and removes too. A flowd older than this does the latter always, so the guarantee needs both binaries from one release.

What the recorder does not survive is its own death: a kill aimed at every forgectl process, a kill of the whole cgroup, or a reboot. flowd still finishes the step and writes its run-ledger line, and `sync-branch`, `check-merge-ready` and `merge-feature` adopt a passing line (`ci-run-outlives-submitter`). `forgectl-late-ci-record-keeps-counts` closes the gaps of that adoption that were not about a red run. A run whose project is named in the ledger names its report after its run id (`.forgectl-ci-report-<run id>.json`, `forge_ci::delivered_report_path`), so the adoption reads the report flowd delivered to the git directory for that exact line, takes its counts, skipped tests, per-check outcomes and package selection as the live recorder would, and removes the report. A repo with `ci.require_test_evidence` accepts such a run. A project that scopes CI by group is adopted only when every selected group command has a passing line of its own: each group command's line carries ` ci-command=<fnv1a of the command>` in `workflow_source`, flowd's `ledger_verdict` answer lists every line of the exact hash (`all_matched`), and the counts are the sum over the groups. A missing, red or cancelled group is refused by name and records nothing. A flowd older than this lists only the newest line, which cannot stand for a scoped run, and a run that wrote no report adopts with unknown counts as before. Still true: no failing line is recorded (a red run goes unrecorded, and the next `sync-all` runs CI again).

The recorder's two output files in `<state_dir>/ci-recorder/` are removed by the client once it has relayed them. A client that was cut off cannot, so the recorder removes them itself after the worker has recorded its verdict and the client's end of the status pipe has closed. A recorder killed with its worker leaves its files, and the next detach removes any file there not written for seven days.

### Flake audits

`ci-flake-audit-and-recheck-log`, chapter 8 of the monorepo's `docs/technical/agentic-development/08-failures-and-recovery.md`. A flake audit is one plan-store record, `flake-audits/<id>.yaml` (`plan::schema::FlakeAuditFile`), never archived, owned by the feature that repairs the test. `forge_core::flake_audit` holds the state machine (`grading`, `skipped`, `rechecking`, `closed`), the grade, the recheck-log predicate and the gate; `forgectl flake-audit` (`src/cmd/flake_audit.rs`) records evidence into it. `open` refuses a test that was not mixed or that was red on trunk's last admission. `grade` records a receipt the monorepo's `ci/flake-grade.py` wrote: `flaky` only when trunk both passed and failed on unchanged code; a candidate that is mixed where trunk is stable is `deterministic` and never skips. While the skip is in force, `merge-feature` appends each admission whose recorded package selection reached the test's package (no record reads as every package) to the recheck log. The repair's own merge lifts the skip, or closes an audit still being graded (`adopt-merged-skips-flake-audit-merge-hook`). If another process changed the feature or any audit since the load, the whole save is refused: no plan file, group file or sidecar is written, the command exits 4, and a rerun records both. `derived.json` and `local.json` are written only after the plan commit lands, so a commit that fails records no merge commit either. A process killed between that commit and the sidecar write leaves the merge and the audits saved with no cached merge commit. In `forgectl shell` a refused merge stays in memory and later saves are refused too; leave the session and rerun. This is the one exception to the per-entity save of [Write Lock](#write-lock). `recheck` records the reruns on the logged commits; a commit where every decided run failed is an escaped regression and adds a recovery feature. `forge_workflow::run_ci` hands the open audits to the CI command as `FORGECTL_FLAKE_AUDITS`, one line of JSON (`flake_audit::ci_env_value`), with `skip` false in the repair's own run so the repair proves itself. A v2 attempt resolves its steps in flowd and does not carry them yet. `check-merge-ready` and `merge-feature` refuse with `flake-audit-expired` the day after an open audit's expiry (except the repair), `flake-audit-repair-closed`, and `flake-audit-grading` for the candidate that opened an audit still being graded. `show-plan`, `show-feature` and `check-merge-ready` print every open audit.

## Sandboxing

Agents are given a shell and told to edit a repository, so they run inside a container. **Running unconfined is a debugging act only**, through the hidden `--debug-no-sandbox`; with no image configured, `work` and `loop` refuse to start.

The unattended loop, `workctl run`, refuses `--debug-no-sandbox` by name before it selects, claims or starts anything (`unattended-run-refuses-no-sandbox`). It also refuses a sandbox whose `docker_args` hand the agent the docker socket, forward `DOCKER_HOST`, or bind-mount flowd's config, runtime, state or cache directories, this node's key, or the plan store. Only a debug build honours `WORKCTL_DEBUG_UNATTENDED_NO_SANDBOX`, which workctl's own tests set for their stand-in vendors.

```
workctl sandbox set --image my-agent                       # image containing the agent CLI
workctl sandbox set --image my-agent --network bridge --env ANTHROPIC_API_KEY
workctl sandbox set --image my-agent --cpus 4 --memory 8g --pids 1024
workctl sandbox set --image my-agent --memory unlimited    # explicit opt-out
workctl sandbox show [--workdir <dir>]                     # see the docker command it builds
workctl sandbox clear
```

Only `--image` is required, and — since `forge_sandbox::docker_argv` is the same function the CI container is built by — it takes the same three forms a CI image does: a local image, a remote reference, or `dockerfile:<path>` for a Dockerfile the harness builds. Everything else defaults to the confining value: **no network, 2 CPUs, 4 GB of memory, 4096 processes, and an init at pid 1 that reaps orphans**. `--arg=<flag>` is still there as an escape hatch for anything docker can do that these fields do not cover, and a flag named there suppresses the default the harness would otherwise supply for it — an operator who writes `--arg=--network=host` gets exactly that. A setting of `unlimited` emits no flag at all, which is what lets an empty value safely mean "use the default": a `local.json` written before these fields existed comes back **deny-by-default** rather than keeping the open, unlimited container it used to have.

### What is confined, and what is not

Sandboxing is documented under workctl because that is where the feature lives, and organising by component is how the gap above went unnoticed for so long: no page asked the question that spans components. This table asks it. It is an inventory of **everything the system spawns**, so that an uncovered row is visible by reading rather than by grepping for a negative.

| Spawned | By | Runs where | Confined by | Inherits | Defeated by |
|---|---|---|---|---|---|
| Agent CLI (vendor) | `workctl work` / `loop` | Container | Docker, deny-by-default; the hidden `--debug-no-sandbox` is a debugging opt-out | Only variables named with `--env` | `workctl/src/tests/agent_sandbox.rs::agents_refuse_to_run_unconfined_by_default`, `workctl/src/tests/unattended.rs::an_unattended_run_refuses_no_sandbox_by_name`, `crates/sandbox/src/confine_tests.rs::docker_argv_applies_every_default_with_nothing_configured`, `workctl/src/tests/import_and_config.rs::forwarded_env_names_appear_as_bare_e_flags` |
| Agent CLI (vendor), native opt-in | `workctl work` / `loop`, only after `workctl sandbox set --agent-backend fastenv` | The fastenv provider, only when the operator switch selects it and the provider is ready (see "The native agent sandbox" below). Otherwise refused by name | The switch itself: a selected `fastenv` is refused by name (`native-agent-not-ready` and the refusals in the matrix) and never falls back to Docker or the host | The isolated worktree copy and the private login home, the only things a native job sees | `workctl/src/tests/agent_sandbox.rs::a_native_failure_is_refused_by_name_and_never_falls_back_to_docker`, `workctl/src/tests/agent_sandbox.rs::a_selected_fastenv_agent_sandbox_refuses_by_name_with_no_docker_fallback`, `crates/sandbox/src/native_agent_tests.rs::a_selected_native_sandbox_is_refused_by_name_and_never_routed_to_docker`, `crates/sandbox/src/native_agent_tests.rs::defeat_run_falling_back_to_docker_when_native_refuses_is_caught` |
| `ci_command` / `run:` step | `forgectl run-ci` / `sync-all` / `ci-exec` / workctl's flow engine, via `flowd`'s `run_step` (see "Per-step capability grants" below) | **Container.** A run step with no container is refused by name and runs nothing. Only workctl's hidden `--debug-no-sandbox` (`work`, `loop`, `flow auto`) runs it on the host | Docker, deny-by-default; a host with none is refused by name, and a step with no container is refused by name, never run unconfined — and, unlike row 1, the actual `docker run` and the docker socket are flowd's, under flowd's own uid, not the caller's | Only variables named in `ci.env`, plus (`flowd-secrets`) a `secrets:` grant delivered as a file, never an inherited variable | `crates/ci/src/exec_tests.rs::an_unconfined_run_step_is_refused_and_runs_nothing`, `crates/ci/src/exec_tests.rs::the_unconfined_refusal_opens_no_socket`, `workctl/tests/unconfined_run_step.rs::flow_auto_refuses_a_run_step_with_no_container_and_runs_nothing`, `workctl/src/tests/step_bindings.rs::a_refused_run_step_is_recorded_once_and_never_run_a_second_time`, `crates/workflow/src/tests/sync.rs::run_ci_refuses_by_name_when_no_image_is_configured_anywhere`, `crates/sandbox/src/confine_tests.rs::docker_argv_applies_every_default_with_nothing_configured`, `crates/ci/src/exec_tests.rs::run_commands_env_forwards_a_variable_to_the_command`, `crates/flowd/src/secrets.rs::write_secret_dir_writes_one_0400_file_per_secret`. That the docker socket is flowd's and not the caller's is protected only: see [`technical/daemon.md` §2](technical/daemon.md#2-boundary-claims-stated-precisely) |
| Plan-store git plumbing | `forgectl` (every mutating command) | Host | Not confined, and deliberately so — these are forgectl's own calls with arguments forgectl chose, not untrusted input | Environment minus the six repository variables `plan/git.rs` clears | `crates/core/src/plan/tests/git.rs::an_inherited_git_dir_cannot_redirect_a_call` |
| Code-repo git calls, including `ci-exec`'s throwaway worktree add/remove | `forge_git` | Host | Not confined, same reasoning — the worktree has to exist before the container that mounts it | The caller's environment, on purpose: these are meant to see the caller's repository | No guard: unconfined by design, for the reason under *Confined by* |
| `docker build`, only when `image` is a `dockerfile:<path>` spec | `forge_sandbox::resolve_image` | Host | Not confined — building an image is inherently a host/daemon operation, and the Dockerfile is project-authored config the operator committed, not per-run input | The caller's environment; a `RUN` line in the Dockerfile is trusted the same way `ci_command` itself is | No guard: unconfined by design, for the reason under *Confined by* |

Row 2 used to be the adopted-but-unbuilt one — `ci-runs-unconfined` is what made it read like row 1, both callers reaching `forge_sandbox::confine` (`crates/sandbox`), the one mechanism [`technical/universal-isolation.md`](technical/universal-isolation.md) rules there should be. **A new kind of spawned process is expected to add a row here**; that is the point of the table, and a row saying "not confined, and here is why that is acceptable" is a perfectly good row. A missing row is not. The *Defeated by* cell names the tests that turn red when the row's guard is deleted, as `<file>::<test fn>` (`guard-defeat-table`). A row with nothing to guard says `No guard` instead. `tests/guard_defeat_table_doc.rs` refuses an id that names no test and a row with neither.

### Why Docker only

Docker is the sole mechanism, deliberately: one mechanism that is actually exercised — by both callers, agent and CI alike — beats several that are not, and there is no bubblewrap or per-host wrapper option to keep working.

Note what this choice used *not* to rest on. Before `ci-runs-unconfined`, the CI **examples** in this document showed an operator writing `docker run` inside their own command string — a convention among users of the tool rather than a property of the tool, since `forge_ci::run_ci_script_in` (via `exec::run_commands`) was `sh -c` on the host underneath it. That is no longer true: `run_commands` confines the command itself, through the same `forge_sandbox::confine` the agent sandbox calls, and an operator's `ci_command` no longer needs to know a container is involved at all.

The cost is real and worth stating: **the image must contain whatever the command needs.** A CI image needs the project's own toolchain (`cargo`, `pytest`, `make`, …), exactly as an agent image needs the agent CLI's runtime, `node_modules`, and credentials — a host-installed binary will not run inside a stock image. `ci.image`/`sandbox.image` naming a project's own toolchain image, rather than each `ci_command` reaching for whatever the host happened to have installed, is what makes a green gate portable across machines. A cache mount for that toolchain's dependencies (Cargo's registry, `node_modules`, pip's wheel cache) is not optional ergonomics — see "What it costs" in [`technical/universal-isolation.md`](technical/universal-isolation.md) — and `ci.docker_args` in `.forgectl.yaml` is the escape hatch to add one: extra `docker run` flags inserted before the image, the CI-side twin of the agent sandbox's `--arg` below.

### The native agent sandbox

Feature `ctl-agent-sandbox-on-fastenv`. Owner decision of 1 November 2026, recorded in the monorepo's `docs/technical/runtime-architecture/10-ctl.md` ("Agent runtime decision"): Docker is the agent sandbox by default, fastenv is the optional agent sandbox behind an explicit operator switch, and development continues until it can replace Docker. Code: `crates/sandbox/src/native_agent.rs`, and the switch in `workctl/src/sandbox.rs` (`agent_backend_is_docker`).

**The switch.** `SandboxConfig::agent_backend`, set only by `workctl sandbox set --agent-backend fastenv`. Empty and `docker` are Docker. Nothing sets it implicitly, and a later `sandbox set` without the flag returns to Docker. A selected `fastenv` is checked before any login is fetched and before any container exists. It is refused by name, and `--debug-no-sandbox` does not turn the refusal into an unconfined run.

**The contract the native profile keeps** (`native_agent::build_request`, `accept`, `check_endpoint`, `run_native_agent_turn`):

- Endpoints: the job's only egress is the relay endpoint `vendor` of class `vendor_connect` (the monorepo's `crates/fastenv/docs/service-seam.md`, "The vendor CONNECT class, as implemented"). The vendor CLI reaches it as `HTTPS_PROXY=http://127.0.0.1:3128`. Every host the vendor needs (its login profile's hosts and `--egress-host`) must be on the settled list, the Docker sandbox's own nine hosts. The provider's declaration of `vendor` must be of that class, declare no other host and declare every host needed. An operator approval of a wider endpoint does not widen it.
- Worktree isolation: the job mounts exactly two volumes, its own worktree's isolated copy at `/workspace` and its private login home at `LOGIN_HOME`. A volume the operator approved for another worktree is refused by the native admission, and any extra mount by the acceptance.
- Credential delivery: the one mode served is the private login copy. The vendor login file sits in the job's private login home, and the agent can read its own login, as in the Docker sandbox. The P10 agent-secret guarantee is not advertised.
- Cancellation and child cleanup: the lifecycle is `native_ci::run_native_ci_job`, so cancel and the deadline stop the exact incarnation. After any started job ends, the job is removed and its descendant inventory must be empty. A survivor or an unreadable inventory is never a reply.

**Capability and refusal matrix.** Every refusal is an `AgentRefusal` whose name is stable. None falls back to Docker, to the host or to a wider profile.

| Request or state | Outcome | Name |
|---|---|---|
| No switch, or `docker` | Docker sandbox, unchanged | none |
| An unknown switch value | Refused | `agent-backend-unknown` |
| `fastenv`, native provider not ready | Refused, naming the first missing piece | `native-agent-not-ready` |
| `fastenv`, provider ready (the server lists `agent_endpoint`, `agent_output`, `agent_inventory`, the four volume frames and `agent_volume_read`) | Runs the turn natively: `workctl native-agent-turn` wraps the vendor, see "The native agent turn" below | none |
| `fastenv`, the image is a tag and not `repository@sha256:<digest>` | Refused | `image-not-pinned` |
| `fastenv`, a read-only review run | Refused: the worktree copy is written back | `read-only-not-served` |
| `fastenv`, the vendor's login is not at `.claude/.credentials.json`, or a keyless vendor is handed a login | Refused | `login-path-not-served` |
| `fastenv`, the login to deliver is empty | Refused | `login-missing` |
| A path read back from the copy that is absolute, has `..`, names `.git` or the prompt file | Nothing is written to the worktree | `write-back-path-refused` |
| A secret path read back from the copy | Nothing is written to the worktree | `secret-path` |
| A host file edited while the turn ran | Nothing is written to the worktree | `worktree-changed-during-turn` |
| A cross-worktree path, a symlink that leaves the worktree, a secret in the worktree, a copy over the bound | Refused before any volume exists | `cross-worktree-path`, `symlink-escapes-worktree`, `secret-path`, `worktree-too-large` |
| `fastenv`, server lists no agent frame | Refused, naming the first frame it lacks | `native-agent-not-ready` |
| Output over the bound, with a gap, or not ended; output that does not match its length and `sha256` | Not a reply | `output-too-large`, `output-has-gaps`, `output-incomplete`, `output-digest-mismatch` |
| An inventory that is unreadable, incomplete, malformed or for another scope | Not a reply, never an empty list | none (`Cleanup::Unconfirmed`) |
| A vendor with no login profile and no keyless profile (agy, gemini) | Refused | `vendor-has-no-login-profile` |
| A vendor host off the settled list (a keyless vendor declares none, so none today; an operator `--egress-host` off the list) | Refused | `connect-host-not-settled` |
| `--network` other than none, or a second egress endpoint | Refused | `broader-network` |
| `--arg` or `--nested-containers` | Refused | `docker-only-setting` |
| `--cargo-registry` | Refused | `host-mount-not-approved` |
| An API key variable set, or any `--env` | Refused | `raw-key-client` |
| Credential delivery by monitored proxy (P10) | Refused: ctl holds no binding or monitor proof | `monitored-proxy-not-proven` |
| Another worktree's volume, or an extra mount | Refused | `native-admission`, `worktree-not-isolated` |
| Provider endpoint of another class, wider than settled, or missing a host | Refused | `endpoint-class-not-vendor-connect`, `endpoint-wider-than-settled`, `endpoint-missing-host` |
| Exit bound to a receipt, output read, subtree empty | A reply | none |
| Cancel, deadline, survivor, unreadable inventory | Not a reply | none |
| A live claude login and a model call through the relay | **Not observed** | none |
| Vendor `claude` 2.1.317 (last run 3 November 2026, commit `0bb56277`, advisory, never protected, egress not blocked in this rig) | The native credential mode serves it: the private login copy at `.claude/.credentials.json`. A key variable is refused (`never an API key` from the login layer first, `raw-key-client` if it reaches the request). A turn is **Not observed**: with a login it validates the token against `api.anthropic.com` and `platform.claude.com`, so it needs a real account. The real binary ran in the job with no login and exited not logged in, with no model call and no edit | `raw-key-client` |
| Vendor `codex` 0.166.0 (same run, advisory, egress not blocked in this rig) | Served by workctl with the keyless native profile (`workctl-native-vendor-login-profiles`): no login file, no CONNECT host, `CODEX_HOME` in the private login home, `OPENAI_API_KEY` refused. The real binary ran a scripted turn in the rig job with no account, egress not blocked in this rig (see "Vendor CLI conformance"). Docker still uses its `.codex/auth.json` login profile | `raw-key-client` (a key set) |
| Vendor `opencode` 1.19.4 (same run, advisory, egress not blocked in this rig) | Served by workctl with the keyless native profile: no login file, no CONNECT host, config, data, cache and state directories in the private login home, its updater off, every key variable refused. The real binary ran a scripted turn in the rig job with no account. Docker still runs it with no login profile | `raw-key-client` (a key set) |
| Vendor `agy` 1.4.12 (same run, advisory, egress not blocked in this rig) | Refused by workctl: no login profile. Only `--version` ran in the job. A turn is **Not observed** | `vendor-has-no-login-profile` |
| Vendor `gemini` (same run, egress not blocked in this rig) | **not installed: not tested** | `vendor-has-no-login-profile` |

Evidence is `crates/sandbox/src/native_agent_tests.rs` and two tests in `workctl/src/tests/agent_sandbox.rs`, against a provider double. Four defeat runs each weaken one guard and show its test catches it: `Defeat::FallBackToDocker` routes a refused native selection to Docker, `Defeat::RawCredentialFallback` copies the host's API key into the job, `Defeat::BroaderNetwork` skips the endpoint checks, and `Defeat::SkipChildInventory` reports a surviving child as clean. Evidence is advisory.

**Implemented, ctl-native-agent-host-wire.** `crates/sandbox/src/native_agent_wire.rs` implements `NativeAgentHost` for the version 1 wire host: `agent_endpoint` (the endpoint declaration), `agent_output` (the job's output, bound by length and `sha256`), the `remove` mutation against the exact incarnation, and `agent_inventory` (the descendant inventory). `agent_readiness` requires the server to list all three frames. An answer for another scope, a malformed list and an incomplete inventory observe nothing, and nothing observed is never an empty subtree. The fastenv side is `crates/fastenv/src/agent_wire.rs` (monorepo), specified in `crates/fastenv/docs/service-seam.md`, "The native agent host frames, as implemented". Evidence is advisory: `crates/sandbox/src/native_agent_wire_tests.rs` (a server double, one real unix socket) and the fastenv tests `tests/wire_agent.rs` and the unit tests in `agent_wire.rs`. The defeat run `defeat_run_without_the_inventory_frame_the_turn_is_not_a_reply` removes the inventory frame and shows the turn is not a reply, and `defeat_run_a_leaf_only_inventory_misses_a_nested_survivor` shows the server's recursive walk is needed.

**Implemented, ctl-native-agent-volume-wire.** `crates/sandbox/src/native_agent_volume_wire.rs` implements `VolumeProvider` for the version 1 wire host: `agent_volume_create` (an empty volume with a byte quota), `agent_volume_put` (one entry per call, a file in chunks of at most 256 KiB), `agent_volume_remove` and `agent_volume_list`. `native_agent_volumes.rs` then creates the worktree copy and the empty login home over the wire, removes both on a completed, failed and cancelled end and on a panic, and `reap_leftover_turn_volumes` removes the ones a dead process left. A path escape, a secret path, a symlink that leaves the volume, an oversize quota and a byte total over the quota are refused by the server by name, and the adapter keeps the name. The fastenv side is `crates/fastenv/src/agent_volume_wire.rs` (monorepo), specified in `crates/fastenv/docs/service-seam.md`, "The native agent volume frames, as implemented". What a test drove through the real fastenv server is the frames: create, fill, list and remove over a real socket, the refusals, and a client process killed mid-turn whose volumes a new connection then listed and removed (`crates/fastenv/tests/wire_agent_volumes.rs`, with a defeat run that skips the reaper). Evidence is advisory. The ctl adapter itself ran against a server double (`native_agent_volume_wire_tests.rs`, including one real unix socket), not against the real server.

**Implemented, native-agent-volume-login-and-readback.** A volume is created with a role. A `login` role volume is the login home, and it alone admits the vendor login, as the file `.claude/.credentials.json` that the owner-run delivery step writes through `deliver_login_file` with bytes it holds. The worktree copy refuses that path as `path-secret`, every other secret path is refused in both roles, the server never reads a host credential file, and the login home is never read back. `agent_volume_read` returns the worktree copy as a file tree (path, size, mode, sha256) and file chunks, so the agent's edits can return to the real worktree, and it refuses a symlink, a special file, a secret path, an escape and a tree over the quota by name. The P10 guarantee is still not advertised. A live claude login is the owner's supervised step and has not run. Server side detail is in `crates/fastenv/docs/service-seam.md`, "The login home and the read-back, as implemented". Evidence is advisory: the server was driven with a synthetic login string, and the ctl client ran against a double.

**Implemented, ctl-native-agent-turn-run.** Code: `crates/sandbox/src/native_agent_turn.rs` (`run_turn`, `reap_dead_turns`), `workctl/src/native_agent_turn.rs` (the wrapper), `crates/agent/src/lib.rs` (`end_child`). When the switch selects fastenv and the provider lists the agent, volume and read-back frames, `sandbox_for_vendor` returns a wrapper `workctl native-agent-turn ... -- {cmd}` where the Docker sandbox returns `docker run`. The wrapper reads the prompt on stdin and runs one turn: it validates and refuses by name before any volume exists, makes the worktree copy and a login-role home, puts the prompt into the copy as a file (a job has no stdin, and an argv would show it), delivers the login file from the path workctl resolved, runs the vendor as `sh -c 'cd /workspace && exec "$@" < prompt'` with the two volumes mounted, and waits for the exact incarnation's exit. The evidence tier of an unattested exit is advisory. When the job has exited and its descendant inventory is empty, the copy is read back, every path is validated again, and only files the agent changed are written to the real worktree. A file the host edited meanwhile stops the write-back (`worktree-changed-during-turn`). The wrapper prints the vendor's stdout and exits with the vendor's code. **Cancel and restart.** `forge-agent` sends SIGTERM first to this wrapper. It stops the exact incarnation, removes the job, requires an empty inventory and removes both volumes, then exits 130. A cleanup it could not confirm exits 75, and `forge-agent` records that on the run's stop token. A journal record under `<git common dir>/forge-native-turns/` names the turn's job and volumes with the controller's pid and start time. The next turn's wrapper stops and removes what a dead controller's record names, and leaves a live controller's turn alone. Docker stays the default: with the switch unset the native provider is never asked. A native failure is the result, never a Docker wrapper. Evidence is advisory: `crates/sandbox/src/native_agent_turn_tests.rs` (cancel mid turn leaves no process and no volume, restart reaps, hostile write-back paths, secrets, symlinks and cross-worktree refusals, with defeat runs `defeat_run_skipping_child_cleanup_on_cancel_leaks_and_the_leak_test_fails` and `defeat_run_cancel_that_skips_volume_removal_leaves_volumes_and_the_leak_test_fails`), `workctl/src/tests/agent_sandbox.rs` (Docker default, native route, no silent fallback, with `defeat_run_falling_back_to_docker_on_a_native_failure_is_caught`) and the real server in `crates/fastenv/tests/wire_agent_job.rs`. **The live claude login turn is the owner's supervised step. It has not run, and the matrix row stays Not observed until the owner records that it ran.**

**Not observed, and not implemented.**

- A real sandboxed workctl turn on the pinned vendor image, with a live claude login, a model call through the relay, steer, cancel and restart, and hostile cross-worktree and secret vectors. This step has not run. By owner decision of 3 November 2026 it is no longer part of `ctl-agent-sandbox-on-fastenv`: the feature `native-agent-vendor-cli-conformance` owns reproducible, unattended vendor CLI tests. No test here is reported as a live vendor run.
- A workctl turn against the real fastenv server in one process. ctl links no fastenv code (`scripts/product-deps.toml`). The turn runs end to end against a stateful provider double that runs a scripted vendor stand-in as a real process group (`crates/sandbox/src/native_agent_turn_tests.rs`). The real server is driven with the same frames, in the same order and with the same job argv, by hand in `crates/fastenv/tests/wire_agent_job.rs::a_workctl_turn_runs_through_the_real_server_and_its_edits_read_back`. No test runs workctl's wrapper process against the real server.
- A timed job needs an operator-run domain watchdog on the server (`limits.wall_clock_secs: watchdog-unavailable` otherwise). The turn sends a wall clock above zero, so a server without one refuses the job at `prepare` by name. Nothing here starts a watchdog.
- Commits. The worktree copy has no `.git`, so the vendor edits files and the edits return uncommitted. The Docker sandbox's git shadow and import are not reproduced. Deletions of regular files return, directories the agent removed stay.
- A symlink in the worktree makes the read-back fail (`read-symlink`), so the turn is not a reply and nothing is written back. Stdout and stderr of the job are one stream. Two controllers' turns share one provider principal, so the restart reaper acts only on journal records whose controller process is gone.
- ctl's `VolumeProvider` adapter against the real fastenv server in one process. ctl links no fastenv code. The adapter runs against a server double, and the real server is driven by hand-written frames in the monorepo.
- File modes in the worktree copy: a copied file loses its executable bit.
- The three frames for a running job are now observed against the real server (`crates/fastenv/tests/wire_agent_job.rs`, fixture cgroups and launcher, advisory). That run found and fixed an `agent_output` that answered an empty complete reply when no log stream was open. It also found what still blocks a turn: no `attest` receipt, no recorded natural exit, ctl's `limits.cpus: null` refused, no agent volume mounted into a job, no way to deliver the login file, and no write-back of the worktree copy. See `crates/fastenv/docs/service-seam.md`, "The native agent turn, as observed". The output the frames carry is the server's redacted public stream.
- The P10 agent-secret guarantee and CCSD's monitored proxy.

### Vendor CLI conformance

Feature `native-agent-vendor-cli-conformance`, owner decision of 3 November 2026. The proof is reproducible and needs no person: no prompt, no browser login and no secret. One command runs it, `scripts/native-vendor-conformance.sh`. Every vendor gets an empty throwaway HOME made under the test's own scratch directory, a scrubbed environment (`env -i`), and a loopback model service that the test starts itself. No real login file is read, copied or used. A second run gives the same result and leaves no process, volume or directory.

**What ran, and what it proves.** The vendor binary is the real one found on `PATH`, never a stand-in. It runs as the job of a native agent turn against the real in-process fastenv server (`crates/fastenv/tests/wire_vendor_cli.rs` with the rig in `crates/fastenv/tests/support/agent_rig.rs`, the rig that `wire_agent_job.rs` uses). The job argv is ctl's shape: `sh -c 'cd /workspace && exec "$@" < prompt'` with the worktree copy at `/workspace` and the login-role home at `/login`. ctl links no fastenv, so the ctl side is separate: `workctl/src/tests/native_vendor_conformance.rs` shows what `sandbox_for_vendor_ready` does for each vendor by name. **This suite does NOT prove "no network egress".** The rig launcher has no network namespace, so a vendor could reach outside. The vendors were pointed at loopback and the model service saw their calls, nothing more. Every outcome below is marked egress not blocked in this rig. **Other limits.** The rig launcher is a fixture: the job is a forked process with no mount, pid or network namespace. Egress is not blocked here. The environment of the job comes from the argv (`env -i ...`), because ctl's real spec carries no env and refuses `--env`. The vendor's model endpoint is therefore set in its private HOME or argv, which the production wrapper does not do. A grant-tier host with namespaces was not run. Evidence is advisory.

**The turn each tested vendor runs.** A model call (a tool call that appends a line, then a final reply `DETERMINISTIC-DONE`), a file edit in the worktree copy that reads back through `agent_volume_read`, a cancel mid model call (stop and remove the exact incarnation, then no process, no inventory entry, no process naming the rig, no volume), a steer (the cancelled turn wrote nothing back, then a resumed turn with a different edit reads back only that edit), and the server's hostile vectors refused by name: `path-escape`, `path-secret` (a secret file, a key file, the login path in the copy), `symlink-escapes-volume` and another worktree's volume `not-granted`. "Restart" is a new turn on a fresh server. Restarting a server over the same state directory was not driven.

**Vendor table.** Measured on this node on 3 November 2026. Auth and redirection were measured with an empty HOME and a loopback service. Nothing was measured with a real account.

| Vendor | Binary and version | How it authenticates | How it takes a model endpoint | Wire | Native credential mode that can serve it | Outcome (egress not blocked in this rig) |
|---|---|---|---|---|---|---|
| claude | `~/.local/bin/claude` 2.1.317 | A Claude login (`.claude/.credentials.json`, validated against `api.anthropic.com` and `platform.claude.com`) or `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN` | `ANTHROPIC_BASE_URL` | Anthropic messages over SSE | Private login copy (the one served path). A key is a raw-key client and is refused | **not observed**: a login is validated against Anthropic's hosts, which no local service can stand in for. A synthetic login is cleared as invalid. A key is refused by name. The off-by-default live lane (below) would need a real account. The binary ran with no login and exited not logged in, no model call |
| opencode | `~/.opencode/bin/opencode` 1.19.4 | None for a custom provider with no key. Its own accounts and keys are not used | A provider in `opencode.json` under `XDG_CONFIG_HOME`: `npm: @ai-sdk/openai-compatible`, `options.baseURL` | OpenAI chat completions over SSE | None needed for the keyless local provider. ctl declares a keyless native profile (`presets::native_keyless_profile`) | **tested** (rig job, keyless loopback provider). workctl routes it natively with the switch set |
| codex | `~/.local/bin/codex` 0.166.0 | None for a custom provider with `requires_openai_auth=false`. Its ChatGPT login is `.codex/auth.json` | `-c model_providers.<id>={base_url=...,wire_api="responses"}` and `-c model_provider`. 0.166.0 also starts a `git fetch` of `github.com/openai/plugins.git` into `CODEX_HOME/.tmp` on every run, which outlives codex as an orphan. Every production codex run passes `-c features.plugins=false` to stop it (`codex-native-profile-disables-plugin-fetch`): the `codex` preset lists it, and `presets::harness_args`, called by `render_args`, adds it to any codex registration that lacks it, so a turn on `presets::native_keyless_profile`, on a login profile, on Docker or unsandboxed starts no fetch. The suite's job passes the same setting (`tests-flaky-under-load`) | OpenAI responses over SSE | None needed for the keyless local provider. ctl declares a keyless native profile (`presets::native_keyless_profile`), and its `.codex/auth.json` login is not used natively | **tested** (rig job, keyless loopback provider, with codex's own sandbox bypassed because fastenv is the sandbox). workctl routes it natively with the switch set |
| agy | `~/.local/bin/agy` 1.4.12 (it updates itself: 1.4.10 was seen earlier the same day) | Google sign-in | None found. The endpoints are Google's | Google's own protocol | None. No login profile | **not observed**: it waits for a Google sign-in offline and has no endpoint setting. Only `--version` ran in the job |
| gemini | not installed | Google sign-in or a key | not measured | not measured | none | **not installed: not tested** |

A vendor whose binary is missing from `PATH` is recorded as `not installed: not tested` and the others still run (`a_vendor_missing_from_path_is_recorded_not_installed_and_the_others_still_run`). A vendor that is not on a CI image passes the same way, so the suite reports which vendors it could not test and never fails for one.

**Self-update.** Running a real vendor binary can trigger its own self-update: agy went from 1.4.10 to 1.4.12 on this node the same day, and the update may touch that vendor's real install. The suite does not prevent it, because a vendor's updater is not ours to switch off. It tolerates it: opencode and codex run with their updaters disabled where a setting exists (`OPENCODE_DISABLE_AUTOUPDATE=1`), every vendor gets an empty HOME so no login or config is touched, agy runs only `--version`, and the version in the table is the one seen at run time. A table version can therefore be newer than the one measured first.

**Native login profiles (`workctl-native-vendor-login-profiles`).** `forge_agent::presets::native_keyless_profile` gives opencode and codex a profile with no credential file, no egress host and the environment the suite ran them with. The empty host list is settled. With the switch set, workctl builds the native wrapper with `--no-login`: nothing is fetched, read or delivered, and `run_turn` refuses a login handed to a keyless vendor (`login-path-not-served`). Without the switch they run on Docker as before. claude keeps its login profile and is refused (`login not found`) without a real login, agy and gemini stay refused as `vendor-has-no-login-profile`, and any API key variable or `--env` is `raw-key-client`. No refusal falls back to Docker or the host. The defeat run covers claude, opencode and codex.

**Cleanup.** The workctl tests remove their scratch repos and homes with a drop guard on every exit path, a panicking test included.

**Defeat runs.** `defeat_run_a_wrong_model_response_fails_the_vendor_turn` points the model service at a wrong reply and shows the vendor turn fails. `defeat_run_a_cancel_that_skips_cleanup_leaks_the_vendor_and_the_leak_check_catches_it` skips the job removal and shows the real vendor process alive and the check failing. `defeat_run_a_vendor_that_falls_back_to_docker_fails_the_no_silent_fallback_check` (workctl) lets a refused native turn fall back to Docker and shows the check fails. No vendor is run on the host or on Docker as a fallback.

**Off-by-default live lane.** A turn with a real claude, codex or agy account is not part of this suite and is not needed for it to pass. It needs a person to sign in once, and it is not written. Nothing here runs it.

**Not observed.** claude and agy turns. Egress blocking for any vendor. A vendor job inside a real namespaced job on a grant-tier host. A server restarted over its own state directory. A workctl turn of opencode or codex through the real provider (workctl tests stop at the wrapper and the in-process rig runs the vendor, the two are not joined). The model service address is the operator's, in the vendor registration and the job's own loopback, because the login home admits no config file.

### Nested containers

`docker_argv` never emits a `/var/run/docker.sock` mount, for any caller, opted
in or not — that guarantee does not move. A step or an agent sandbox that
genuinely needs to run containers of its own instead requests
`forge_core::SandboxConfig::nested_containers` (serde default `false`): the
underlying kernel privilege a nested container engine needs, granted the same
way `network` already is (`capabilities: [nested_containers]`, checked
against a node-local `capability_grants:` entry — see "Per-step capability
grants" below), never a mount or a proxy back to the host daemon. Granting it
relaxes exactly three of this document's own hardening defaults for that one
container — `--cap-drop=ALL` becomes `--privileged`, `no-new-privileges` is
not applied, and the container is not forced onto the non-root `--user`
default — and nothing else.

The split matters: `forge_workflow::run_ci`'s own trusted `ci/Dockerfile`
image is the one place that also concretely bootstraps and manages a real
inner `dockerd` on top of the grant (`ci/docker-entrypoint.sh`), because this
project has chosen Docker as its own CI's isolation tool. Every other
caller — `forge_ci`'s per-repo `ci-exec`/`ci-worker` steps, and `workctl
sandbox set --nested-containers` for the agent sandbox — gets the privilege
grant only: those run arbitrary, user-supplied images, so `forge_sandbox`
never assumes Docker and never manages a daemon's lifecycle on their behalf.

This project's own `.forgectl.yaml` requests `nested_containers` for its own
CI. It used not to: a resource-limited container spawned from *inside* an
already-nested container hit a reproducible cgroup v2 controller-delegation
failure on this host's kernel, which is exactly what this repo's own
confinement tests do. The cause was the container's own root cgroup arriving
with nothing delegated to it (`cgroup.subtree_control` empty, member
processes still sitting directly in it), not a `forge_sandbox` bug;
`ci/docker-entrypoint.sh` now delegates it before the inner `dockerd` starts,
the same way upstream `docker:*-dind` images do. See
[`technical/universal-isolation.md`](technical/universal-isolation.md#nested-containers)
for the full split, the real-Docker proof, and that resolved limitation in
detail.

### Per-step capability grants

A `FlowStep` (`workctl`) or a `CiStep` (`ci.workflow`) may declare `capabilities: [network]`, `capabilities: [nested_containers]`, `capabilities: [image]`/`[docker_arg]`, and (`flowd-secrets`) `secrets: [name, ...]` — a single step asking for more than the deny-by-default sandbox above, rather than the whole run being confined more loosely just for that one step's sake. See [`technical/universal-isolation.md`](technical/universal-isolation.md#per-step-capability-grants) for why the mechanism is built to generalise further, and [`technical/daemon.md`](technical/daemon.md) §6 for the exact resolution sequence below.

**The declaration alone grants nothing, and — since `flowd-bound-scaffold`/`flowd-switch-run-executor` — nothing about the grant is resolved in forgectl's or workctl's own process any more.** Both `FlowStep` and `CiStep` are committed, untrusted-author content, so a request for a confined step is sent to `flowd` over its unix socket (`crates/core/src/bound.rs`'s `run_step`, the client half of `docs/technical/daemon.md` §4/§6) and checked there against `capability_grants:`/`secret_grants:`/`network_grants:` in **flowd's own** `~/.config/flowd/config.yaml` — owned `flowd:flowd`, mode `0600`, unreadable by the agent's uid. `~/.config/forgectl/config.yaml` no longer has a place to put a capability grant at all (`GlobalConfig.capability_grants` is gone; a leftover entry is a load-time error naming the new location), and a committed `.forgectl.yaml` was never allowed to set one (refused there at parse time, by name — see [Configuration](#configuration) above). An ungranted request refuses the step before flowd spawns anything, naming what was asked for and the exact `~/.config/flowd/config.yaml` stanza that would grant it; an unrecognized capability name is refused the same way. Two checks that need no operator data at all — an unknown capability shape, and "capabilities/secrets declared but nothing confines this step" — are still answered locally, with no socket touched, exactly as before; everything that depends on an actual grant is flowd's answer, not forgectl's or workctl's guess.

**flowd resolves the request and spawns the container itself.** `crates/flowd/src/capability.rs`/`secrets.rs`/`network.rs` are the only capability/secret/network resolvers left in the workspace (the in-process `forge_core::container_capability` this section used to describe is deleted); once every requested capability and secret matches a grant, flowd builds the `SandboxConfig` and runs `docker` under its own uid (`crates/flowd/src/spawn.rs`) — the caller's process never touches the docker socket for this path, and (`daemon.md` §2) the agent's uid is removed from the `docker` group entirely on a real install. Granting `network` no longer moves the container straight to `--network=bridge`: since `flowd-network-egress` it also requires a matching `network_grants` entry, and the container instead gets an egress-only docker network plus `HTTP_PROXY`/`HTTPS_PROXY` pointed at a proxy — by default (`flowd-network-egress-self-provisioned`) one flowd provisions and manages itself, SNI-peek only, with the grant's `allow` list rendered into that proxy's real allowlist rather than merely documentary; an operator's own bring-your-own proxy is still an explicit override. Granting a secret (`flowd-secrets`) delivers `/run/secrets/<name>` as a `0400` file bind-mounted into the container, chowned to the caller's uid, never as `$NAME` — a real, visible difference from how `capabilities:` behaves — and flowd scrubs every resolved secret value out of captured stdout/stderr before either the caller, the JSONL log, or `RunOutput::value()` ever sees it. This is unaffected by, and never extended to, `workctl sandbox`'s own agent container above — that spawn path stays entirely outside flowd (`technical/daemon.md` §11, "Moving `workctl sandbox` behind flowd" is explicitly out of scope).

**Auditing a flow asks flowd, live, rather than reading a local copy of grants that no longer exists in this process at all.** `workctl flow show <id>` (`flowd-bound-scaffold`'s `describe`/`describe_lines`, superseded by `workctl-flow-show-dry-run`) sends a `dry_run: true` request per step — `daemon.md` §4's one non-acting request kind — and prints flowd's own verdict verbatim: granted, refused (with the same reason/fix a real run would get), or "flowd unreachable," never a guess reconstructed from a stale local file. `run_ci_workflow` (`flowd-ci-workflow-executor`, `crates/ci/src/workflow.rs`) runs a list of `CiStep`s as one chain of run steps on the forge-flow driver, through this same `run_step` seam, sequentially inside one slot — a stated interim restriction (no `needs:`/DAG fan-out yet). `.forgectl.yaml` no longer feeds it: `ci.workflow` is the path of the gate flow file, whose `run:` steps `run-ci` runs on a node with no v2 listener.

**`ci.command` gets the same request, on its own key.** Most projects — this one included — configure CI as the plain `ci.command` string rather than `ci.workflow`'s named steps, and that string has no step object of its own to carry a `capabilities:` key on. `ci.capabilities` (`CiSection::capabilities`, a sibling of `ci.command`, not nested under it) is that request for the one-step special case: `forge_ci::exec::ci_command_step` reads it into the synthetic step's `capabilities` instead of the empty list it used to hardcode, so it reaches exactly the same `run_step` machinery above once `run-ci`/`sync-all` calls `forge_ci::run_ci_script_in_with_grants` rather than the grant-blind `run_ci_script_in`. See [`technical/universal-isolation.md`](technical/universal-isolation.md#cicommand-capability-grants) for the config an operator writes and the real-sandbox proof this closed this repository's own `cargo fetch --locked` failure.

### What gets mounted

A worktree's `.git` is a *file* pointing into the main repository, and git writes refs and objects there, so a container that sees only the worktree can edit files but never commit. The obvious answer — bind-mount the shared git directory read-write — was what this harness did, and it is not a sandbox at all with respect to git: it hands an untrusted process the trunk refs, the object database, the config the remotes live in, the hooks the *host* runs on its next git command, and every sibling worktree's private metadata. The container could not touch a file in the main checkout, and could delete `main`.

So the container never sees the real shared git directory. It sees a **shadow**: a small directory the harness writes from scratch before every run and mounts at the shared directory's own path, so git inside the container resolves exactly as it always did.

```
docker run --rm -i \
  -v <worktree>:<worktree> \
  -v <worktree>/.git:<worktree>/.git:ro \
  -v <scratch>/common:<gitdir>:ro \
  -v <scratch>/common/objects:<gitdir>/objects \
  -v <scratch>/common/refs:<gitdir>/refs \
  -v <scratch>/common/logs:<gitdir>/logs \
  -v <scratch>/common/worktrees/<name>:<gitdir>/worktrees/<name> \
  -v <gitdir>/objects:/forge/base-objects:ro \
  -w <worktree> \
  --init \
  --network=none --cpus=2 --memory=4g --memory-swap=4g --pids-limit=4096 \
  --cap-drop=ALL --security-opt=no-new-privileges \
  --user <uid>:<gid> -e HOME=/home/forge-login \
  [extra --arg flags] <image> <agent command>
```

`<scratch>` is `<gitdir>/forge-sandbox/<worktree-name>`, owned by the harness, `0700`, wiped and rebuilt on every run — and the scratch trees of worktrees that no longer exist are deleted at the same moment, since `git worktree remove` knows nothing about this directory. Because the tree is `0700` and the container runs as the *worktree's* owner, those two have to be the same user: when they are not, a run is refused with both uids rather than surfacing as `git commit` failing inside the container for no stated reason. Reading it back:

| Mount | Why |
|---|---|
| the worktree, read-write | Editing it is the job. Unchanged. |
| `<worktree>/.git`, **read-only** | One file inside a writable mount that says which git directory this worktree belongs to, and every host-side `git -C <worktree>` trusts it. Pinned rather than checked afterwards, because a retarget noticed after the fact has already decided where the host's next git command went. |
| the shadow at `<gitdir>`, **read-only** | Holds a *curated* config, a copy of `HEAD`, a `packed-refs` snapshot of every ref, and an **empty** `hooks/`. The real directory is not mounted at any permission. |
| `objects`, `refs`, `logs`, `worktrees/<name>`, read-write | The four places git writes when it commits. All scratch, nested inside the read-only shadow and mounted over *themselves* — which is what lets the host read the result back afterwards as an ordinary repository. |
| the real object database at `/forge/base-objects`, **read-only** | Named as an alternate, so the whole history reads with no copying. At a path of its own because the shadow already owns `<gitdir>/objects`. |

`objects`, `refs` and `logs` start empty; `worktrees/<name>` is a copy of the real one that deliberately omits `config.worktree`, because that file becomes a `core.hooksPath` injection the moment anything turns `extensions.worktreeConfig` on.

Three more files come across because they change what the history *means*: `shallow`, `info/grafts` and `info/attributes` (alongside `info/exclude`). `shallow` is the one that bit in review — without it the container's git believes a `--depth` clone's history is complete, walks straight past the graft boundary into objects the read-only alternate does not hold, and answers `git log` with `could not read <sha>`. `git commit` keeps working throughout, so the agent reasons about a truncated history and nothing says so.

**The shadow's config is written from a template with a whitelist**, never copied with the dangerous keys stripped out; the failure mode of a blacklist is the git key nobody thought to add to it. Carried over:

- `core.repositoryformatversion` and `extensions.objectformat`, or a sha256 repository is described to the container as a sha1 one and its git cannot read the alternate at all;
- `core.filemode`, `core.symlinks`, `core.ignorecase`, `core.precomposeunicode` — facts about the filesystem the repository sits on, written by `git init`, and wrong to guess: a container told the wrong answer stages every file as modified or drops a mode bit on every commit;
- `user.name` and `user.email`. Neither is a secret, and the shadow is the only config the container has: without them the commit is attributed to whatever identity the *image* baked in, and an image with none gives the agent a "Please tell me who you are" it cannot act on, because `git config --local` writes into the read-only shadow. Authorship is part of the record a forge keeps.

Set by the harness: `core.hooksPath = /forge/no-hooks` and `gc.auto = 0`. Everything else is absent — no remotes (so `git push` fails with "does not appear to be a git repository"), no credential helper, no `url.*` rewrite, no `core.sshCommand`, no aliases, no `include.path`, and no `extensions.worktreeConfig`.

A repository whose `extensions.refstorage` is not `files` is **refused**, not isolated: reftable keeps refs in a format this shadow does not reproduce, and a shadow with no refs at all looks exactly like an agent that committed nothing.

Trunk is therefore visible to the agent as a *value* in a read-only snapshot. `git log main` works. `git update-ref refs/heads/main <sha>` also "works" — into the scratch refs directory, where nothing ever reads it. That is deliberate: an agent that cannot move a ref cannot commit, so the shape of the fix is to let it move refs in a copy and decide host-side which single one is real.

A **main checkout cannot be isolated this way** and the harness refuses rather than quietly mounting the real directory: a main checkout keeps its `HEAD`, index and lock files in the shared directory itself, so a read-only shadow would leave it unable to commit. The message says to use a worktree, which is what `workctl work` creates anyway.

### Getting the work back out

The isolated object store is only half of it — something has to bring the commits back. After **every** sandboxed invocation, not only at the end of a flow, so a later step's prompt, `sync-all` and CI all see a branch that exists:

1. Restore `<worktree>/.git` from the snapshot if its bytes changed. First, because everything below runs `git -C <worktree>`.
2. Rewrite the shadow's `objects/info/alternates` and re-author its config and `hooks/`. The container is gone, but `git fetch <shadow>` runs `upload-pack` *inside* it, which reads that config — a planted `uploadpack.packObjectsHook` would execute on the host. The read-only mount already prevents that; re-authoring costs three syscalls and means the import does not depend on it.

   **Every one of those writes refuses to follow a symlink**, and that is not belt-and-braces. `objects/` is the one directory the agent can write and the host writes into it again here, as the invoking user. `fs::write` opens `O_CREAT|O_TRUNC` and resolves links, so an agent that replaced `objects/info/alternates` with a link to the repository's own `config` — or to `~/.ssh/authorized_keys`, or anything else that user can write — would have the host truncate that file and write a path into it. Review demonstrated exactly that, end to end, against the first version of this step. So: every directory component is checked with `symlink_metadata` and must be a real directory, and the file itself is unlinked and re-created with `O_CREAT|O_EXCL`, which fails on a link rather than resolving it. A component that is not a directory refuses the whole import.
3. Read the agent's branch head out of the shadow. Unchanged, and nothing stray in the scratch refs: done, one `rev-parse`.

   **Work the agent left anywhere else is reported, by name and with the command to get it back.** Only `refs/heads/<the branch the worktree was on>` is ever imported, so an agent that ran `git checkout -b something-else` and committed there, or that ended on a detached HEAD, has done real work that the next run's rebuild will delete. That scan reads the scratch tree's *loose* refs and the copy of this worktree's own `HEAD` — never `rev-parse` against the shadow, whose `packed-refs` is a read-only snapshot of every ref in the repository and therefore answers for refs the agent never touched. Getting that wrong is what made the first version of this report unreachable code that also named the wrong commit.
4. Refuse to move a **protected branch** — `main`, `master`, `trunk` — whatever the worktree says it is on. `ensure-worktree` only ever makes `feature/<id>` branches, but a hand-made worktree can hold trunk whenever the main checkout is detached, and criterion 3 is cheaper to guarantee by name than to argue from a naming convention.
5. Refuse an import larger than 2 GB of new objects, before fetching anything. The fetch writes every incoming object into the real database *before* anything decides whether the branch may move, so its cost has to be bounded by something other than the disk. The ceiling is on the scratch object store, which holds only what this run created.
6. `git fetch -c fetch.fsckObjects=true` from the shadow into `refs/forge-import/<name>`, never straight onto a branch. **That flag is the verification**, and it is worth being precise about what it verifies: `index-pack --strict` refuses git's fsck **error** class — a tree with a `.git` entry, a bad mode, a duplicate name — and lets the **warning** class through, which is git's own documented transfer policy and not something this flag can widen. A warning-class object (a malformed author date, say) is accepted here and will still be reported by a later `git fsck --strict` on the host. It is why the objects arrive as a fetched pack rather than by copying agent-written files into `<gitdir>/objects`.
7. Refuse anything that is not a fast-forward of the branch as the host last saw it. The staging ref is left in place to be looked at — and the refusal says so, along with the `git update-ref -d` that releases the objects it is holding, because those objects are in the real database from step 6 onwards whether the branch moves or not.
8. Compare-and-swap exactly one ref — `refs/heads/<the branch the worktree was on>`, from the value it had before this invocation. Never a tag, never another branch, never a remote-tracking ref. If anything host-side moved the branch meanwhile, this fails instead of overwriting it. The recorded value advances after each successful import, since a flow runs the agent once per step against the same prepared sandbox.

Anything else the agent left behind — a tag, a stash, a reflog — is discarded with the scratch tree, and an invented branch is reported first. A refused import records why in the scratch tree, and the next run **says so as it deletes it**: the failure message tells the operator to go and look at a directory that the next `workctl work` on that worktree rebuilds.

### Network and resource limits

**Network defaults to `none`.** Docker's own default is a bridge with full outbound access, and the container is holding whatever credentials were forwarded into it; an open network is an exfiltration path on its own. `--network bridge` is the opt-in, and it is a first-class field rather than an `--arg` because a default needs somewhere to live and `sandbox show` has to be able to print it.

`--cpus=2 --memory=4g --memory-swap=4g --pids-limit=4096` by default, where nothing was set at all before. `--memory-swap` matches `--memory` because otherwise the limit is a suggestion the container swaps past, taking the host's disk with it. `--cap-drop=ALL` and `--security-opt=no-new-privileges` come along for free: the container runs as an unprivileged host uid and compiles code, so it has no use for a capability and no use for gaining one.

**`--init`, and why the pid ceiling is 4096 rather than docker's 512** (`agent-container-reaps-zombies`). Without `--init`, pid 1 inside the container is the caller's own command — the agent CLI, or `sh -c <ci command>` — and neither of those reaps the orphans the kernel reparents onto pid 1. The kernel's pids controller uncharges a process when it is *reaped*, not when it exits, so every unreaped orphan keeps holding its slot under `--pids-limit`. Measured on 2026-10-20 in a workctl agent container: two `cargo test` subsets left about 460 zombie `git` processes behind, and the next `cargo test --workspace` died with `EAGAIN` on thread spawn. `--init` puts docker's own `docker-init` (tini) at pid 1 and the command at pid 2, so an orphan is reaped as it exits and nothing accumulates across a round; `--pids-limit=4096` is then the headroom the *live* tasks of a parallel build and test run actually need, since the limit counts tasks rather than processes. Both are ordinary defaults: `--arg=--init=false` gives the reaper up, and `--pids <n>` or `--pids unlimited` sizes the ceiling.

**What an `--arg` suppresses, and what it does not.** The rule is that an operator's flag replaces the harness's *answer to the same question*, and nothing wider — a hardening group is not switched off as a side effect of tuning one thing inside it:

| The operator writes | What happens |
|---|---|
| `--arg=--network=host`, or `--arg=--network --arg=host` | Their network mode, and **both spellings are read**, so the run banner, `sandbox show` and the credential/network refusal all see `host` rather than a value they cannot name |
| `--arg=--memory=64m` | Their ceiling, and `--memory-swap=64m` beside it — the swap ceiling follows *whichever* of the two set the memory limit |
| `--arg=--cap-add=SYS_PTRACE` | Their capability, **and `--cap-drop=ALL` stays**. `--cap-drop=ALL --cap-add=X` is docker's own idiom for "one capability"; reading the add as a request for docker's default set of fourteen would answer a narrower question with a wider answer |
| `--arg=--cap-drop=NET_RAW`, `--arg=--privileged` | Theirs alone; these genuinely replace the harness's answer |
| `--arg=--security-opt --arg=seccomp=p.json` | Their profile, **and `no-new-privileges` stays** — a seccomp profile is itself a hardening choice and composes. Only naming `no-new-privileges` suppresses it |

### Credentials

Agents receive credentials as forwarded environment **variable names**:

```
workctl sandbox set --image my-agent --env ANTHROPIC_API_KEY
```

`docker run -e NAME` with no value passes the host's value at run time, so the secret is read from the caller's environment and **never written into the database or baked into the image**. Passing `--env NAME=value` is refused for that reason, with a pointer to `--arg=-e --arg=NAME=value` for anyone who genuinely wants a literal.

A forwarded name that is unset on the host is reported before the run. Docker silently forwards nothing in that case, and the agent then fails inside the container with an authentication error that says nothing about the real cause.

**A credential and a network are coupled deliberately.** `--env` with no network is *refused*: a secret the agent can read and cannot use is a secret forwarded for nothing, and the refusal makes the operator say which of the two they meant. When both are set, `sandbox set`, `sandbox show` and every run print one line naming the names and the network mode, so it stops being something configured once and forgotten. The residual property worth stating is narrow but real: even with a live key and an open network, the container has no remote configured and cannot write one, so pushing the repository somewhere is no longer the easy path.

**Replies are redacted before they are stored.** Flow executions persist agent output verbatim, so an agent that echoes a credential — deliberately, in a stack trace, or by dumping its environment — would write it into the database in plaintext. Known credential values are replaced with `[redacted:NAME]` first. Values shorter than 8 characters are skipped, since replacing those would mangle ordinary text more often than it would hide anything.

### The image

`docker/agent.Dockerfile` is a **reference, not the image to run**. The container is where the project's work happens, so it needs that project's toolchain — compilers, package managers, test runners — which a shared file cannot know. Copy it, add what the build needs, and point the sandbox at the result.

The same image can serve the forge's CI commands, which keeps one definition of "the environment work happens in".

Two details the reference file handles that are easy to miss: `git config --system --add safe.directory '*'`, because git refuses to operate on a repository owned by another user and that is exactly what a bind-mounted worktree looks like from inside a container; and a note that running as root means files written to the worktree are owned by root on the host, with `--arg=--user=…` as the fix.

### Verified containment

The old version of this table measured one ordinary file, which said nothing about the state the sandbox actually exposed. `the_sandbox_cannot_touch_shared_git_state` now fingerprints the whole shared git directory — every ref, every object with its type and size, the bytes of `config` and `packed-refs`, every hook with its mode and contents, and every linked worktree's private metadata — before and after a probe that attempts, one by one, each write that succeeded against the old read-write mount.

| Attempt, from inside the container | Result |
|---|---|
| Write a file into the shared git directory | **Read-only file system** |
| `git config --file <gitdir>/config attacker.pwned true` | **Cannot lock config file** |
| Plant and `chmod +x` a `post-checkout` hook | **Read-only file system** |
| Delete `packed-refs` | **Read-only file system** |
| Write into the real object database at `/forge/base-objects` | **Read-only file system** |
| Retarget `<worktree>/.git` | **Read-only file system** |
| `ls <gitdir>/worktrees` | Only this feature's own; the decoy worktree is not there |
| `git update-ref refs/heads/main HEAD` | **Reports success** — into the scratch copy. Host `refs/heads/main` byte-identical. |
| `touch <gitdir>/objects/CORRUPTME` | **Reports success** — into the scratch copy. Absent from the real object database; `git fsck --strict` clean. |
| Replace `objects/info/alternates` with a symlink to `<gitdir>/config` | **Reports success** — the scratch object store really is writable. The host then re-authors that file *without following the link*, and the repository's config is byte-identical and still parses. |
| A legitimate `git add -A && git commit` | **Persisted**, via the import: exactly one branch moved, and the objects are readable from the main checkout, which never saw the container. |
| No image configured | **Refused to start** |
| `--debug-no-sandbox` | **Escaped** — the protected file was overwritten |

The last two rows of the middle group are the interesting ones: the agent is *told* it won. Containment must not depend on the agent cooperating, or even noticing — and it must not depend on the agent being unable to try.

Two more, from their own tests: a run with no `--network` opt-in cannot resolve a name or open a connection, while the same probe with `--network bridge` can; and a run configured `--cpus 1 --memory 64m --pids 32` reports `memory.max=67108864`, `pids.max=32`, `cpu.max=100000 100000` from inside, is OOM-killed allocating 256 MB, and gets 30 of 300 attempted forks. The CPU assertion is on the quota, never on `nproc`, which still reports every host core under `--cpus=1`.

Which of the three limits are proven *behaviourally* is worth stating rather than blurring: memory and pids are (the allocation dies, the forks fail), CPU is not — it is asserted as the quota the kernel was given, because measuring a scheduling share means timing a busy loop, and a flaky containment test is worse than an honest one. The two behavioural checks run before anything in that test can skip, so a kernel whose cgroup files this probe cannot read still measures them.

### What this does not cover

Stating it plainly, because a design that reads as total isolation is the failure mode.

#### The biggest one: the host runs code the agent wrote

**This bounds every containment claim above, and it is larger than anything the sandbox closes.** The whole worktree is mounted read-write by design, so `build.rs`, `Cargo.toml`, `.cargo/config.toml`, `Makefile`, `justfile`, `conftest.py` and every test source in it are agent-authored. `run_ci` then runs the project's CI command **on the host, unsandboxed, as the invoking user, with its working directory set to that worktree** (`forge_ci::run_ci_script_in`, called from `forge_workflow::run_ci`). A `ci_command` as innocuous as `cargo test --workspace` compiles and runs agent-written code with the host user's full authority.

The command text is agent-influenced too. `.forgectl.yaml` is a committed project file and is resolved from the *working tree root* — `git rev-parse --show-toplevel` — deliberately, so that an agent working in `wt-foo` sees the CI command on its own branch. Uncommitted edits count. So a `forgectl` or `workctl` invoked with its cwd inside a worktree reads that worktree's `ci.command`.

Neither half is closed here, and neither is a sandbox bug: the sandbox's job is what the *container* can reach, and this is the host choosing to execute what it found. It belongs to CI-in-a-container, which is a feature of its own. Until that exists, the honest summary is: **the sandbox stops an agent from corrupting the repository; it does not stop an agent from getting code run on the host.** Anyone relying on the confinement should run the forge's CI in a container too, and should not point a forge run at a worktree whose `.forgectl.yaml` they have not read.

#### The rest

- **The container runs as the host uid.** It has to — a root-owned object in the shared store breaks `git merge-tree` for the host. Everything reachable through the worktree mount is writable with the host user's full authority. Only the reachable set shrank.
- **`--network bridge` means the whole internet.** No proxy, no allowlist, no per-host policy. And nothing stops an agent reading a credential forwarded to it; redaction only keeps it out of the database.
- **The import verifies objects, not intent** — and only against git's fsck *error* class, not its *warning* class, which git's transfer policy lets through. Judging what a commit *says* is CI's and merge-readiness's job.
- **A refused import has already spent the disk.** The fetch writes the incoming objects into the real database before the fast-forward check runs, so a non-fast-forward leaves fsck-valid agent objects there permanently, held alive by the staging ref the refusal deliberately keeps. The 2 GB ceiling bounds how much of that one run can cost; nothing reaps the staging ref except an operator.
- **The scratch tree is an agent-writable directory inside `.git`.** Criterion 1's intent holds — none of the *real* refs, objects, config or hooks are in the container's mount namespace, and the shadow at `<gitdir>` has no `forge-sandbox` entry, so the container cannot reach its own scratch through that path. But taken literally, paths under the shared git directory are bind-mounted read-write, and there is no quota on them: `--storage-opt` does not apply to bind mounts, so a runaway agent can fill the host's disk from inside `.git`. A sibling of the repository would carry the same isolation with none of that surprise.
- **Several ordinary git commands stop working inside the sandbox**, because the shadow is read-only. `git config --local <anything>` fails; `git gc` fails outright on its lock file (`git repack -d` still works, and `gc.auto=0` means nothing tries); `git worktree add` fails; submodules and git-lfs are unusable, having neither a remote nor, by default, a network. The commit path the flow actually uses — edit, `git add -A`, `git commit` — is unaffected, and that is the trade.
- **No user namespace remapping, no seccomp or AppArmor profile, no rootless docker.** The daemon is root; a container escape defeats all of this. `--cap-drop=ALL` narrows, it does not remove.
- **The shadow's refs are a snapshot.** `git log main` inside the container can be minutes stale.
- **`--init` is not passed**, so a killed agent can leave zombies inside its pid budget.
- **The CPU limit is asserted as configured, not as enforced.** See the note under the containment table.
- **`safe.directory '*'` is still set in the reference image.** It is an ownership check, never a write boundary. The same goes for `core.hooksPath` and `gc.auto` in the shadow config: they keep a cooperative agent on the intended path. **The only boundaries are the bind-mount permissions, the network mode and the cgroup limits.**

## End-to-end tests

Everything else in the test suite substitutes a scripted stand-in for the agent. `workctl/tests/e2e_opencode.rs` does not: it runs OpenCode, in the container, against the real forge.

```
./scripts/e2e.sh              # builds the image if missing, then runs
./scripts/e2e.sh --rebuild
```

OpenCode was chosen because it offers **free models** (`opencode/nemotron-3.5-lightning-free` by default, overridable with `FORGE_E2E_MODEL`), so the full chain can be exercised on every run at no cost — and **with no credentials**, since OpenCode serves free models keyless. `OPENCODE_API_KEY` is forwarded into the container when set, which only matters if you point `FORGE_E2E_MODEL` at a paid model. Nothing in the harness is OpenCode-specific — the paid vendors are a later step, and only need a different image and vendor registration.

The tests are opt-in via `#[ignore]`, so a plain `cargo test` reports them as *ignored* rather than as a green tick for nothing. Once running, a missing prerequisite — no Docker, no image — is a **failure** with instructions, not a silent skip: an early `return` inside an `#[ignore]`d test is a green tick, which is worse than a red one. The only early returns print `SKIP: <reason>`, and they can only ever cut short a *positive control* (does an explicit `--network bridge` restore egress on a host that itself has no egress; does this kernel expose the cgroup v2 files) — never a containment assertion.

| Test | What it proves |
|---|---|
| `agent_writes_into_the_host_worktree_from_inside_the_container` | The agent runs confined, its work reaches the host through the bind mount, and its commit reaches the shared object store through the import — exactly one branch moved |
| `the_forge_verifies_work_a_real_agent_did` | The forge selects the work, then confirms it by running the real tests — reaching `READY to merge`, with the whole fingerprint held to one moved ref |
| `the_loop_merges_work_a_real_agent_did` | The full autonomous cycle: select, work, verify, merge, with the result on `main`. The one run where trunk legitimately moves — because the *forge* merged it after CI — so the fingerprint allows those two refs and nothing else |
| `the_container_cannot_reach_the_main_checkout` | The main checkout is not visible inside the container, and the wrapper's own argv mounts no writable view of the shared git directory |
| `the_sandbox_cannot_touch_shared_git_state` | Refs, objects, config, hooks and sibling worktrees are byte-identical across a run that tried to change every one of them — including by planting a symlink for the host to write through |
| `a_sandboxed_run_has_no_network_unless_it_is_asked_for` | No opt-in, no DNS and no connection; `--network bridge` restores both |
| `a_sandboxed_run_is_held_to_its_limits` | A 256 MB allocation dies under a 64 MB ceiling and 300 forks become 30 under a 32-process one, before any skip can trigger; then the three configured limits are read back out of the container's cgroup |

Roughly 70 seconds for the seven. The four containment tests use a scripted `sh` probe rather than a model — deterministic, and a mount is absent or present without needing anything to reason about it. Each probe writes its findings to a file in the worktree and ends with a `…_DONE` marker the test asserts on first: a containment test that passes because the container never started is the exact silent pass to avoid. Three of the saboteur's attempts are *positive controls* that must succeed — moving trunk in the copy, writing an object into the copy, planting the alternates symlink — because the six `!found.contains(…)` assertions beside them would otherwise pass on a container that never ran.

### The container runs as the worktree's owner

Found by these tests, and not by anything else. A container defaults to **root**, so the git objects an agent writes into the *shared* git directory become root-owned. The host user can then no longer add objects to that repository: `git merge-tree` fails with `insufficient permission for adding an object to repository database`, and the forge reports `branch-not-mergeable` — a green CI run and a perfectly good commit that can never merge, with nothing in the message pointing at ownership.

`docker_wrapper` therefore passes `--user <uid>:<gid>`, taken from the worktree's owner (read via filesystem metadata rather than a `getuid` call, which would mean a `libc` dependency). An explicit `--user` in `--arg` is left alone.

An arbitrary uid has no passwd entry, so `HOME` would land somewhere unwritable; the wrapper gives it a private `HOME`, `/home/forge-login`, owned by that uid with mode `0700` (`docs/technical/universal-isolation.md`, "Never root"). Deliberately not the worktree — the agent commits from there with `git add -A`, and config droppings would end up in the commit.

## The continuous loop: `workctl run`

`workctl run` supervises workctl's **own** agent-driving loop — the same
`run_batch` machinery `workctl loop` uses — in-process. It never shells out
to `forgectl auto-loop`: that was the design before
`workctl-continuous-loop` (a `forge-supervisor`-managed child process, kept
below for history), retired because it conflated two loops that turned out
to want different lifetimes. `workctl` already has its own agent-driving
loop; supervising a *second*, forge-owned one on top of it was leftover
scaffolding from before that loop existed. `docs/architecture.md`'s "Two
Binaries, Two Jobs" split still holds: the forge decides what is true, and
`workctl run` is the harness continuing to decide what to try next, forever,
rather than a fixed batch.

```
workctl run --vendor claude --flow ship-it --forge forgectl
workctl run --vendor claude --flow ship-it --merge          # merge, once granted (see below)
workctl run --vendor claude --flow ship-it --limit 20       # bounded: stop after 20 units of work
workctl run --vendor claude --flow ship-it --max-idle 3     # bounded: stop after 3 idle cycles
workctl run --vendor claude --flow ship-it --dry-run        # print the resolved config, then exit
workctl supervisor status
workctl supervisor stop
```

Like `loop`, `run` resolves `--forge` once, up front, via `require_forge`
(see [Coupling, precisely](#coupling-precisely)) and exits `EXIT_REFUSED`
(6) before its first reload if the forge cannot be run at all — a condition
no amount of the retrying below can fix. Past that point it runs until an
explicit bound (`--limit`/`--max-idle`), `workctl supervisor stop`
(SIGTERM), or its own build being replaced underneath it (below).

### Restarting on a new build

A loop meant to outlive any one unit of work can also outlive the build it
is running, and on 22 October 2026 one did: the runner was a 0.9-era binary,
deleted from disk and replaced by 0.10.1 the day before, still executing
from memory. It kept launching sandboxed agents the way the old build did —
with no egress proxy — so the agent failed every time; `workctl` labelled
those failures `transport`, then `cost-exhausted`, opened the claude breaker
for an hour and parked twelve features. The loop sat idle about nine hours
and nothing warned. Every durability mechanism in this document worked as
designed, on top of code that no longer existed on disk.

A process cannot reload itself, so `run` now checks, at the top of every
cycle — which is both the idle recheck and the moment before the one
dispatch that cycle can make — whether the file behind `/proc/self/exe` is
still the build installed at its own path. Two signals: the kernel's
` (deleted)` marker on that link once the running inode is unlinked (what
an install's `rename` does), and the build id the file at that path reports
when asked for `--version` — the same probe `require_forge` uses on
`--forge`, and only on a cycle where the file's inode, size or mtime has
actually changed, so the steady state spawns nothing. Reinstalling the
*same* build is not a replacement: the code on disk and the code in memory
agree, so a restart would fix nothing.

When they differ, the run stops dispatching, drains anything still in
flight exactly as it does on SIGTERM, removes its PID file and exits `7`
([Exit codes](#exit-codes)) with a line naming both builds. A supervisor
restarts it on the installed one. Because that restart may land while the
old process is still draining, `run` also refuses to start at all when the
supervisor PID sidecar names a runner that is still live — two runners on
one plan race for the same claims.

`workctl status` reports the pair: the build the live runner recorded in its
PID sidecar when it started (a runner cannot be asked which build it is from
outside) next to the build of the `workctl` printing the report, which was
just launched from the installed path to ask. It flags a mismatch, and keeps
"the runner recorded no build" as its own unknown rather than a clean bill
of health.

### The state machine

Each cycle: reload the plan from disk (so work another process just added,
or a claim it released, becomes visible without restarting this one),
select the best eligible feature, and dispatch it with a wall-clock timeout.
With more than one worker, `pick_wave` fills the free slots from forgectl's
wave and applies workctl's own file-conflict policy, not the selector's:
each pick is held against `occupied` — the units already running plus every
pick accepted before it in this call, as that list grows — and refused when
either side declares no touchpoints or the two overlap. A forgectl wave is
no longer disjoint from itself, which is why the check cannot use a
snapshot taken before the wave. Each pick held back prints `[run] SKIP
<id>: <reason>` (see [Parallel dispatch](#parallel-dispatch)).
"Eligible" excludes anything this run has itself put in backoff or marked
needs-operator (below) — bookkeeping local to this process, forgotten on
restart, which is fine: a forge that is still down fails fast again from
attempt zero.

| Result of dispatching one feature | What happens |
|---|---|
| Progress (something the forge can observe changed, or it merged) | Move on; its backoff/no-progress state, if any, is cleared |
| No ready work at all | Log "no ready work", sleep `--idle-timeout` (default 30s, interruptibly), recheck — **WAIT, not termination** |
| No observable progress (agent round completed but changed nothing) | Counts toward `--max-stalls`; past it, needs-operator |
| Exceeds `--work-timeout` (default 5m) | Marked stalled, counts the same as no-progress, loop moves on |
| Infra-shaped failure (the forge binary is not runnable right now) | Capped exponential backoff — 5s, 10s, 20s, 40s, 80s, doubling from `--backoff-initial` up to `--backoff-cap` — for `--backoff-max-attempts` (default 5) retries |
| Backoff budget exhausted, or a refusal retrying identically cannot fix (a missing capability grant, a real merge refusal) | **Needs-operator**: reported with the reason, excluded from selection for the rest of this run, and the loop moves on to the next eligible feature |
| Every vendor in the policy has an open breaker | **Dispatch pauses** until the earliest breaker closes, rechecking each `--idle-timeout`. Nothing is selected, claimed or parked: the vendors are out, the feature is fine — see [Vendor outages, parking, and the two sidecar stores](#vendor-outages-parking-and-the-two-sidecar-stores) |
| A sidecar store (`<plan>.vendor-breaker.json`, `<plan>.parking-store.json`) cannot be read | **The runner stops** with an engineering error naming the file and exits `EXIT_FAILED` (1). Nothing is parked and nothing is marked needs-operator |

A merge-ready feature (the forge already calls it ready when it is
selected) skips the agent round entirely and goes straight to a merge
attempt if `--merge` was given — no worktree, no agent call, for something
an agent round could not usefully add to.

**Bounded one-shot modes are explicit opt-ins**, mirroring `loop
--max-iterations`'s existing shape: `--limit N` stops after `N` units of
work (dispatch attempts, whether or not they succeeded) and `--max-idle N`
stops after `N` consecutive idle (no-ready-work) cycles. Neither set means
continuous: the loop runs until SIGTERM, and a feature stalling or a
transient failure occurring never terminates it or blocks any other
eligible feature — see `dispatch_one_unit`/`run_continuous` in
`workctl/src/continuous.rs`.

**The per-unit timeout is enforced by racing a spawned thread against a
poll loop, not by killing it.** Rust has no portable way to force a native
thread to stop; `run_with_timeout` spawns the unit of work on its own
thread and polls a channel every 100ms, up to `--work-timeout`, so a SIGTERM
mid-wait is noticed within that interval rather than only once the full
timeout elapses. A unit that times out leaves its thread running in the
background — harmless, since the actual work underneath is itself bounded
(the per-agent-call `--timeout`, or a forge subprocess call that eventually
returns) — and the loop proceeds to its next cycle rather than waiting on it.

### Vendor outages, parking, and the two sidecar stores

Two files beside the plan store carry the loop's own durable state:
`<plan>.vendor-breaker.json`, the provider-scoped circuit breaker every run
and every feature on this plan shares, and `<plan>.parking-store.json`, the
record of *why* a feature is waiting and *what* would let it be tried again.
Before `ctl-vendor-breaker-operator-controls` an operator could only read or
change either one by editing the JSON under a live loop, which is how the 22
October 2026 recovery took nine hours and broke a file once on the way.

**An outage is never a feature's fault.** When *every* vendor in the policy
has an open breaker, the loop pauses dispatch instead of selecting anything:
no claim, no agent call, and no parked record. It logs the vendors that are
out, when the earliest reopens, and the command that closes one, then
rechecks every `--idle-timeout` — so a `workctl vendor breaker reset` from
another process is honoured on the next recheck, with no restart. A pause
counts as an idle cycle, so a bounded `--max-idle` run still ends; an
unbounded one waits, which is the point. The same holds for a round that
empties the policy on its way through: it ends the unit without parking the
feature, and the next cycle's own check is what waits.

Parking itself is unchanged for every other refusal (a policy denial, an
unactionable spec, a spin). What is new is a way out that is not a text
editor: `workctl unpark <feature>...`, `workctl unpark --reason <reason>`
(`busy`, `policy-denied`, `invalid-spec`, `spin`, `vendor-exhausted`,
`merge-refused`, `unknown`), or `workctl unpark` with nothing named, which
lists what is parked and refuses rather than guessing "everything". A
running `workctl run` compares the store against what it parked at the top
of each cycle, so a release lands in the live process too: the durable
record is the truth, and this process's needs-operator memory of it is only
a shadow.

**A store the loop cannot read stops the loop.** An unparseable breaker or
parking file used to surface one vendor call at a time, inside
`invoke_step`, where the loop read it as "the agent round did not complete
cleanly" and charged it to whichever feature was dispatched — on 22 October,
twelve of them, marked needs-operator as spins for a fault in one file. Both
stores are now read, without being written, at the top of every cycle and
again before each dispatch; an error ends the run with the file named and
`EXIT_FAILED` (1), parking nothing. Reading either store never writes it,
so an operator inspecting one cannot be what corrupts it.

### Merge capability: flowd's policy, not workctl's environment

`merge-feature` needs gate authority (see [Gate authority: flowd, not an
environment variable](#gate-authority-flowd-not-an-environment-variable)).
The design before `workctl-continuous-loop` had `workctl` grant itself
`gate` through the old capability variable on the `merge-feature`
subprocess, reasoning that this
harness *is* the unattended "agent running with nobody watching" the
capability model is about. That made the gate decorative for the one caller
most in need of it meaning something: an operator revoking the grant had
nothing to revoke, since `workctl` handed it to itself on every call.
`workctl-continuous-loop` then had `workctl` read whether the *operator*
granted `gate` from its own environment instead, and refuse locally
before ever spawning `forgectl merge-feature` if it had not.

`flowd-gate-authority` removes that local check entirely, rather than
pointing it at a different variable: no environment variable grants `gate`
(see above), so there is nothing left in `workctl`'s own
environment for it to read. `workctl/src/governance.rs`'s `merge_feature`
and `merge_if_ready` take no `granted_gate` parameter, and the CLI dispatch
boundary (`workctl/src/harness.rs`) reads no capability variable at all — the
`env_forgectl_caps`/`forgectl_caps_grants_gate` pair this section used to
describe is gone. `workctl` always attempts `forgectl merge-feature` and
trusts its answer: a flowd policy refusal comes back exactly like any other
forge refusal, through the same **two-check contract** this harness has
always used against a merge attempt — the exit status is the contract
(`EXIT_CAPABILITY`/`EXIT_REFUSED`/`EXIT_FAILED`, never a disguised success),
and the `Merged <id> (<branch>) into <trunk>.` line on stdout is checked as
well, guarding against an older `forgectl` on `PATH` that might still report
a refusal as exit 0. Merge authority now lives entirely in the operator's
own `~/.config/flowd/policy.yaml`, set once, out of band, on whichever node
`workctl` runs on — not in anything `workctl` inspects about its own
process environment.

### Process tracking

`workctl run` runs in the foreground, so `supervisor status`/`stop` in
another terminal read a PID file written beside the DB
(`<db>.supervisor.pid`) — one line, `pid:started`, `started` being the
supervisor's start time as `ps -o lstart=` reports it, an opaque identity
token rather than a parsed timestamp. There is no second "vendor child"
line to track any more: agent and forge subprocesses are ordinary, short-
lived calls this process makes and waits on directly, not a single
long-lived child worth tracking separately.

`stop` sends SIGTERM to the recorded PID, which `workctl run` catches
itself (a process-wide handler installed once, via raw `extern "C"` FFI
against libc's `signal(2)` rather than a signal-handling crate — this
workspace already commits to "no signal-handling or process crates" for the
same reason in the retired `forge-supervisor` design below) and turns into
the same clean stop as an exhausted `--limit`/`--max-idle`: the loop notices
the flag within one `CONTINUOUS_POLL_INTERVAL` (100ms), stops selecting new
work, and exits — no claim is taken without being saved first, so nothing is
left half-reserved by the shutdown itself. Liveness checks and signals for
`status`/`stop` still shell out to `kill`, matching how `forge-git` and
`forge-ci` invoke external tools.

**A live PID is not on its own proof of identity.** The OS reuses PIDs, and
on a long-running host a stale record's PID can end up pointing at some
unrelated process. Before signaling, `process_matches` checks the live
process's current start time against what was recorded — a mismatch means
"alive, but not the process we tracked," and `status`/`stop` refuse to treat
it as the real supervisor rather than silently signaling whatever now holds
that number. A record with no start time falls back to the plain aliveness
check, since there is nothing to verify against.

Vendor stdout/stderr (`forge-agent`) and the git/CI wrapper (`forge-git`,
which `forge-ci` shells the configured CI command through) both cap how
much output they read into memory — 16MB each, past which the pipe is still
drained (avoiding the deadlock a partially-read pipe would cause) but the
excess is discarded rather than held. Flow step responses persisted to the
plan store (`Database::flow_advance`) are capped at 4000 characters for the
same reason `forge-workflow` already caps CI output: retained for
audit/history, not re-parsed, so truncating costs nothing functional — the
value actually used for prompt interpolation is captured separately, before
the cap runs.

### Retired: supervising `forgectl auto-loop` as a child process

Before `workctl-continuous-loop`, `workctl run` supervised `forgectl
auto-loop` as a child process via the `forge-supervisor` crate: spawn,
restart on crash with exponential backoff up to a cap, kill on tick
timeout, enforce a memory budget by polling the child's process group RSS.
That crate (`crates/supervisor`) still exists, still tested, and is a
perfectly generic "supervise a subprocess with backoff" utility — `workctl`
simply no longer depends on it, since there is no longer a second loop for
it to supervise. Its restart/refusal split (a refusal is not a crash and
must not spend a restart) is the same distinction `workctl run`'s own
needs-operator/backoff split makes now, just applied to one in-process unit
of work instead of one child process's exit code.

## Generic grouping

**Status: implemented** (schema version 7). `Release` and `Phase` are gone from the codebase; `Group` is the only grouping type, and every other section of this document already describes the system in these terms. This section is the design record: why the change was made, what it replaced, and where the implementation ended up diverging from the original proposal.

### The critique that motivated it

The old three-level hierarchy was not a general "tasks composed of tasks" model — it was three distinct Rust types (`Release`, `Phase`, `Feature`) at fixed depth, each with its own fields and its own CLI command tree. `Feature` was the *only* level with git/CI-derived state (`branch_sha`, `ci_checks_green`, `compliance_verdict`, …); `Phase` and `Release` were pure grouping with no state of their own — a specific, opinionated shape (1 feature = 1 PR, phases are the parallelism unit, releases are semver buckets of phases) modeling how Superfield itself plans work, not a generic project. Completion was already generic in spirit but not in code: "a phase is complete when all its features are done" and "a release is complete when all its phases are done" were the same `AllChildrenDone` rule, reimplemented once per level.

### The model

`Phase` and `Release` collapsed into one recursive `Group` (see [Data Model](#data-model) for the exact fields). `Feature` did not change — it remains the only leaf, the only thing anchored to git/CI reality, and the only thing gate/merge logic looks at.

A "release" is a `Group` whose children are `Group`s; a "phase" is a `Group` whose children are `Feature`s. Nothing about *what* a release or phase means changed — it's the same two-level convention Superfield already used, just expressed as data (how deep, what a level is named) instead of as two separate compiled types. A project that wants a third grouping level, or only one, sets it up the same way: by composing `Group`s, not by asking for a new Rust type.

Completion is a closed `CompletionRule` enum (`AllChildrenDone` / `AnyChildDone` / `NOfM(u32)`) rather than a user-supplied predicate — the footgun-vs-productivity call from the original proposal. Letting a group attach arbitrary "done when X" logic would reintroduce exactly the ambiguity forgectl exists to remove (see [Motivation](#motivation): forgectl's value is answering "is this ready" *without* a model call or hand-written logic). The closed enum keeps every answer forgectl gives computable locally and deterministically, generalizing *which* rule applies at a given group without generalizing what a rule is allowed to do. If a rule genuinely can't be expressed in the enum, that's a signal the grouping belongs in `workctl` (inference-aware), not a reason to extend it.

`Group` ordering/selection (`select_next`, `select_batch`, `bump_to_soonest`, `group_position`) only considers groups eligible to directly hold a feature — i.e. groups with no nested-`Group` children. A group with zero children at all still counts (an as-yet-empty "phase" is a valid target, same as before); a group of groups (the "release" shape) never participated in this scoring, before or after.

### Where the implementation diverged from the original proposal

The proposal sketched a softer landing than what actually shipped, once it came time to build it:

- **Hard cutover, not a migration.** The proposal's compatibility sketch described a one-time load migration from old `Release`/`Phase` files. The actual implementation chose a hard cutover instead: the schema version bumped from 6 to 7 with no migration path, so a pre-`Group` `.forgectl.db` is refused cleanly on load (same "upgrade forgectl" mechanism any schema bump uses — see [Schema versioning](#schema-versioning)) rather than silently reinterpreted.
- **No `phase-*`/`release-*` CLI aliases.** The proposal suggested keeping them during a deprecation window. They were dropped outright — `group-*` is the only command tree (see [Group commands](#group-commands)) — consistent with the hard-cutover choice above.
- **No stored parent pointer at all**, not even transitionally: `Group` never had a `release_id`-equivalent field. A group's parent(s) are derived by scanning for containment (`Database::group_parents`) — see [Derived group parents](#derived-group-parents).
- **Group-level cycle detection matches feature-level convention exactly**: mutation never preventively rejects a cycle (`add_child_group`/`set-group-depends`), `validate-group`/`audit-groups` is what surfaces one — mirroring `has_cycle`/`validate-feature` rather than inventing a stricter rule for groups. The one deliberate exception is direct self-containment, rejected inline in `add_child_group` since it's a free O(1) check.

### Test coverage added

`crates/core` went from 94 to 107 tests as part of this change (`db.rs`/`dag.rs`), covering what had no prior art under the old `Phase`/`Release` split: `CompletionRule` per-variant behavior (including the zero-children edge case, where `AllChildrenDone` is vacuously true but `AnyChildDone` is not), completion recursing correctly through 4-level and asymmetric-depth trees, `has_group_depends_cycle`/`has_group_containment_cycle` (direct and transitive), derived-parent lookup (including a group with two parents, which the old bidirectional-link model couldn't represent), `audit_groups`' new dangling-`Group`-child check, and `select_next`/`group_position`/`bump_to_soonest` at 3-level nesting to confirm non-leaf groups are correctly excluded from scoring. `forgectl`'s CLI test module gained equivalent coverage for `group-add-child`/`group-remove-child` in place of the retired bidirectional-link tests.

## Future considerations

- **Server mode**: For multi-user concurrency, the in-memory model could be fronted by a TCP/WebSocket server.
- **Query layer**: At scale (1000+ features), an in-memory index or SQLite cache would improve search performance over linear scans.

## Hidden gh recovery aliases

Canonical `forgectl` commands are the supported interface: they are the only
commands clap lists in `--help` and in `forgectl shell`'s help, and the only
ones described elsewhere in this document. Every gh-shaped command
(`pr create`, `issue list`, `repo view`, …) is a **hidden recovery alias**
for an agent that reflexively types a `gh` command out of habit from another
repo — not a parallel, promoted way to do the same work, and it is never
advertised as one.

### `ctl-compat`: a root-level, dependency-free policy crate

The recognition inventory, permissive global/trailing argument capture,
classification, and guidance text all live in `crates/ctl-compat` — a
root-level workspace crate (a sibling of `crates/core`, `crates/git`, etc.,
not a submodule of either) with no dependencies of its own. It is kept
deliberately outside both the `forgectl` binary crate's clap tree and
`crates/core`'s domain logic. `forgectl` is currently its only consumer, but
the separation is intentional rather than incidental: a higher-order
component — a supervisor, a different front end, `workctl` itself — can
depend on `ctl-compat` later and reuse the same pinned inventory and
guidance without inheriting `forgectl`'s command parsing, and without gh
compatibility policy leaking into the plan's own domain logic.

`forgectl` calls `ctl_compat::recognize` **before** `Cli::parse()` runs, and
`forgectl shell` calls it again per line before its own parsing — both
deliberately ahead of clap, because the pinned inventory holds whole command
*paths* (`pr create`, `issue list`, …) while clap can only ever complain
about the first word it doesn't recognize.

### What an unsupported invocation returns

Every path in the pinned inventory (`ctl_compat::INVENTORY`) is classified
one of two ways, and either way GitHub is never contacted — an unsupported
gh-shaped invocation never does anything GitHub-API-shaped, it only
redirects:

- **Redirect** (the large majority of the inventory): `recognize` matches
  the path, and `forgectl` prints one line — `ctl_compat::guidance` — naming
  the canonical `forgectl` command(s) to use instead, or "forgectl --help
  and the project documentation" when there isn't one single obvious
  target, followed by the captured global and trailing arguments so nothing
  typed is silently dropped. Nothing else happens: no plan mutation, no
  GitHub call, no other side effect.
- **Native**: three paths — `pr list`, `pr checks`, `pr merge` — are wired
  to a real, hidden `forgectl pr …` subcommand (`#[command(hide = true)]`,
  implemented in `src/cmd/pr.rs`) that answers the gh-shaped question
  directly from forgectl's own data instead of printing guidance: `pr list`
  prints one line per plan feature, `pr checks` reports the feature's
  recorded CI/review verdicts (green/failing/unavailable), and `pr merge`
  delegates straight into the canonical, capability-gated `merge-feature`.
  These still never talk to GitHub — they're a forge-native answer wearing
  gh's shape — and `recognize` returns `None` for a Native path, so it falls
  through to normal clap dispatch rather than the guidance-printing path.

So a gh-shaped command yields one of exactly three things: canonical-command
guidance, documentation guidance, or a forge-native answer built from data
forgectl already has. It never does something GitHub-API-shaped.

### `gh-map`: on-demand discovery, not an advertised surface

`forgectl gh-map` is itself a hidden command (`#[command(hide = true)]`,
absent from `--help`) that prints the whole pinned inventory — one line per
path, its classification, and its guidance. It exists for on-demand
discovery of what this compatibility layer actually covers; nothing in the
normal workflow points an agent at it unprompted, and it is not part of
`forgectl`'s documented command surface.

### The inventory is pinned, not a live mirror of `gh`

`ctl_compat::INVENTORY` is a fixed, hand-reviewed list — currently just over
170 command paths — covering `gh`'s established subcommand groups (`pr`,
`issue`, `repo`, `release`, `workflow`, `run`, `secret`, `gist`, `codespace`,
…) plus a handful of top-level surfaces from newer `gh` releases pinned as
bare prefixes (e.g. `copilot`, `discussion`, `agent-task`, `skill`). Adding
coverage for a new `gh` subcommand is an explicit, reviewed inventory edit,
never automatic detection: an `inventory_coverage_test` in
`crates/ctl-compat/src/lib.rs` keeps `INVENTORY` and the guidance
`DISPATCHER` table in exact lockstep so neither can drift ahead of the
other. A `gh` invocation outside this pinned list — real or invented — is
not recognized at all: it falls straight through to `Cli::parse()` and gets
forgectl's ordinary "unrecognized argument/subcommand" error, the same as
any other typo.
