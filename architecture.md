# Architecture

## Overview

`project-status` is a single-binary CLI tool that maintains an in-memory database of engineering project state. It tracks features, phases, and releases — modeling the Superfield planning and execution contract where 1 feature = 1 PR, phases are semantic human-readable groupings, and parallelization is derived from the dependency DAG.

## Data Model

```
FeatureStatus
  proposed | specced | wontfix | in-progress | coded | qa | merged

ComplianceVerdict
  pass | advisory | fail | none

ReviewVerdict
  pass | advisory | blocker | none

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
  parallel_safe:         bool            // eligible for speculative development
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
  compliance_verdict:    ComplianceVerdict
  compliance_head_sha:   Option<String>  // stale if != pr_head_sha
  review_verdict:        ReviewVerdict
  review_head_sha:       Option<String>  // stale if != pr_head_sha
  spec_quality:          Option<String>  // "complete" | "incomplete"

Phase
  id:                    String
  name:                  String          // human-readable (e.g. "Identity foundation")
  goal:                  String          // what this phase achieves
  feature_ids:           Vec<String>
  release_id:            Option<String>  // which release bucket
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

A feature is "done" when status is `merged` or `wontfix`. A phase is complete when all its features are done. A release is complete when all its phases are done.

## Persistence

- **Format**: Bincode (binary, not human-readable).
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

| Command | Mutates | Description |
|---|---|---|
| `add-feature <id> <problem> <branch> [opts]` | yes | Create a feature |
| `set-status <id> <status>` | yes | Update feature status |
| `set-pr <id> --number N --sha <sha>` | yes | Link a PR to a feature |
| `set-ci <id> --green --collected N --executed N` | yes | Update CI state |
| `set-compliance <id> <verdict>` | yes | Record compliance gate result |
| `set-review <id> <verdict>` | yes | Record review gate result |
| `add-dependency <feature> <depends-on>` | yes | Declare feature dependency |
| `list-features` | no | List all features with status |
| `show-feature <id>` | no | Show full feature details |
| `add-phase <id> --name <name> --goal <goal>` | yes | Create a phase |
| `phase-add-feature <phase> <feature>` | yes | Add feature to phase |
| `set-phase-depends <phase> <depends-on-phase>` | yes | Declare phase dependency |
| `set-phase-parallel <phase> <true|false>` | yes | Toggle phase parallelizability |
| `add-parallel-group <phase> <group-name> <feature-ids>` | yes | Add a parallel group |
| `list-phases` | no | List phases and their features |
| `show-phase <id>` | no | Show phase with dependency info |
| `add-release <id>` | yes | Create a release |
| `release-add-phase <release> <phase>` | yes | Add phase to release |
| `list-releases` | no | List releases and their phases |
| `show-ready` | no | Show features ready to develop (deps closed) |
| `show-waterfall` | no | Show phases in dependency order with feature readiness |
| `export` | no | Dump full DB as JSON to stdout |
| `shell` | n/a | Enter interactive mode |

### Check commands (deterministic gate evaluation)

| Command | Description |
|---|---|
| `check-merge-ready <id>` | Evaluate if a feature is mergeable (all gate checks) |
| `check-phase-complete <id>` | Check if all features in a phase are done |
| `check-release-ready <id>` | Check if all phases in a release are done |
| `check-ci-invariants` | Check test coverage invariants across all features |

## Dependencies

| Crate | Purpose |
|---|---|
| clap (4) | CLI argument parsing, derive-based |
| serde (1) | Serialization framework |
| bincode (1) | Binary serialization of the database |
| serde_json (1) | JSON export |
| shlex (1) | Shell-style quoting for interactive input |

No system dependencies. The binary is fully self-contained.

## Future considerations

- **Versioned schema**: Bincode doesn't natively support schema migration. A version byte prefix would allow graceful upgrades.
- **Server mode**: For multi-user concurrency, the in-memory model could be fronted by a TCP/WebSocket server.
- **Query layer**: At scale (1000+ features), an in-memory index or SQLite cache would improve search performance over linear scans.
