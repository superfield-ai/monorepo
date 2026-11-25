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

### What is preserved

| Item                           | Preserved | Notes                                                                                                    |
| ------------------------------ | --------- | -------------------------------------------------------------------------------------------------------- |
| Full DAG                       | Yes       | Multi-parent merge commits are preserved with all parents in original order. History is never flattened. |
| Tags (lightweight)             | Yes       | Imported as refs under `refs/tags/`.                                                                     |
| Annotated tags                 | Yes       | Tag objects are stored as first-class objects (kind `tag`) with their signature bytes intact.            |
| Signed commits (`gpgsig`)      | Yes       | The `gpgsig` header is part of the commit object bytes Sharp hashes. Signatures survive import → export. |
| HEAD                           | Yes       | Including its symbolic target (`refs/heads/<default-branch>`).                                           |
| `refs/heads/` and `refs/tags/` | Yes       | All branches and tags.                                                                                   |
| Canonical object bytes         | Yes       | Blobs, trees, and commits are stored byte-for-byte as Git canonicalizes them; SHAs are stable on export. |

### What is not preserved

| Item                        | Status       | Notes                                                                                                                                                                                                                                                                                                                                           |
| --------------------------- | ------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Submodules                  | Partial (v1) | Gitlinks (mode `160000`) are preserved as tree entries. Sharp does not recursively ingest the submodule.                                                                                                                                                                                                                                        |
| Git LFS                     | Partial (v1) | LFS pointer files are ingested as ordinary blobs. The underlying large objects are not fetched.                                                                                                                                                                                                                                                 |
| Non-standard ref namespaces | Not imported | Notes (`refs/notes/`), replace refs (`refs/replace/`), forge-specific PR refs — not imported in v1. `clone` and `fetch` read only `refs/heads/` and `refs/tags/`. Sharp never applies a replace ref when it reads an object, so each object keeps the bytes of its own id. The same test proves none of the three namespaces reaches the clone. |

`clone` and `fetch` emit no warning for submodules or LFS pointers. `crates/sharp/tests/git_roundtrip.rs` pins this behaviour: a gitlink survives clone and push as a `160000` entry, and an LFS pointer survives as a plain blob with the same id.

Once imported, the repository lives in Sharp. Continued work — commits, branches, merges, agent episodes — happens against Sharp's substrate. There is no automatic re-pull from the source remote. If upstream advances, run another targeted import.

---

## `sharp git export <branch> <url>`

Pushes a completed **linear** Sharp branch to a Git remote as a one-shot backup or sharing operation.

```bash
sharp git export main https://github.com/example/my-repo
```

Sharp builds a fresh `git` bare repository on disk, writes byte-canonical Git objects for every commit on the branch, and uses `git push` for the wire work.

### Linear-only constraint

A branch is exportable if and only if every commit on it has at most one parent reachable from the export tip. Branches with internal merge commits are refused.

To export a branch that has merges, flatten it first:

```bash
sharp export-flatten main --output main-linear
sharp git export main-linear https://github.com/example/my-repo
```

The linear constraint is what makes export deterministic and SHA-stable: every commit Sharp emits has a single parent, so the hash Sharp computes is identical to what the remote computes from the same canonical bytes.

### Byte-identical SHA guarantee

Sharp emits exact Git object bytes:

- Correct tree-entry sort (Git's "directory sort" quirk: entries sorted as if directories had a trailing `/`).
- Exact mode strings: `100644`, `100755`, `120000`, `160000`, `40000` (no leading zero on directory mode).
- Commit header lines in canonical order: `tree`, `parent` (zero or more), `author`, `committer`, optional `gpgsig` and other extension headers, blank line, message body.
- Trailing newline on commit objects.

The SHAs Sharp stores are therefore the same SHAs the Git remote computes. A round-trip — import from GitHub, export back to GitHub — produces stable, matching SHAs without a side-table mapping.

### What exports and what does not

| Data                          | Exports? | Notes                                                                                |
| ----------------------------- | -------- | ------------------------------------------------------------------------------------ |
| Commit graph and source trees | Yes      | All commits on the linear branch and all reachable trees/blobs.                      |
| Annotated tags                | No (v1)  | Only the named branch is pushed. Tags may be added in a future release.              |
| Signed commits (imported)     | Yes      | The `gpgsig` bytes are part of the stored commit object and export verbatim.         |
| Commits authored in Sharp     | Unsigned | Sharp does not hold the operator's GPG/SSH key; Sharp-authored commits are unsigned. |
| Episode metadata              | No       | Episodes, semantic representations, and commit metadata are Sharp-native.            |
| Mutable annotations           | No       | Review status, eval labels, redaction records — none of this appears on the remote.  |

Export is one-shot, not a subscription. Re-running the command after further work pushes the updated branch state.

---

## The Playback Guarantee

The user-facing contract: **a stock `git` client reads every commit Sharp wrote, byte for byte.** It holds by construction:

1. gitoxide writes Git-canonical bytes, so object ids are the ones Git computes.
2. Sharp never rewrites a commit, so signatures on existing commits stay valid.
3. Sharp's merge commits are ordinary two-parent git commits. There is no linear-only rule.

The guarantee is enforced by the round-trip suite in `crates/sharp/tests/git_roundtrip.rs`, which `forgectl ci` runs with the rest of Sharp's default-feature tests. It builds five pinned fixture repositories with the `git` binary under a fixed identity and fixed dates, and asserts each fixture's tip id so a drifting fixture fails. The fixtures cover tree-sort and file modes, merge commits with two and three parents, lightweight, annotated and nested tags, a hand-written `gpgsig` header, gitlinks, an LFS pointer, `refs/notes`, `refs/replace`, `refs/pull`, and delta-packed history. Each fixture is cloned with `gitlib::clone_bare`, every branch and tag of the clone is pushed to a fresh bare repository with `gitlib::push`, and the suite compares the id, type and bytes of every object reachable from the fixture's branches and tags, rehashes each one, and runs `git fsck --strict` on the result. The `git` binary is the oracle only. The suite uses small constructed fixtures, not ten open-source repositories. A test that corrupts one object in the clone proves the comparison fails.

Every verb was exercised with `git` absent, and `git fsck --strict` was clean afterwards in every repository (design §16.1). The confounding-merge corpus (`crates/sharp/tests/confound/run.sh`) shadows the `git` binary, so a Sharp that shells out to git fails it.

---

## SHA-1DC

Sharp uses Git's object ids, SHA-1 by default (design §3). gitoxide's hasher `gix-hash` uses `sha1dc`, the collision-detecting variant Git itself uses, for every id it computes. Native SHA-256 object ids and JSON commits are retired (owner decision 2026-10-14, design §17).

---

## The Git codec

Sharp writes no object bytes of its own. gitoxide serializes and parses blobs, trees, commits, tags, packs and indexes. Only `crates/sharp/src/gitlib.rs` talks to gitoxide (design §3). Every other module goes through it.

This follows the buy-versus-build rule of `docs/engineering-strategy.md` section 3: git's object, pack and index formats are stable, public and stateless, so the codec is imported rather than written.

**Tests.** `gitlib.rs` unit tests such as `blob_tree_commit_roundtrip` check reads and writes against the object database. `cargo test -p sharp` runs them in the gate of record (`docs/engineering-strategy.md`, "What CI evidence covers"). The former codec tests, which built repositories with the `git` binary, are deleted with `git_interop.rs`.
