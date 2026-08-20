# Architecture

## Overview

`project-status` is a single-binary CLI tool that maintains an in-memory database of engineering project state. It tracks features, phases, and releases — modeling the Superfield planning and execution contract where 1 feature = 1 PR, phases are semantic human-readable groupings, and parallelization is derived from the dependency DAG.

## Workspace

The codebase is a Cargo workspace with four crates:

| Crate | Path | Purpose |
|---|---|---|
| `ps-core` | `crates/core` | Pure data model, persistence, DAG algorithms — zero I/O |
| `ps-git` | `crates/git` | Git operations via `std::process::Command` — branch, worktree, fetch, rebase |
| `ps-ci` | `crates/ci` | CI suite, compliance checks, review checks — shells out to `cargo` |
| `ps-workflow` | `crates/workflow` | Orchestration: syncs feature state from git + CI into the DB |
| `project-status` | `src/main.rs` | CLI definitions, `execute_command` dispatch, shell mode, integration tests |

**Dependency direction**: `core ← git`, `ci ← workflow ← main.rs`. No circular dependencies. Each crate depends only on crates "below" it in the DAG.

`ps-core` contains four modules:
- `model` — enums: `FeatureStatus`, `GateVerdict`, `FeatureKind`
- `types` — structs: `Feature`, `Phase`, `Release`, `ParallelGroup`
- `db` — `Database` struct, CRUD methods, persistence (bincode), sync bridge methods
- `dag` — graph algorithms: cycle detection, topological sort, ready features, merge readiness, audits

## Data Model

```
FeatureStatus
  proposed -> specced -> in-progress -> coded -> qa -> merged
                                                  \-> wontfix

GateVerdict
  pass | advisory | fail | blocker | none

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
  dependencies:          Vec<String>     // feature IDs this depends on
  parallel_safe:         bool            // eligible for speculative development (default: false)
  parallel_group:        Option<String>  // named group within its phase
  kind:                  FeatureKind
  risk:                  u8              // 1-10
  expected_touchpoints:  Vec<String>     // files/modules expected to change
  test_surfaces:         Vec<String>     // where behavior is testable

  -- PR fields (1 feature = 1 PR) --
  pr_number:             Option<u32>
  pr_head_sha:           Option<String>
  pr_is_draft:           bool
  pr_mergeable:          bool

  -- CI state --
  ci_checks_green:       bool
  ci_tests_collected:    u32
  ci_tests_executed:     u32

  -- review/gate state --
  compliance_verdict:    GateVerdict
  compliance_head_sha:   Option<String>  // stale if != pr_head_sha
  review_verdict:        GateVerdict
  review_head_sha:       Option<String>  // stale if != pr_head_sha
  spec_quality:          Option<String>

Phase
  id:                    String
  name:                  String          // human-readable (e.g. "Identity foundation")
  goal:                  String          // what this phase achieves
  feature_ids:           Vec<String>
  release_id:            Option<String>  // which release bucket (set bidirectionally)
  depends_on:            Vec<String>     // phase IDs this phase waits on
  parallelizable:        bool            // can features within run concurrently?
  serialization_reason:  Option<String>  // why not parallelizable
  parallel_groups:       Vec<ParallelGroup>
  scout_feature_id:      Option<String>  // optional dev-scout feature

ParallelGroup
  name:                  String          // e.g. "identity-foundation/additive-1"
  feature_ids:           Vec<String>
  depends_on:            Vec<String>     // feature IDs (scout seams etc.)

Release
  id:                    String          // semver (e.g. "0.2.2")
  phase_ids:             Vec<String>

Database
  features:              HashMap<String, Feature>
  phases:                HashMap<String, Phase>
  releases:              HashMap<String, Release>
  ci_command:            String              // shell command run for CI (e.g. "docker run ... ./ci.sh")
  compliance_command:    String              // shell command for compliance gate (empty = skip)
```

### How the waterfall works

There is no explicit "waterfall" entity. The execution order is the **implicit result** of the dependency DAG:

1. **Inter-phase ordering**: Phase `depends_on` creates a topological order. Phase B cannot start until all features in Phase A (which B depends on) are closed.

2. **Intra-phase ordering**: Feature `dependencies` creates a per-phase DAG. Feature Y cannot start until all features it depends on are closed.

3. **Loop selection**: The auto loop picks 1 primary + N speculative features:
   - **Primary**: First feature (in plan order) whose dependencies are all closed and whose phase is not blocked.
   - **Speculative**: Any other feature (possibly from a different phase) whose own dependencies are closed and `parallel_safe = true`. Not phase-gated — dependency freedom is the only requirement.

4. **Scout model**: A `dev-scout` feature creates decoupling seams (interfaces, stubs). Only features that consume those seams list the scout in their `dependencies`. Unrelated siblings in the same phase are selectable immediately.

### Expand-Migrate-Contract

Phases follow a parallel-change pattern across boundaries:

- **Expand** (additive): New columns, endpoints, modules — `parallel_safe: true`
- **Migrate** (adoption): Update consumers to use new surfaces
- **Contract** (deprecation): Remove old interfaces

### Status lifecycle

```
proposed -> specced -> in-progress -> coded -> qa -> merged
                                           \-> wontfix
```

Transitions only move forward (validated). `wontfix` and `merged` are terminal and reachable from any state. A feature is "done" when status is `merged` or `wontfix`. A phase is complete when all its features are done. A release is complete when all its phases are done.

### Dependency cycles

Adding a dependency that would create a cycle is rejected. Cycle detection does a DFS from the dependent feature through its transitive dependency graph.

### Bidirectional release-phase link

`release-add-phase` and `release-remove-phase` maintain both sides: `Release.phase_ids` and `Phase.release_id` stay in sync.

## Persistence

- **Format**: Bincode (binary, not human-readable), pinned to `=1.3.3`.
- **File**: Single file, default `.project-status.db`, configurable via `--db <path>`.
- **Write strategy**: Every mutating command saves immediately after execution.
- **Atomicity**: Writes go to a temp file (`<db>.tmp`), then `fsync`, then `rename` over the target. A crash mid-write leaves the old file intact.
- **Read-only commands**: Do not touch the database file.
- **Startup**: If the DB file exists, it is loaded. If it doesn't, a fresh empty database is created. A missing file is not an error.

### Crash safety

| Scenario | Data loss |
|---|---|
| Clean exit | None |
| SIGINT (Ctrl+C) | None (last mutation was saved) |
| SIGKILL / OOM kill | None (last mutation was saved) |
| Crash during write | None (atomic rename) |

## CLI Modes

### Single-shot mode

```sh
project-status [--db <path>] <command> [args...]
```

Loads the DB, executes one command, saves if mutated, exits. Suitable for scripting and one-off queries.

### Interactive shell mode

```sh
project-status [--db <path>] shell
```

Loads the DB on startup, then presents a REPL. Each line is parsed as a command. The DB is saved after every mutating command. Type `help` for available commands, `exit` or `quit` to quit.

## Commands

### Feature commands

| Command | Mutates | Description |
|---|---|---|
| `add-feature <id> <problem> <branch> [opts]` | yes | Create a feature (risk 1-10, validated) |
| `set-status <id> <status>` | yes | Update feature status (forward-only transitions) |
| `set-pr <id> --number N --sha <sha>` | yes | Link a PR (resets `pr_is_draft` to false) |
| `set-ci <id> [--green] [--collected N] [--executed N]` | yes | Update CI state (all args optional, omit keeps current) |
| `set-compliance <id> <verdict>` | yes | Record compliance gate result |
| `set-review <id> <verdict>` | yes | Record review gate result |
| `add-dependency <feature> --depends-on <dep>` | yes | Declare feature dependency (rejects cycles) |
| `remove-dependency <feature> --depends-on <dep>` | yes | Remove a feature dependency |
| `set-parallel-safe <id> --safe <true|false>` | yes | Set parallel_safe flag (default: false) |
| `set-parallel-group <id> --group <name|none>` | yes | Set parallel group membership |
| `set-kind <id> <kind>` | yes | Change feature kind |
| `set-risk <id> <1-10>` | yes | Set risk level |
| `set-handoff <id> <text>` | yes | Update agent handoff text |
| `set-spec-quality <id> <quality|none>` | yes | Set spec quality rating |
| `set-touchpoints <id> <t1,t2,...>` | yes | Set expected touchpoints |
| `set-test-surfaces <id> <s1,s2,...>` | yes | Set test surfaces |
| `list-features` | no | List all features with status |
| `show-feature <id>` | no | Show full feature details |

### Phase commands

| Command | Mutates | Description |
|---|---|---|
| `add-phase <id> --name <name> --goal <goal>` | yes | Create a phase |
| `phase-add-feature <phase> <feature>` | yes | Add feature to phase |
| `phase-remove-feature <phase> <feature>` | yes | Remove feature from phase |
| `set-phase-depends <phase> --depends-on <dep>` | yes | Declare phase dependency |
| `remove-phase-depends <phase> --depends-on <dep>` | yes | Remove a phase dependency |
| `set-phase-parallel <phase> <true|false>` | yes | Toggle phase parallelizability |
| `set-serialization-reason <phase> <reason|none>` | yes | Set why phase is serialized |
| `set-scout-feature <phase> <feature|none>` | yes | Set scout feature for phase |
| `add-parallel-group <phase> <group-name> <feature-ids>` | yes | Add a parallel group |
| `remove-parallel-group <phase> <group-name>` | yes | Remove a parallel group |
| `list-phases` | no | List phases and their features |
| `show-phase <id>` | no | Show phase with dependency info |

### Release commands

| Command | Mutates | Description |
|---|---|---|
| `add-release <id>` | yes | Create a release |
| `release-add-phase <release> <phase>` | yes | Add phase to release (sets `Phase.release_id`) |
| `release-remove-phase <release> <phase>` | yes | Remove phase from release |
| `list-releases` | no | List releases and their phases |

### Query commands

| Command | Mutates | Description |
|---|---|---|
| `show-ready` | no | Show features ready to develop (deps closed, phase unblocked) |
| `show-waterfall` | no | Show phases in topological order with feature readiness |
| `check-merge-ready <id>` | no | Evaluate if a feature is mergeable (all gate checks) |
| `check-phase-complete <id>` | no | Check if all features in a phase are done |
| `check-release-ready <id>` | no | Check if all phases in a release are done |
| `export` | no | Dump full DB as JSON to stdout |
| `shell` | n/a | Enter interactive mode |

### Merge readiness checks

`check-merge-ready` evaluates these reason codes:

| Reason code | Meaning |
|-------------|---------|
| `already-done` | Status is `merged` or `wontfix` (short-circuits) |
| `pr-is-draft` | `pr_is_draft == true` |
| `checks-not-green` | `ci_checks_green == false` |
| `tests-did-not-execute` | `ci_tests_executed == 0` (skipped for `proposed` status) |
| `compliance-fail` | `compliance_verdict` is not `pass` or `advisory` |
| `compliance-stale` | `compliance_head_sha != pr_head_sha` |
| `review-fail` | `review_verdict` is not `pass` or `advisory` |
| `review-stale` | `review_head_sha != pr_head_sha` |
| `no-pr` | `pr_number` is None |
| `pr-not-mergeable` | `pr_mergeable == false` (only when PR is linked) |

## Dependencies

### Workspace crates

| Crate | Internal deps |
|---|---|
| `ps-core` | none |
| `ps-git` | `ps-core`, `serde_json` |
| `ps-ci` | `ps-core`, `ps-git`, `serde_json` |
| `ps-workflow` | `ps-core`, `ps-git`, `ps-ci` |

### External crates

| Crate | Used by | Purpose |
|---|---|---|
| clap (4) | `project-status` | CLI argument parsing, derive-based |
| serde (1) | `ps-core` | Serialization framework |
| bincode (=1.3.3) | `ps-core` | Binary serialization of the database |
| serde_json (1) | `ps-git`, `ps-ci` | JSON parsing for `gh` CLI output |
| shlex (1) | `project-status` | Shell-style quoting for interactive input |

No system dependencies. The binary is fully self-contained.

## CI and compliance

CI is not hardcoded to any language, framework, or tool. The user defines a **shell command** that project-status executes on the feature's branch. Exit code 0 = green, non-zero = fail. stdout/stderr are captured for reporting.

### How it works

1. User sets the CI command: `project-status set-ci-command "docker run --rm -v $(pwd):/workspace -w /workspace myimage ./ci.sh"`
2. `run-ci <feature>` checks out the feature branch, runs `sh -c "<ci_command>"`, records exit code, switches back to main.
3. The CI command can be anything: `cargo test`, `docker compose up`, `make ci`, a script that spins up a docker-compose cluster inside a container, etc.

### Compliance

Same pattern: a user-defined shell command. Exit code 0 = pass, non-zero = fail. Set via `set-compliance-command`. Empty = skip compliance checks.

### Review

Review is a derived gate — it computes a verdict from stored CI test counts and feature status. No script execution. It evaluates whether tests ran and whether coverage meets a threshold.

### Examples

```sh
# Rust project
project-status set-ci-command "cargo check && cargo clippy && cargo test"

# Docker-in-Docker (CI script spins up docker-compose)
project-status set-ci-command "docker run --rm -v /var/run/docker.sock:/var/run/docker.sock -v $(pwd):/w -w /w myimage ./ci.sh"

# Custom compliance
project-status set-compliance-command "docker run --rm -v $(pwd):/w -w /w myimage ./compliance.sh"
```

## Future considerations

- **Versioned schema**: Bincode doesn't natively support schema migration. A version byte prefix would allow graceful upgrades.
- **Server mode**: For multi-user concurrency, the in-memory model could be fronted by a TCP/WebSocket server.
- **Query layer**: At scale (1000+ features), an in-memory index or SQLite cache would improve search performance over linear scans.
