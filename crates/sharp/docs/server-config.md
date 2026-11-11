# Sharp Configuration

> **[design target], owner decision 2026-10-14 (review-docs-015).** This document is the configuration reference for Sharp on the git-backed design of [`git-backed-design.md`](./git-backed-design.md): the `sharp` binary, the files under `.sharp/`, the push remote, and the organisation workspace's `.sharp/workspace.toml`. Sharp runs no server of its own (§8 of that design). It has no database, no HTTP listener, no port, no token and no migration. Each setting below says whether it is built. Where this document and [`git-backed-design.md`](./git-backed-design.md) disagree, that document wins.

The retired TypeScript server on Postgres, with its `SHARP_DSN` family of variables, its Bun entry point and its token commands, is deleted. Nothing in this document configures it.

---

## 1. Where Sharp finds its repository

Every `sharp` verb acts on one git repository. The global flag `--repo <path>` names it. Without the flag, Sharp discovers the repository from the current directory, the way git does (`crates/sharp/src/cli.rs`, `root_command`). Bare and non-bare repositories both work.

Sharp keeps its runtime state under `<git-dir>/sharp/`: the open-task file and its lock, and the gate's cargo build cache `gate-target/` (`crates/sharp/src/gitlib.rs`, `Repo::sharp_dir`). This directory is local state. It is not versioned and it does not travel over `push`.

## 2. Policy files under `.sharp/` (built)

<!-- SCOUT(sharp-land-gate-policy-from-trunk-and-no-build-scripts) DOC: if the land gate is kept, state that .sharp/policy.toml and .sharp/hooks/pre-merge are read from the target (trunk) tip, never from the candidate; update this section and the gate order in 2.1. -->

All optional. They live in the repository tree, so they are versioned and reviewed like code. A missing file means the defaults.

| File                       | Keys                                                                     | Read by                                                      |
| -------------------------- | ------------------------------------------------------------------------ | ------------------------------------------------------------ |
| `.sharp/policy.toml`       | `[gate] command`, `[gate] timeout_seconds`, `[push] remote`              | `crates/sharp/src/land.rs`, `Policy`                         |
| `.sharp/resources.toml`    | `[[resource]]` tables with `name` and `paths = [globs]`                  | `crates/sharp/src/changeset.rs`                              |
| `.sharp/mono.toml`         | `[[member]]` tables with `name`, `source` and `ref`                      | `crates/sharp/src/mono.rs`                                   |
| `.sharp/tasks/<id>.toml`   | `paths = [...]`, the paths a planner declares for a task                 | `crates/sharp/src/admit.rs`                                  |
| `.sharp/hooks/pre-merge/*` | executables, run in lexical order in the gate directory; non-zero vetoes | `crates/sharp/src/hooks.rs`, from `land`                     |
| `.sharp/workspace.toml`    | the organisation workspace's URL, name and `retain` flag                 | not built ([`workspace-backend.md`](./workspace-backend.md)) |

### 2.1 The gate

`land` runs a gate in a scratch directory before it moves the trunk (design §7). The command is chosen in this order:

1. `[gate] command` in `.sharp/policy.toml`, when set.
2. `cargo check` when the tree holds `Cargo.toml`.
3. `tsc --noEmit` when the tree holds `tsconfig.json`.
4. `go vet ./...` when the tree holds `go.mod`.
5. No gate otherwise. The landing report says `"gate": {"status": "none"}`.

`[gate] timeout_seconds` bounds the gate. The default is 600 seconds (`land::DEFAULT_GATE_TIMEOUT_SECS`). A gate that times out has its whole process group killed. Pre-merge hooks share that timeout through `HookExecOptions::timeout_ms`. There is no separate hook-timeout variable.

### 2.2 The push remote

After a landing wins its compare-and-swap, `land` pushes the trunk to `[push] remote`, or to `origin` when the key is absent. When that remote is not configured, the report says `"push": {"skipped": "no push remote configured"}`. `land --no-push` skips the push on purpose. Remotes are ordinary git remotes in the repository's git config. `file://` and `git://` URLs are verified ([`git-backed-design.md`](./git-backed-design.md) §16.1).

## 3. Environment variables (built)

Sharp reads few variables. None is required.

| Variable                          | Effect                                                                                          | Default           |
| --------------------------------- | ----------------------------------------------------------------------------------------------- | ----------------- |
| `SHARP_AUTHOR_NAME`               | Author and committer name on commits Sharp writes                                               | `sharp`           |
| `SHARP_AUTHOR_EMAIL`              | Author and committer email on commits Sharp writes                                              | `sharp@localhost` |
| `CARGO_TARGET_DIR`                | When set, a `cargo` gate builds there. When unset, the gate uses `<git-dir>/sharp/gate-target/` | unset             |
| `RUSTUP_HOME`, `RUSTUP_TOOLCHAIN` | Where the semantic-merge ladder looks for `rust-analyzer`                                       | rustup's defaults |
| `PATH`                            | Where the ladder finds `rust-analyzer` and the TypeScript bridge (`crates/sharp/ts-bridge`)     | inherited         |
| `TMPDIR`                          | Where scratch directories for the gate go                                                       | the system's      |

Sharp sets two variables for the processes it starts: `SHARP_GATE=1` for the gate command and `SHARP_HOOK=1` for each hook.

## 4. The operator surface

There is no server to configure. An operator works through two binaries.

- **`sharp`**, built from `crates/sharp` (`cargo install --path crates/sharp`). Its verbs are listed in [`../README.md`](../README.md) and in [`git-backed-design.md`](./git-backed-design.md) §10. Every verb prints one JSON object and exits with a fixed code.
- **`superfield`**, built from `crates/superfield`. Its Sharp-facing commands are in [`server-operations.md`](./server-operations.md) §2: `superfield episode`, the deleted `superfield repo`, and `superfield migrate`, which no longer touches Sharp.

## 5. Not built

These settings belong to the target design and have no effect today:

- `.sharp/workspace.toml` and every workspace setting ([`workspace-backend.md`](./workspace-backend.md)).
- A changeset size limit in `.sharp/policy.toml` ([`git-backed-design.md`](./git-backed-design.md) §16.2, item 5).
- Which Sharp refs a remote carries. Transport moves branches, tags and tracking refs only (§16.2, item 7).
- Any authentication or per-principal scope. Access control is the git host's, because Sharp serves nothing.
