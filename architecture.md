# Architecture

## Overview

`project-status` is a single-binary CLI tool that maintains an in-memory database of engineering project state. It tracks features, phases, releases, and a development waterfall (parallelization order).

## Data Model

```
Feature
  id:                 String
  problem:            String
  branch_name:        String
  status:             Status enum (proposed | specced | wontfix | in-progress | coded | qa | merged)
  acceptance_criteria: Vec<String>
  test_plan:          Vec<String>
  agent_handoff:      String

Phase
  id:                 String
  feature_ids:        Vec<String>

Release
  id:                 String
  phase_ids:          Vec<String>

Waterfall
  steps:              Vec<Vec<String>>   // each step is a list of parallel feature IDs

Database
  features:           HashMap<String, Feature>
  phases:             HashMap<String, Phase>
  releases:           HashMap<String, Release>
  waterfall:          Waterfall
```

Releases contain phases. Phases contain features. The waterfall defines the development ordering, including which features are developed in parallel within a step.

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
| `list-features` | no | List all features with status |
| `show-feature <id>` | no | Show full feature details |
| `add-phase <id>` | yes | Create a phase |
| `phase-add-feature <phase> <feature>` | yes | Add feature to phase |
| `list-phases` | no | List phases and their features |
| `add-release <id>` | yes | Create a release |
| `release-add-phase <release> <phase>` | yes | Add phase to release |
| `list-releases` | no | List releases and their phases |
| `waterfall-add <id,id,...>` | yes | Add a parallel step to the waterfall |
| `show-waterfall` | no | Show waterfall ordering |
| `export` | no | Dump full DB as JSON to stdout |
| `shell` | n/a | Enter interactive mode |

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
