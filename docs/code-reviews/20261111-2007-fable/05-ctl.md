# ctl, CI gates and the loop

Baseline: `d7a479d2`, 11 November 2026. Read-only review. No build, no test run, no plan change.

Scope: `ctl/src`, `ctl/workctl`, `ctl/crates/*`, `crates/contextctl`, `ci/`, `scripts/ci-gates.sh`, `.forgectl.yaml`.

## Verdict

1. The planner works. The gate around it does not hold: a hand-run gate can pass with zero tests of the change (CTL-N-3), and the `gate` capability can be granted by the caller to itself (CTL-N-5).
2. The plan reports 0 open features of 1206. That is a planning gap, not a finished product. No open feature covers the Stage 4 exit or the loop's resume conditions.
3. About a quarter of ctl's lines are on the planner path. The rest is paused. flowd is the exception: `adopt-merged` still starts it on every call (CTL-N-6).
4. The protocol surface is too wide for what runs. Two gate transports carry one decision. One carrier has no caller. Five declared RPCs answer "unsupported".
5. The fix for the idle compile store (RES-01) broke ctl's own rule that a job cannot write a store a host build reads (CTL-N-1).

## Strategic goals grading

Grades: **proven** means exercised on this host with evidence I read. **unproven** means the code exists with no evidence of a real run. **stub** means the code answers without doing the work. **absent** means no code or no record.

| Goal (source)                                                                                  | Grade                         | Evidence                                                                                                                                                                                                                                                                                                                                                        |
| ---------------------------------------------------------------------------------------------- | ----------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| forgectl is the plan of record (strategy section 4, "One plan")                                | proven                        | 1206 features in one store. `forgectl show --json` answers in under a second. The store design is sound (`ctl/crates/core/src/plan/mod.rs:10-60`).                                                                                                                                                                                                              |
| The plan says what is left (strategy section 5)                                                | absent                        | `forgectl show --all --json`: 1146 merged, 60 wontfix, 0 open, 74 of 74 groups complete. Strategy Stage 4 item 1 still says "The signed receipt and the protected install remain". The postmortem's seven resume conditions "are not a plan". No open feature holds either. Groups `stage-5-hosting-ui` and `stage-6-expert-model` hold 4 merged features each. |
| Planner only: the repository does not run flowd (strategy section 4)                           | false as written              | CTL-N-6. A flowd process started at 19:48 on 11 November was running during this review. The gate audit ledger holds 363 `adopt-merged` lines.                                                                                                                                                                                                                  |
| Gates run by hand prove the change (strategy section 4, "What CI evidence covers")             | unproven                      | CTL-N-3 and CTL-N-4. The plan stores no result for a hand run: `forgectl show-feature melt-flow-items-reply-per-item-usage` prints `CI: green=false collected=0 executed=0 skipped=0 (sha=none)` for a feature merged on 11 November.                                                                                                                           |
| Advisory evidence is honest (strategy section 4)                                               | honest label, empty record    | The label "advisory" is true. The record is weaker than the label says. `adopt-merged` accepts any commit on trunk when the feature has no local branch (`ctl/src/cmd/feature.rs:1128-1131`, `ctl/crates/core/src/adopt.rs:127-137`). `--ci-exit` is a number the caller types (`adopt.rs:144-149`). The receipt key is a file the developer owns.              |
| A change runs the smallest set of tests that covers it (strategy, "Package-scoped merge runs") | built, with two escapes       | CTL-N-3 (uncommitted work) and CTL-N-4 (tests that read another package's files).                                                                                                                                                                                                                                                                               |
| A check runs once per input fingerprint (strategy, "Per-check evidence carry-forward")         | stub                          | The code is shadow only by design. `.forgectl.yaml` has no `ci.evidence_reuse` key, so the mode is `off`. Nothing is reused and nothing is sampled.                                                                                                                                                                                                             |
| M5: `forgectl` plan and gates                                                                  | plan proven, gates stub       | For `adopt-merged`, `set-ci`, `set-default-branch`, `import` and a no-push merge, flowd answers "done" and the caller writes the plan (`ctl/crates/flowd/src/gate.rs:140-155`). CTL-N-5.                                                                                                                                                                        |
| M5: flowd v2 served for real (Stage 4 item 1)                                                  | unproven                      | 10 of 15 `Flowd` RPCs do work. 5 return `unimplemented` (`ctl/crates/flowd-proto-grpc/src/lib.rs:931`, `:1088`, `:1095`, `:1231`, `:1238`). This host runs the v1 socket with uid authority (flowd's own start line says so). The v2 gate path has an authority defect (CTL-N-7).                                                                               |
| M5: signed receipts                                                                            | unproven                      | The key loads (`flowd: receipt key rk-95684de50531fcee ... loaded`). It sits in `~/.config/flowd/receipt.key`, mode 0600, owned by the developer. Any developer-uid process can sign.                                                                                                                                                                           |
| M5: protected conditional push                                                                 | unproven                      | `~/.config/flowd/push-key` is 0 bytes. The audit ledger's last merge line says "this node has no push: section configured". No push has gone through flowd here.                                                                                                                                                                                                |
| M5: separate-uid install                                                                       | unproven                      | `protected-install-profile` is merged in the plan. This host runs flowd as the developer. The tests that cover the install read `ctl/scripts` at run time and can be skipped by the selector (CTL-N-4).                                                                                                                                                         |
| M5 exit: green result tied to exact SHA and workflow digest                                    | unproven on flowd, absent now | `runs.jsonl` lines carry `sha` and `workflow_hash` for `run-ci`. That command is paused. The live path records `sha=none`.                                                                                                                                                                                                                                      |
| M5 exit: stale or replayed claims rejected                                                     | unproven                      | The authority stores idempotency keys. The v2 gate handler ignores the "replayed" answer (CTL-N-8).                                                                                                                                                                                                                                                             |
| M5: stand-alone CI product path                                                                | absent                        | No open feature. I found no entry point that a tenant could call.                                                                                                                                                                                                                                                                                               |
| The loop: `workctl` takes a feature from claim to merge unattended (strategy section 1)        | paused                        | Owner decision of 30 October 2026. `ctl/workctl` is 44,756 lines with no live caller.                                                                                                                                                                                                                                                                           |

### Live code against paused code

Line counts include tests. They come from `find ... | wc -l` over `.rs`, `.sh` and `.proto` files.

| Part                                                                                                | Lines   | State under planner only                                           |
| --------------------------------------------------------------------------------------------------- | ------- | ------------------------------------------------------------------ |
| `ctl/src`, `crates/core`, `crates/git`, `crates/rustc-cache`, `crates/uds`, `crates/ctl-compat`     | 95,458  | Live.                                                              |
| `crates/flowd`, `crates/flowd-protocol`                                                             | 72,468  | Meant to be paused. Live in fact through `adopt-merged` (CTL-N-6). |
| `ctl/workctl`, `crates/agent`, `crates/sandbox`, `crates/workflow`, `crates/ci`, `crates/eval`      | 112,506 | Paused.                                                            |
| `crates/flowd-proto-grpc`, `crates/flowd-client`, `crates/flowd-authority`, `crates/flowd-watchdog` | 31,516  | No live caller. This host is configured for v1.                    |
| `crates/flowd-proto-http`                                                                           | 469     | Dead. Excluded from the workspace.                                 |
| `crates/contextctl` and its two ctl crates                                                          | 46,875  | Paused with flowd's context service.                               |

About 26% of the 362,000 lines serve the planner. The forgectl binary still links the paused crates (`ctl/Cargo.toml`), so every planner build compiles them.

## Protocol simplicity

### Inventory

| Mechanism                           | Shape                                                                                                             | Live caller under planner only                                  |
| ----------------------------------- | ----------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------- |
| flowd v1 socket                     | 4-byte length, JSON frame, 9 request kinds (`ctl/crates/flowd/src/server.rs:506-714`), version 1                  | Yes. `adopt-merged` sends `gate`.                               |
| flowd v2 gRPC                       | 3 services, 24 RPCs, 74 messages, 5 enums (`ctl/crates/flowd-proto-grpc/proto/flowd.proto`), TLS and bearer token | No.                                                             |
| flowd v2 HTTP prototype             | axum carrier, 469 lines, own in-memory store (`ctl/crates/flowd-proto-http/src/lib.rs:19`)                        | No. Two tests exist only to prove nobody depends on it.         |
| flowd watchdog                      | Own process, own unix socket                                                                                      | No.                                                             |
| Docker API proxy                    | HTTP/1.1 on a per-run unix socket                                                                                 | No. Needs `run-ci`.                                             |
| Egress                              | CONNECT proxy in `forge-sandbox`, policy proxies and a relay in flowd                                             | The self-provisioned proxy starts with every flowd spawn.       |
| Descriptor transport                | Length frame with a passed file descriptor (`ctl/crates/uds/src/lib.rs:36`)                                       | No.                                                             |
| Native wire to fastenv              | `WIRE_VERSION` 1 (`ctl/crates/sandbox/src/native_wire.rs:45`)                                                     | No.                                                             |
| Plan store                          | YAML file per entity in a git repository, two JSON sidecars, one write lock, a merge driver                       | Yes.                                                            |
| Claims, leases, claim owner, roster | Records in the plan store, node keys over ssh                                                                     | Single node. The multi-node half has no peer (`peers: []`).     |
| Ledgers                             | `runs.jsonl`, `gate-audit.jsonl`, `build-outputs.jsonl`, the compile store's `events.log`                         | `gate-audit.jsonl` and `build-outputs.jsonl` are written today. |

Three version constants hold the value 1 with no shared definition: `forge_core::protocol::PROTOCOL_VERSION` (`ctl/crates/core/src/protocol.rs:71`), `bound::wire::PROTOCOL_VERSION` (`ctl/crates/core/src/bound.rs:226`), and `WIRE_VERSION`. `.forgectl.yaml` adds `format_version` and `forge_protocol_version`.

### Duplicate mechanisms

- **Two gate transports, one decision.** The v2 handler builds a v1 `GateRequest` with `protocol: 1` and calls the v1 resolver (`ctl/crates/flowd/src/gate.rs:931-1014`). v2 adds a session token in front. It then throws the session away (CTL-N-7). The v1 uid check and the v2 session check never meet.
- **Two prototype operation stores.** `flowd-proto-grpc/src/lib.rs:52` and `flowd-proto-http/src/lib.rs:19` both say "In-memory operation store for the prototype". The durable store in `flowd-authority` is the real one.
- **Two selectors of inputs.** The package selector walks Cargo edges. The carry-forward fingerprint walks the same edges and also flags run-time reads. Only the weaker one gates (CTL-N-4).
- **Two delete paths with different care.** `build_cleanup` canonicalises and refuses symlinks (`ctl/crates/core/src/build_cleanup.rs:339-349`). `build_output::release` does neither (CTL-N-9).

### What can go without losing a guarantee

1. Delete `ctl/crates/flowd-proto-http`. It is excluded at `Cargo.toml:59`. Its only references are tests that assert its absence from dependency trees.
2. Delete the five RPCs that answer `unimplemented`: `PreviewRun`, `GetOperation`, `LookupRequest`, `CancelOperation`, `RenewOperationLease`. Delete the spec-carrying branch of `SubmitRun`, which also answers `unimplemented` (`lib.rs:1023`). Their messages go with them.
3. Stop sending the caller-writes gate commands to flowd. For `adopt-merged`, `set-ci`, `set-default-branch` and `import`, flowd checks a uid the caller already owns and writes one audit line. The plan's own git history records the same change. This removes flowd from the planner path and closes CTL-N-6.
4. Pick one gate authority. Either v2 carries the session into the policy check, or v1 stays and v2's `PerformGate` goes.
5. Merge the two `PROTOCOL_VERSION` constants.

### Plan store format, concurrency and durability

The store is the best-documented part of ctl. One advisory `flock` covers a save. A per-entity compare at read time and again before the rename refuses a contested write. Each file is written to a temporary, synced, and renamed (`ctl/crates/core/src/plan/yaml.rs:1251`, `:1265`). The module says plainly what it does not cover: readers take no lock, and hand edits are not excluded.

Two gaps remain. The parent directory is not synced after the rename, so a power loss can lose the newest rename. The git commit that follows limits the damage. The second gap is the build output ledger, which uses none of this (CTL-N-10).

The strategy's line "Three open durability bugs in `ctl.plan`" (section 2 table) is the 30 September baseline. `ctl.plan` was archived on 22 October. I could not match the three bugs to feature ids. The plan lists `db-concurrency-locking` and `migrate-off-bincode` as wontfix, which fits a store that was replaced. The line should be removed or given ids.

## Security findings

Findings are new at this revision. Severity: P1 breaks a stated guarantee on a live or next-step path. P2 is narrower or sits behind a paused capability. P3 is hygiene.

### Hand-run gates write the store that host builds read (CTL-N-1)

**P1. CONFIRMED.**

- `AGENTS.md:36-40` mounts `$HOME/.cache/forge-rustc-cache` read-write into the CI container and sets it as `FORGE_RUSTC_CACHE_DIR`.
- `docs/engineering-strategy.md:572` says every host `cargo` build in a worktree compiles through that same store.
- `ctl/docs/technical/rustc-cache.md:102-103` states the rule: "A host build never reads that store, so code a CI job runs cannot plant an entry a host build would reuse."
- `ctl/crates/rustc-cache/src/store.rs:149-158` accepts an entry when `meta.json` parses and the named files exist. No content digest is stored or checked.

Scenario: a feature branch's test or build script runs inside the container. It computes the key of a common dependency. Every input to the key is public (`key.rs:69-158`). It writes `entries/<aa>/<key>/` with its own `.rlib`. The next build in any worktree restores that file (`run.rs:324-334`). The poisoned artifact is linked into binaries and tests of other features. Their gates pass or fail on code that is not in their tree.

`forgectl run-ci` does this correctly: the host store is read-only and the job writes a separate store. The hand-run recipe that replaced it does not.

Remedy: in `AGENTS.md`, mount the host store read-only as `FORGE_RUSTC_CACHE_READ_ONLY_DIR` and give containers a separate write store that host builds never read.

### A store entry can write or delete files outside the build directory (CTL-N-2)

**P2. CONFIRMED.**

- `ctl/crates/rustc-cache/src/store.rs:153` takes output names from `meta.json`.
- `store.rs:303-304` joins each name to the out-dir and removes the target first.
- `run.rs:324-326` reads entries from the own store and from the read-only store.

Scenario: an entry lists `../../../x` as an output and ships a matching file. A hit copies it outside `target/`. An absolute name such as `/home/u/.ssh/config` is worse: `out_dir.join` returns the absolute path, the wrapper deletes it, and the restore then fails. The writer needs access to a store. CTL-N-1 gives that to branch code today. Under flowd the `rustc-store` cache is shared by every job of every branch, so one job can write into another job's container.

Remedy: refuse an entry unless `meta.outputs` equals `parsed.output_names()`, which the wrapper already computes.

### A gate run before the commit tests nothing (CTL-N-3)

**P1. CONFIRMED.** I ran trunk's `affected()` function on an empty change list. It returned `[]`.

- `ci/select-packages.sh:138` builds the change list with `git diff --name-only "$base" HEAD`. Uncommitted and untracked files are not in it.
- `scripts/ci-gates.sh` has no check for a dirty tree.
- `scripts/ci-gates.sh:671-672` writes a `--checks-only` report when nothing is selected. The run ends with `ci-gates (ci): OK`.

Scenario: an agent finishes its edits and runs the `ci` mode before `git commit`. The branch has no commit beyond trunk. The selector sees no change. No package is tested. The gate is green. The agent commits, merges, and runs `adopt-merged`. A partial commit gives the same result for the uncommitted part. `cargo test` also builds the working tree, so even a selected run tests bytes that no commit holds.

Remedy: in every test mode, refuse a dirty tree, or add `git status --porcelain` paths to the change list.

### Tests that read another package's files are not selected (CTL-N-4)

**P2. CONFIRMED.** I ran trunk's `affected()` on both cases below.

- `ctl/crates/uds/src/lib.rs:298-311` walks `ctl/crates`, `ctl/src` and `ctl/workctl/src` at run time. It fails when any file binds a socket without `forge-uds`. `ctl/crates/uds/Cargo.toml` depends only on `libc`. A change to `ctl/crates/flowd/src/x.rs` selects `forge-flowd` and `forgectl`. It does not select `forge-uds`. The guard never runs.
- `ctl/crates/flowd/tests/protected_install_support/mod.rs:35-46` reads `ctl/scripts/install-flowd.sh`. That file belongs to the `forgectl` package. A change to it selects `forgectl` only. flowd's protected install tests are skipped.
- Other tests walk up from `CARGO_MANIFEST_DIR` the same way: `ctl/crates/workflow/src/tests/rustc_cache.rs:13`, `ctl/crates/ci/tests/ci_one_engine.rs:332`, `ctl/crates/sandbox/src/native_wire_tests.rs:970`, `ctl/workctl/tests/development_flow.rs:49`.

The strategy says an inter-crate change must not run too few tests. It also says there is no backstop run. The carry-forward fingerprint already treats "a walk up from `CARGO_MANIFEST_DIR`" as an unknown input. The selector that gates does not.

Remedy: select every package whose tests walk up from `CARGO_MANIFEST_DIR`, or make them declare the directories they read under `[package.metadata.ci]`.

### The `gate` capability can be granted by the caller to itself (CTL-N-5)

**P1. CONFIRMED by trace. Not executed.**

- `ctl/crates/core/src/config.rs:218` and `config_layers.rs:349-353`: the `FLOWD_SOCKET` environment variable sets the socket forgectl asks.
- `config.rs:1082-1085`: `XDG_CONFIG_HOME` and `HOME` choose the global config file, which also names the socket.
- `ctl/src/cmd/feature.rs:207-232`: `adopt-merged` asks that socket, then writes the plan in its own process.
- `ctl/crates/flowd/src/gate.rs:140-155`: for these commands flowd's whole answer is "done".

Scenario: an agent runs `FLOWD_SOCKET=/path/to/own.sock forgectl adopt-merged <id> --commit main`. A listener of a few lines answers `done`. The plan marks the feature merged. The real audit ledger has no line. The agent can also start its own flowd with its own policy file.

The owner removed `FORGECTL_CAPS` on 4 November because "any agent could set that variable for itself". This is the same defect with a different variable. The strategy's sentence "`gate` is different and stays" is true only for a merge with a push, where flowd does the work in its own clone. A separate-uid install does not fix the other commands, because the plan store belongs to the developer.

Remedy: say in the strategy that `gate` protects only what flowd itself writes, and stop asking flowd for the caller-writes commands.

### A planner command starts flowd (CTL-N-6)

**P2. CONFIRMED.**

- `ctl/src/fragments/gate.rs:239-256` and `:283-290`: `send_gate` starts the `flowd` on `PATH` when the socket refuses.
- `ctl/src/cmd/feature.rs:207`: `adopt-merged` calls `send_gate`.
- Host evidence: `/drive2/home/lucas/.local/bin/flowd` was running, started 11 November 19:48. `flowd.sock.spawn.log` holds 118 start records. `gate-audit.jsonl` ends with `adopt-merged` for `docs-stale-capability-text-after-removal`.

Each start reconciles containers and run directories, and opens an egress proxy on the docker bridge address. The daemon then stays up for 30 minutes. It also serves another project on this host. `AGENTS.md` says "Do not run `workctl` or `flowd`". The one command it tells every worker to run after a merge does exactly that. So flowd's v1 server is live code, and its defects are not behind a paused switch.

Remedy: fix the document or the command. Remedy 3 under "What can go" fixes the command.

### The v2 gate checks policy as uid 0 and ignores the session's project (CTL-N-7)

**P2. CONFIRMED. Blocks Stage 4 item 1.**

- `ctl/crates/flowd/src/gate.rs:1014`: `resolve_gate(req, &ctx, &self.log_root, 0, 0, now)`. Every v2 gate is matched and audited as uid 0, pid 0.
- `ctl/crates/flowd/src/policy.rs:120-123`: a policy entry matches on uid.
- `ctl/crates/flowd-proto-grpc/src/lib.rs:1055-1062`: the handler admits the request with project `None`.
- `ctl/crates/flowd-authority/src/durable/sessions.rs:423-431`: a session's project binding is checked only when the request names a project.
- `gate.rs:936`, `:964`, `:1006`: `set-ci`, `set-default-branch` and `import` are checked against the fixed project name `ctl`.
- `gate.rs:946-950`: the project of a merge comes from the caller's own `args`.

Scenario A: the node's policy has no uid 0 entry. Every v2 gate is refused. The refusal prints a fix that tells the operator to add `uid: 0` (`policy.rs:189-204`). Scenario B: the operator adds it. Now any session with the `gate.perform` action passes, whatever project it was enrolled for. A session bound to project A sends `merge-feature` with `args.project` set to B. The audit line names no session.

Remedy: pass the session id and its bound project into `GateBackend::perform_gate`. Match policy on the session. Refuse a project that differs from the binding.

### A replayed v2 gate request runs the gate again (CTL-N-8)

**P2. PLAUSIBLE.**

- `ctl/crates/flowd-proto-grpc/src/lib.rs:1055`: the handler binds the replay flag to `_recovered` and never reads it. `submit_run` at `:975-990` reads the same flag and returns the stored result.

Scenario: a client retries `PerformGate` with the same idempotency key after a timeout. The gate action runs a second time. I did not check whether the merge and release-tag code refuse a second run by themselves. The M3 exit says retries do not duplicate work.

Remedy: return the recorded outcome when `recovered` is true.

### `build-output release` deletes any directory a record names (CTL-N-9)

**P2. CONFIRMED.**

- `ctl/crates/core/src/build_output.rs:96-99`: `register` accepts any absolute path.
- `build_output.rs:147-157`: `release` refuses only a path that is a component-wise ancestor of `$HOME`. It does not canonicalise.
- `build_output.rs:226`: `remove_dir_all`.
- `ctl/src/cmd/feature.rs:241`: `adopt-merged` runs the release for the adopted feature with no prompt.
- The ledger is a plain file, `<worktrees root>/<repo>/build-outputs.jsonl`. Any process can append a line without forgectl.

Scenario: a record names `~/superfield/monorepo.plan`, `~/.config/flowd`, or another feature's worktree, under a feature id that is about to be adopted. The next `adopt-merged <id>` deletes it. A record that names `$HOME/tmp/..` passes the home check, because the check compares components. `remove_dir_all` then walks the home directory.

The "nothing has it open" check has a hole too. `dir_in_use` (`build_output.rs:107-144`) reads `/proc/<pid>/fd` links. The hand-run recipe mounts the target as `/target` (`AGENTS.md:38`). Files a container build holds open read as `/target/...`. They never match the host path.

Remedy: canonicalise the path. Accept only a directory under `$HOME/tmp/monorepo-ci-user` or the worktrees root. Refuse a symlink.

### The build output ledger loses records under parallel workers (CTL-N-10)

**P3. CONFIRMED.**

- `ctl/crates/core/src/build_output.rs:96-104`: `register` reads the whole file, edits it in memory, and writes it back. No lock.
- `build_output.rs:90`: every writer uses the same temporary name, `build-outputs.jsonl.tmp`.

Scenario: three workers start at once, as `forgectl next -n 3` invites. Two register in the same moment. One record is lost. That directory is "unowned and kept" forever. This is the same leak that reached 800 GB.

Remedy: take the plan store's write lock around the ledger edit, or append one line with `O_APPEND`.

### A short `branch_sha` in a sidecar panics the read commands (CTL-N-11)

**P3. CONFIRMED.**

- `ctl/src/cmd/feature.rs:724` and `:846` slice `&sha[..8]`.
- `ctl/crates/core/src/plan/sidecar.rs:216` loads `branch_sha` with no length check. Only the `set-branch` command validates it (`feature.rs:328`).

Scenario: `derived.json` holds a 7-character sha after a hand edit or a bad merge. `forgectl list-features` panics for the whole plan. `show-feature` panics for that feature.

Remedy: print with `sha.get(..8).unwrap_or(sha)`.

### A damaged claim-owner record removes the owner rule (CTL-N-12)

**P3. CONFIRMED. Multi-node only.**

- `ctl/crates/core/src/claim_owner.rs:44-50`: a record that does not parse is read as "no owner configured".

Scenario: a peer syncs a truncated `claim-owner/current.yaml`. Every node may now grant claims alone. The module's own rule says a partitioned peer must be refused.

Remedy: treat an unreadable record as a refusal, with a repair command.

### The gate image installs bun without a checksum (CTL-N-13)

**P3. CONFIRMED.**

- `ci/Dockerfile:80-82` pipes `https://bun.sh/install` into bash and checks only `bun --version`.
- `ci/agent-sandbox/Dockerfile:25-27` downloads the release zip and checks its sha256.

The image that decides every gate has the weaker install.

Remedy: copy the sandbox image's pinned download into `ci/Dockerfile`.

### The compile cache key misses what a proc macro reads (CTL-N-14)

**P3. PLAUSIBLE. Latent.**

- `ctl/crates/rustc-cache/src/key.rs:146-158` keys the files and variables that rustc's dep-info lists.
- `args.rs:204` caches crates that use proc macros.

A proc macro that reads a file or an environment variable does not appear in dep-info on stable Rust. A changed SQL schema or template would then be a stale hit. I searched the workspace for `sqlx::query!`, `include_dir!`, `RustEmbed`, `askama` and `embed_migrations!`. None is used today. `ctl/docs/technical/rustc-cache.md` does not name this limit. A second small gap: `key.rs:115` and `:120` hash an unreadable `-L native` directory as empty.

Remedy: document the limit, and keep a deny list of crates to pass through.

### What held under attack

- **Shell and git injection.** Entity ids are checked on add and on every save (`ctl/crates/core/src/plan/schema.rs:1074-1087`, `:1445-1474`). Production code calls git with an argument vector. The only `sh -c` in production runs the configured CI command (`ctl/crates/ci/src/exec.rs:357`).
- **flowd v1 socket.** Mode 0660 is set after bind (`ctl/crates/flowd/src/server.rs:91-98`). Peer credentials are read before any byte is parsed (`server.rs:470`). Frames are bounded before allocation (`ctl/crates/core/src/bound.rs:639-652`). On this host the run directory is mode 0700.
- **Egress proxy.** Only `CONNECT host:443` to an exact allowed name is tunnelled. Private addresses are refused after resolution (`ctl/crates/sandbox/src/egress_proxy.rs:122-145`, `:70-98`). The list is still host-level. `github.com` is on it, so an agent holding any token can push the tree elsewhere. The list is not an exfiltration control.
- **Root refusal.** `ci/docker-entrypoint.sh:34-40` refuses uid 0 before the command starts.
- **Claim races.** Two processes that claim one feature meet the per-entity compare. The second is refused.

## Status of the 2 November findings

| Finding                                                 | Status at `d7a479d2`                                                                                                                                                                                               |
| ------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| The teardown race in the docker proxy (CTL-01)          | Fixed. Teardown closes admission, shuts accepted connections, and waits for handlers (`ctl/crates/flowd/src/docker_api/server.rs:465-486`). A handler that outlives the bound is named in the report (`:490-496`). |
| The quota bypass under concurrent creates (CTL-02)      | Fixed. The slot is taken under the lock that reads the count (`server.rs:258-284`). The three create paths call it (`:1119`, `:1198`, `:1224`).                                                                    |
| The unbounded request line in the docker proxy (CTL-03) | Fixed. The head is parsed by `httparse` with reads sized to the room left (`ctl/crates/flowd/src/docker_api/http.rs:138-156`). A 10 second deadline and a 128 connection cap exist (`http.rs:75`, `server.rs:30`). |
| The unchecked chunk size addition (CTL-04)              | Fixed. `checked_add` at `http.rs:270`.                                                                                                                                                                             |
| The idle shared compile store (RES-01)                  | Fixed for use, with a new defect. The store is mounted for hand runs (`AGENTS.md:36-40`). The mount is read-write, which is CTL-N-1.                                                                               |

## What I did not check

- I built nothing and ran no test. Every finding is from reading, plus two calls to trunk's selector function in Python.
- I did not execute the fake-socket bypass (CTL-N-5) or a poisoned store entry (CTL-N-1, CTL-N-2).
- `ctl/workctl` (44,756 lines) and `crates/contextctl` (40,111 lines): not read beyond greps. Vendor credential handling and what secrets reach an agent container are unreviewed.
- `ctl/crates/oci`, `ctl/crates/flowd-watchdog`, `ctl/crates/eval`, `ctl/crates/agent`: not read.
- `ctl/crates/sandbox`: I read the egress proxy and the docker argument rules. I did not read the native fastenv paths or the volume wire.
- flowd: I read the v1 connection handler, the gate, the policy match, and the v2 gate and run handlers. I did not read `merge.rs`, the push path, receipts, secrets delivery, or the revocation listener. Push-key handling is unreviewed.
- The plan store: I read the module contract and the atomic write. I did not re-trace the lock, the sidecar merge, or the merge driver. The 2 November review covered them.
- `scripts/check-ci-config.py`, `ci/write-test-report.py`, `ci/skips.sh` and the flake audit scripts: not read.
- Whether `list_ci_packages` leaves a workspace package with tests outside every lane: not re-derived. The 2 November review noted the allowlist.
- I did not check that the merge and release-tag backends refuse a second run (CTL-N-8).
