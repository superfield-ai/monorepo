# Sharp Operations & Deployment

> **[design target], owner decision 2026-10-14 (review-docs-015).** This document is the operations reference for Sharp on the git-backed design: installing the binary, the operator commands, hosting the remote, backing up the repository and its `refs/sharp/*` refs, rebuilding indexes, and running the organisation workspace backend. Sharp runs no server of its own ([`git-backed-design.md`](./git-backed-design.md) §8). Each section says what is built and what is not. Where this document and [`git-backed-design.md`](./git-backed-design.md) disagree, that document wins.

The retired TypeScript server on Postgres is deleted. So are its provisioning, its schema migrations, its connection pool and the `sharp` Postgres schema. [`server-config.md`](./server-config.md) is the configuration reference that pairs with this document.

---

## 1. What there is to operate

Sharp is one binary on git's formats. All of its state is in a git repository: objects, branches, tags, the notes under `refs/notes/sharp/*`, the operation log `refs/sharp/ops`, projections under `refs/sharp/projections/*` and episodes under `refs/sharp/episodes/<id>`. Any index is a rebuildable cache (design §1). Operating Sharp means operating that repository and its remote. There is no database, no HTTP route and no daemon.

## 2. The operator surface (built)

### 2.1 The `sharp` binary

```sh
cargo install --path crates/sharp           # ~/.cargo/bin/sharp
sharp --repo /srv/repo.git log main         # every verb takes --repo
```

The verbs are in [`../README.md`](../README.md) and in design §10. The ones an operator reaches for:

| Need                          | Verb                                                | Module                                  |
| ----------------------------- | --------------------------------------------------- | --------------------------------------- |
| Inspect history               | `show`, `log`, `diff`, `blame`, `read`, `tree`      | `crates/sharp/src/show.rs` and siblings |
| Land a branch behind the gate | `land <branch>`, `land --dry-run`, `land --fission` | `crates/sharp/src/land.rs`              |
| Take back a landing           | `undo`, `undo --episode <id>`                       | `crates/sharp/src/ops.rs`               |
| Record or audit an agent task | `task start\|touch\|finish\|drift\|redact`          | `crates/sharp/src/task.rs`              |
| Check a task's declared paths | `admit <task> --paths ...`                          | `crates/sharp/src/admit.rs`             |
| Move objects to another host  | `clone`, `fetch`, `push`                            | `crates/sharp/src/transport.rs`         |
| Build the monorepo view       | `mono members\|ref\|build`                          | `crates/sharp/src/mono.rs`              |

Every verb prints one JSON object on stdout. On failure it prints `{"error":{"kind":"...","message":"..."},"exit":N}` on stderr. Exit 0 is success, 2 a dilemma or refusal, 3 a lost compare-and-swap, 64 not implemented, and 1 anything else.

### 2.2 The `superfield` commands that touch Sharp

The `superfield` binary (`crates/superfield/src/main.rs` (deleted 2 November 2026)) links Sharp as a library. Three of its commands concern Sharp. Only one of them still acts on it.

| Command                                                           | Status                                                                                                                                                                                                       |
| ----------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `superfield episode start\|touch\|finish\|drift\|list [--repo P]` | Built. Records an agent task as an episode under `refs/sharp/episodes/<id>` in a git repository, through `sharp::task` (`crates/sf-cli/src/agent.rs`). Needs no `DATABASE_URL`.                              |
| `superfield repo init\|list`                                      | Deleted 2026-10-20. Sharp has no repository table to fill. A Sharp repository is any git repository, so create it with any git tool, or `sharp clone` an existing one. `superfield` refuses the old command. |
| `superfield migrate`                                              | Built, and no longer about Sharp. It applies the master seed `crates/sf-db/seed/schema.sql` to `DATABASE_URL`. The seed neither creates nor drops the retired `sharp` tables (design §16.2, item 14).        |

`superfield episode` and `sharp task` write the same refs. Use either one.

### 2.3 What the surface does not have

No `/healthz`, `/readyz` or `/metrics` route exists, because there is no server. `crates/sf-serve` (deleted 2 November 2026) exposes no Sharp route. Sharp emits no metrics and writes no structured log beyond each verb's JSON reply.

## 3. Deployment

### 3.1 Install

One static binary with no runtime dependency (design §2.2). Install it with `cargo install --path crates/sharp`, or copy the built `target/release/sharp`. `git` need not be installed (design §2.4).

The gate runs whatever the tree asks for. An operator therefore installs the toolchains the repositories need on the landing host: `cargo` for `Cargo.toml`, `tsc` for `tsconfig.json`, `go` for `go.mod`. `rust-analyzer` and the TypeScript bridge are optional. The semantic-merge ladder uses them when it finds them.

### 3.2 Hosting the remote

The remote is an ordinary git repository on any host: a bare directory, a `git://` daemon, or a forge. `land` pushes the trunk there after its compare-and-swap wins. A rejected push is a lost race one hop away, so `land` fetches the remote tip, fast-forwards and retries before it exits 3. Access control is the host's. Sharp has no tokens or scopes.

### 3.3 Concurrency

Every ref move is a compare-and-swap inside one gitoxide ref transaction. Two processes landing on one trunk race. One wins. The other retries, then exits 3. A file lock under `<git-dir>/sharp/` serialises concurrent `task start` and `task touch`. Projection recompute is not single-flighted across hosts. Eight processes racing on one projection ref still write one commit (design §16.1).

## 4. Backup and restore

The repository is the backup unit. Copy the whole git directory, including `refs/sharp/*` and `refs/notes/sharp/*`.

`push`, `fetch` and `clone` carry only branches, tags and tracking refs today (design §16.2, item 7). A remote is therefore **not** a backup of the operation log, the notes or the episodes. Back those up by copying the git directory, or with any tool that copies every ref. Which Sharp refs a remote should carry is an open owner decision.

Restore is a copy back. Sharp needs no migration or index rebuild afterwards.

## 5. Indexes

Sharp has no persistent index today. Every query walks refs and objects. The in-memory episode index of design §9, which answers "every failed sibling of this task on this model", is not built (design §16.2, item 12). When it is built, it is a cache that rebuilds from `refs/sharp/episodes/*`, so it needs no backup.

## 6. Monitoring

Watch the repository, not a process:

- the size of the object database and the number of loose objects, as for any git repository;
- the operation log `refs/sharp/ops`, read with `sharp log refs/sharp/ops`, for landings, undos and their order;
- exit code 3 rates in the callers' logs, as the contention signal;
- open dilemmas, read with `sharp projection <branch> --target <trunk>` per branch.

## 7. The organisation workspace (not built)

The workspace of [`workspace-backend.md`](./workspace-backend.md) coordinates agents across repositories through a git or Postgres backend, configured by `.sharp/workspace.toml`. None of it is built, so there is nothing to deploy. `watch` and `mono land` exit 64.

## 8. Known limitations

- No authentication, quotas or tenancy of Sharp's own. They are the git host's.
- Transport does not carry Sharp's notes, operation log or episode refs.
- `write-changeset` cannot create a root commit, so a new repository needs a first commit from another git tool.
- If a ref transaction succeeds but the append to `refs/sharp/ops` loses sixteen retries, the move is unlogged (design §16.2, item 11).
- Episode read scopes, training-corpus export and toolchain pinning per landing are not built ([`v1-plan.md`](./v1-plan.md) §2).
