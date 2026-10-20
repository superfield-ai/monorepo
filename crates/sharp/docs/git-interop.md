# Sharp Git Interoperability

Reference for how Sharp works with git and with git hosts. For the protocol specification see whitepaper.md, "Git interop". The design of record is [`git-backed-design.md`](./git-backed-design.md) §2 and §3.

A Sharp repository **is** a git repository. Sharp stores blobs, trees, commits, refs and notes in git's own formats through the gitoxide library, and never runs the `git` program (design §2.4). Any git client, including GitHub, reads a repository Sharp has worked on without change. There is no import step and no export step, because there is nothing to translate.

The bounded `sharp git import <url>` and `sharp git export <branch> <url>` operations of the retired design are deleted, together with their modules `git_interop.rs` and `git_canonical.rs` and the Postgres store they filled (design §14).

---

## Working with an existing git repository

Run `sharp` inside any clone, or point it at one with `--repo <path>`. It needs no configuration (design §2.2). `.sharp/` is optional and holds only policy ([`server-config.md`](./server-config.md) §2).

## Moving objects between hosts

Three verbs move objects (`crates/sharp/src/transport.rs`):

```bash
sharp clone file:///srv/remote.git clone1
sharp --repo clone1 fetch origin
sharp --repo clone1 push origin feat
```

- A remote on the same machine, a path or `file://`, is served with no subprocess: objects are copied between object databases and refs move by compare-and-swap.
- Other URLs go through gitoxide's transport, plus Sharp's own send-pack for `push`. `git://` is verified (design §16.1). The `http(s)` transport is compiled in and no test verifies it.
- `push` only fast-forwards the remote ref. A non-fast-forward is refused with exit 2 before any object is sent. There is no force push. A lost remote race exits 3.
- Every ref moved locally is recorded in the operation log `refs/sharp/ops`.

### What travels and what does not

Branches, tags (annotated tags as tag objects) and tracking refs travel. Sharp's own refs do not: the notes under `refs/notes/sharp/*`, the operation log, projections and episodes stay in the repository that wrote them (design §16.2, item 7). Which Sharp refs a remote should carry is an open owner decision.

`push` takes a ref name, not a `src:dst` refspec (design §16.2, item 8).

### What Sharp refuses

Submodules, history rewrites, force pushes and working-copy manipulation are refused ([`../README.md`](../README.md), "Refused operations"). Git LFS pointer files are ordinary blobs. Sharp never fetches LFS content.

---

## The Playback Guarantee

The user-facing contract: **a stock `git` client reads every commit Sharp wrote, byte for byte.** It holds by construction:

1. gitoxide writes Git-canonical bytes, so object ids are the ones Git computes.
2. Sharp never rewrites a commit, so signatures on existing commits stay valid.
3. Sharp's merge commits are ordinary two-parent git commits. There is no linear-only rule.

Every verb was exercised with `git` absent, and `git fsck --strict` was clean afterwards in every repository (design §16.1). The confounding-merge corpus (`crates/sharp/tests/confound/run.sh`) shadows the `git` binary, so a Sharp that shells out to git fails it.

---

## SHA-1DC

Sharp uses Git's object ids, SHA-1 by default (design §3). gitoxide's hasher `gix-hash` uses `sha1dc`, the collision-detecting variant Git itself uses, for every id it computes. Native SHA-256 object ids and JSON commits are retired (owner decision 2026-10-14, design §17).

---

## The Git codec

Sharp writes no object bytes of its own. gitoxide serializes and parses blobs, trees, commits, tags, packs and indexes. Only `crates/sharp/src/gitlib.rs` talks to gitoxide (design §3). Every other module goes through it.

This follows the buy-versus-build rule of `docs/engineering-strategy.md` section 3: git's object, pack and index formats are stable, public and stateless, so the codec is imported rather than written.

**Tests.** `gitlib.rs` unit tests such as `blob_tree_commit_roundtrip` check reads and writes against the object database. `cargo test -p sharp` runs them in the gate of record (`docs/engineering-strategy.md`, "What CI evidence covers"). The former codec tests, which built repositories with the `git` binary, are deleted with `git_interop.rs`.
