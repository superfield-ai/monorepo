# Client Architecture & Working Tree

> Status note. Sharp has no client/server split. The `sharp` binary (`crates/sharp/src/main.rs`) works directly on a local git repository through gitoxide, and the design of record is [`git-backed-design.md`](./git-backed-design.md). The earlier client design — a `.sharp/` shadow of a remote Postgres store, a staging index, `init/add/commit/checkout` verbs and an HTTP sync protocol — is retired by the owner decision of 2026-10-14. It was built only in a TypeScript prototype, which is deleted, and none of it is built in Rust. This document records what replaced it.

## 1. Problem Statement

An agent must read code, propose a change and get it merged without a working copy to keep in sync. A human must still be able to use any git client on the same repository. Sharp solves both by keeping git's formats as the only store and giving agents verbs that work on objects, not on a checked-out directory (design §2.3).

## 2. Core Concepts

- **Repository** — an ordinary git repository, bare or not, found from `--repo <path>` or the current directory. It holds every object and ref Sharp uses.
- **Object** — a git blob, tree, commit or tag, with Git's id (SHA-1 by default). gitoxide reads and writes them (`crates/sharp/src/gitlib.rs`).
- **Changeset** — a commit built from a parent and a set of files, with no working copy (`write-changeset`, `crates/sharp/src/changeset.rs`).
- **Ref** — a git ref. Every move is a compare-and-swap.
- **Scratch directory** — the only tree that touches disk: the gate's directory under the system temp dir, created by `land` and deleted afterwards.
- **`.sharp/`** — optional policy in the repository tree ([`server-config.md`](./server-config.md) §2). It is not a shadow of anything.

## 3. Architecture / Design

### 3.1 Layout

There is no `.sharp/` shadow layout. The repository's own git directory holds objects and refs. Sharp's local runtime state, such as the open-task file and the gate's cargo cache, lives under `<git-dir>/sharp/` (design §4).

### 3.2 Working-tree state machine

None. An agent reads with `read` and `tree`, writes with `write-changeset`, and receives commit ids. A human who wants a working tree uses any git client on the same repository.

### 3.3 Sync protocol

`clone`, `fetch` and `push` speak git's transport through gitoxide, plus Sharp's own send-pack (`crates/sharp/src/transport.rs`). `push` only fast-forwards. See [`git-interop.md`](./git-interop.md).

## 4. API / Interface

The verbs of design §10, listed with one example each in [`../README.md`](../README.md). There are no HTTP endpoints.

## 5. Example: read → change → land

```sh
sharp read main src/lib.rs
sharp write-changeset --parent main --add src/lib.rs=/path/to/lib.rs --branch feat
sharp projection feat --target main
sharp land feat --no-push
```

## 6. Tradeoffs

- **No working copy for agents.** Nothing to keep in sync, nothing to clean up, and no partial state after a crash. A tool that needs files on disk must materialise them itself.
- **Local repository, not a shared remote store.** Every agent on a host shares one repository. Agents on different hosts meet through an ordinary git remote.

## 7. Known Limitations

- `write-changeset` cannot create a root commit (design §16.2, item 8).
- Transport does not carry Sharp's notes, operation log or episode refs (design §16.2, item 7).
- `watch` exits 64 (design §16.2, item 1).
