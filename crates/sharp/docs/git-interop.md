# Sharp Git Interoperability

Reference for `sharp git import` and `sharp git export`. For the protocol specification see whitepaper §7 and engineering-plan §8.

Sharp's relationship to Git is **bounded and one-shot in each direction**. Sharp is not a Git server, not a Git client, and does not implement bidirectional sync. The two operations exist so that existing Git repositories can be adopted into Sharp without information loss, and so that completed work in Sharp can be backed up or shared on standard Git remotes (GitHub, GitLab, etc.).

---

## `sharp git import <url>`

Ingests an existing Git repository into Sharp, preserving the full object graph.

```bash
sharp git import https://github.com/example/my-repo
```

Sharp shells out to stock `git clone --mirror` for the network and pack work (Sharp does not implement the Git wire protocol), then walks the resulting object database into Sharp's CAS.

### How import reads the object store

Import reads the object database on disk. It runs no `git` subprocess for this step.

- Loose objects under `objects/<xx>/` are inflated. The size in each header must match the payload.
- Every pack under `objects/pack/` is opened with its index. The index and the pack must agree on the object count.
- Delta objects of both kinds are resolved: `OFS_DELTA` and `REF_DELTA`.
- Version 1 and version 2 indexes are read. Version 2 indexes with 64-bit offsets are read too.
- Every object is hashed again and must match its id. The hash is collision-detecting SHA-1.
- An object stored both loose and packed is imported once.

Any object that cannot be read or verified fails the import. Nothing is skipped. Objects stored before the failure stay stored. A rerun is idempotent.

A repository that borrows objects through `objects/info/alternates` is refused. Its objects live outside the repository. Run `git repack -a -d` and remove the alternates file first.

Import reads SHA-1 repositories only. Import of a repository initialized with `objectformat=sha256` is not built yet.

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

| Item                        | Status       | Notes                                                                                                                                                                                                                                  |
| --------------------------- | ------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Submodules                  | Partial (v1) | Gitlinks (mode `160000`) are preserved as tree entries. Sharp does not recursively ingest the submodule.                                                                                                                               |
| Git LFS                     | Partial (v1) | LFS pointer files are ingested as ordinary blobs. The underlying large objects are not fetched.                                                                                                                                        |
| Non-standard ref namespaces | Not imported | Notes (`refs/notes/`), replace refs (`refs/replace/`), forge-specific PR refs — not imported in v1. `clone` and `fetch` read only `refs/heads/` and `refs/tags/`. The same test proves none of the three namespaces reaches the clone. |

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

Any stock `git` client can clone an exported Sharp branch and check out every commit, byte-for-byte:

```bash
git clone https://github.com/example/my-repo cloned
cd cloned
git log refs/heads/main          # every commit is present and in order
git checkout <any-sha-on-branch> # produces a working tree identical to sharp checkout
```

This guarantee holds because:

1. Sharp stores Git-canonical bytes. The object SHAs Sharp computes match what Git computes.
2. Export is linear-only. A `git clone` of the exported remote sees a normal linear history with no merge commits from Sharp's internal machinery.
3. Signed-commit signatures (from imported commits) verify against the same bytes, in the same tools, before and after the round-trip.

The guarantee is enforced by the round-trip suite in `crates/sharp/tests/git_roundtrip.rs`, which `forgectl ci` runs with the rest of Sharp's default-feature tests. It builds five pinned fixture repositories with the `git` binary under a fixed identity and fixed dates, and asserts each fixture's tip id so a drifting fixture fails. The fixtures cover tree-sort and file modes, merge commits with two and three parents, lightweight, annotated and nested tags, a hand-written `gpgsig` header, gitlinks, an LFS pointer, `refs/notes`, `refs/replace`, `refs/pull`, and delta-packed history. Each fixture is cloned with `gitlib::clone_bare`, every branch and tag of the clone is pushed to a fresh bare repository with `gitlib::push`, and the suite compares the id, type and bytes of every object reachable from the fixture's branches and tags, rehashes each one, and runs `git fsck --strict` on the result. The `git` binary is the oracle only. The suite uses small constructed fixtures, not ten open-source repositories. A test that corrupts one object in the clone proves the comparison fails.

---

## SHA-1DC

Sharp uses Git's content-addressing hash (SHA-1 by default). Every SHA-1 object id Sharp computes uses SHA-1DC, the collision-detecting variant Git itself uses. That covers verification on import, ids written on export, and ids from `git_canonical::hash_object`. An object that triggers collision detection is refused. There is no bypass. The former `SHARP_ALLOW_RAW_SHA1` development flag is gone.

Repositories initialized with `objectformat=sha256` use SHA-256 throughout. SHA-1DC does not apply to them. The `algo` column on each object row records which hash algorithm was used, supporting mixed-algorithm repositories during the SHA-1 → SHA-256 ecosystem transition.

---

## The Git codec

Sharp does not hand-write the Git codec. It imports it from gitoxide.

| Crate        | What Sharp uses it for                                                          |
| ------------ | ------------------------------------------------------------------------------- |
| `gix-hash`   | Object ids. SHA-1 runs through `sha1dc`, which detects collision attacks.       |
| `gix-object` | Loose object headers, and encoding and decoding of trees, commits, and tags.    |
| `gix-actor`  | Parsing and writing the signature lines of commits and tags.                    |
| `gix-pack`   | Pack indexes (v1, v2, and 64-bit offsets), pack entries, and delta resolution.  |
| `gix-zlib`   | The inflater `gix-pack` takes. Loose objects still use `flate2`, already a dep. |

`gix-pack` is built without default features. That drops pack generation and streaming input. The `pack-cache-lru-dynamic` feature is on. With it, long delta chains decode each base once. `cargo tree` shows no network, async, or TLS crate under these. The full `gix` crate is not used. It would add repository discovery, config, refs, and transport. Sharp needs none of them.

**The deciding step.** The procedure is "Buy versus build" in `docs/engineering-strategy.md` section 3.

- Step 3 keeps Sharp's versioned store in-house. It is one of the hard parts. So `git_interop` keeps the store logic: which objects to read, how to verify them, how they land in `sharp.git_objects`, and the linear-export rule. `git_canonical` keeps Sharp's own types and rules: the five tree modes, and the refusal of `/` and NUL in tree names.
- Steps 4 and 5 decide the codec under it. The Git object, pack, and index formats are stable and bound to Git's public format. The codec holds no state. It is inert computation. So it is imported, not written. The hand-written reader this replaced skipped delta objects and 64-bit offsets without saying so. It also hashed with plain SHA-1.

**Object id compare.** `git_canonical::id_equal` is a plain compare. It makes no constant-time claim. Object ids are public content addresses. Anyone with the content can compute the id. A timing difference leaks nothing secret. So `subtle` is not needed here. A constant-time compare belongs where a secret is compared, such as a token or a MAC.

**Tests.** `crates/sharp/tests/git_codec.rs` builds repositories with the `git` binary. It packs them with `git gc --aggressive` into `OFS_DELTA` and into `REF_DELTA` entries. It re-indexes one pack so most offsets are 64-bit. It re-indexes another in index format 1. Each test checks every object against `git cat-file`. The objects are written back. `git fsck --strict` accepts them. Every tree, commit, and tag also decodes into Sharp's types and encodes back to the same bytes. Dropping delta handling fails five of these tests. Each failure names the 42 missing delta objects. The database test `git_import_of_delta_packed_repo_then_export` in `tests/integration.rs` runs the same check through import and export.
