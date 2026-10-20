# Storage Substrate: A Bare Git Repository Plus a Rebuildable Index

> **Owner decision, 2026-10-14 (review-docs-018).** Sharp's substrate contract is a bare git repository plus a rebuildable index. §4 states the contract. The design of record is [`git-backed-design.md`](./git-backed-design.md). Where the two disagree, that document wins.

Sharp keeps every durable fact in one git repository, in git's own formats. Anything that answers a query faster than a walk of that repository is an index, and an index is a cache. This document states that contract and the reasons for it.

The document once argued for a single queryable database substrate with one maintained implementation behind a loosely coupled boundary. That argument is retired, with [`postgres-storage-plugin.md`](./postgres-storage-plugin.md), and §3 says what replaced each part of it.

---

## 1. The store is git

A Sharp repository **is** a git repository ([`git-interop.md`](./git-interop.md)). Sharp reads and writes it through gitoxide and never runs the `git` program ([`git-backed-design.md`](./git-backed-design.md) §2.4 and §3).

- **Objects.** Blobs, trees and commits live in git's object database, loose and packed. Object ids are git's ids, SHA-1 by default, SHA-256 only where git's own object-format transition puts a repository ([`git-backed-design.md`](./git-backed-design.md) §3).
- **Refs.** Branches, tags and Sharp's own refs under `refs/sharp/*` move by compare-and-swap in a gitoxide ref transaction.
- **Data attached to an object.** Footprints, conflict terms, resolutions, symbols and drift are git notes under `refs/notes/sharp/*`.
- **Episodes and the operation log.** Each is an append-only tree on its own ref, `refs/sharp/episodes/<id>` and `refs/sharp/ops` ([`git-backed-design.md`](./git-backed-design.md) §8.1 and §9).

[`git-backed-design.md`](./git-backed-design.md) §4 lists every ref Sharp owns and whether it is rebuildable.

## 2. The two planes

Sharp's storage serves two concerns. The contract treats them differently.

### 2.1 The object and ref plane is the repository

Content-addressed objects plus a small mutable ref namespace with compare-and-swap is exactly git's model. Nothing about it needs a relational engine. Sharp adds no second store for it, so no object, ref or note exists anywhere but the repository.

### 2.2 The retrieval plane is an index

Some questions select across the corpus rather than look up one key: "every failed sibling of this task on this model", "every episode that touched this path", "every projection in dilemma". Git answers them by walking refs and trees. Where the walk is too slow, an index answers them instead.

An index may live in memory or in SQLite. It holds nothing the repository does not. Deleting it loses nothing, and a walk of the refs rebuilds it. The in-memory episode index of [`git-backed-design.md`](./git-backed-design.md) §9 is the one index Sharp builds today, and it is never persisted.

### 2.3 The algebra is Rust, above the store

The conflict-term algebra (`jj-adoption.md` §4), the serializability check (`semantic-patches.md` §3), the merge paths (whitepaper.md, "The merge paths as built") and dilemma resolution run in Rust over objects the store hands up. The store holds data. It hosts no computation, no trigger and no stored procedure.

## 3. What the retired argument became

| Retired claim                                                      | Position now                                                                                                                     |
| ------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------- |
| All repository state lives in one queryable database               | All durable state lives in one git repository (§1).                                                                              |
| One maintained database implementation, others left to outsiders   | The git repository is the substrate, not an alternative to one. There is no storage plugin boundary.                             |
| A relational engine is the scale floor for corpus-scale retrieval  | Retrieval is served by a rebuildable index (§2.2). [`git-backed-design.md`](./git-backed-design.md) §15 holds the scale posture. |
| Provenance in git notes and side refs is too weak to select across | Provenance lives in notes and refs. Selection across it is the index's job, and the index is rebuilt from them.                  |
| Git and git metadata are an admissible but unsupported substrate   | They are the only substrate.                                                                                                     |

## 4. What Sharp commits to

Owner decision, 2026-10-14, superseding the database-only commitments this section used to make (review-docs-018): **Sharp's substrate contract is a bare git repository plus a rebuildable index.**

- **The repository is the only store.** Blobs, trees, commits, refs, notes and packfiles live in a standard `.git` directory, in git's own formats, read and written through gitoxide ([`git-backed-design.md`](./git-backed-design.md) §1 and §3).
- **Anything else is an index, and an index is a cache.** An index may live in SQLite or in memory. It holds nothing the repository does not, so deleting it loses nothing and a rebuild from the refs restores it. The in-memory episode index of [`git-backed-design.md`](./git-backed-design.md) §9 is one such index.
- **No database in a repository's substrate.** Sharp has no Postgres schema and no reference implementation on any database. [`postgres-storage-plugin.md`](./postgres-storage-plugin.md) is retired.
- **One narrower role is outside this contract.** The organisation workspace is a coordination layer that never stores code. Its preferred backend is Postgres, and a git remote is its fallback ([`workspace-backend.md`](./workspace-backend.md)). A single repository needs no workspace.

The commitments this section made before 2026-10-14 are retired: one maintained database substrate, a loosely coupled storage boundary around it, and alternative substrates as an outside direction. The git repository is no longer an alternative. It is the substrate.
