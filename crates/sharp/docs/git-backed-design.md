# Sharp on Git: The Simplest Possible VCS

_Status: design of record, owner decision 2026-10-14. Nothing in this document is implemented. Every section names the module it replaces in `crates/sharp/src`._

## 1. The decision

Sharp is the simplest possible version control system for agent-authored code. One git repository is the only store. There is no Postgres, no second object format and no second hash. Everything Sharp adds is either a git ref, a git object, or a cache that can be rebuilt from them.

There is no Sharp server. Sharp is a CLI and a library that run git plumbing against a repository's object database. It works inside any existing clone, including one cloned from GitHub today. The git remote is the only server, and the remote's refusal of a non-fast-forward push is the compare-and-swap. Nothing new is hosted, installed as a daemon, or operated. This is what makes adoption a `cargo install`, not a migration.

The decision rests on four findings from the 2026-10-13 review and the Scion comparison ([`comparison-to-anthropic-scion.md`](./comparison-to-anthropic-scion.md)):

1. Every shipped Sharp capability had a cheaper git-native equivalent, and every unique capability was unbuilt.
2. The industry's agent-versus-git pain is the working copy and merge mechanics, not git's object store.
3. Native Sharp commits could not be exported, so adoption was a one-way door.
4. The target customer has no engineers and cannot operate a bespoke store.

Superseded by this decision: the Postgres schema `sharp`, the SHA-256 native ids, the JSON commit records, [`postgres-storage-plugin.md`](./postgres-storage-plugin.md), and the "single queryable substrate" argument in [`storage-substrate.md`](./storage-substrate.md). The semantic-merge thesis of the whitepaper is unchanged. The merge still happens at symbol altitude. Only the floor under it changes.

## 1.1 Riding git's rails

Owner assumption, 2026-10-14: Sharp rides on the existing git rails until a better rail exists. Git repositories, git remotes, GitHub and its branch protection, packfiles, and the git CLI are the substrate. Sharp adds verbs on top and invents nothing underneath. When a limit appears, the first move is a better use of git, the second is a better git remote, and only the last is a different store. Scion's write-up gives the same advice to everyone outside the largest monorepos ([`comparison-to-anthropic-scion.md`](./comparison-to-anthropic-scion.md), §7).

## 1.2 Standalone

Owner decision, 2026-10-14: Sharp ships as one standalone program that is useful on its own, with no other Superfield tool present. The rules that follow from that:

- `cargo install sharp` or one static binary. Git is the only runtime dependency. Language servers are optional and detected at run time.
- `sharp` runs inside any clone with no configuration. `.sharp/` is optional and holds only policy: resources, size limits, task declarations.
- No verb imports forgectl, nexum, melt or sf-db. Anything a planner supplies, such as a task's declared paths, arrives as command-line input or a file under `.sharp/tasks/`. forgectl is one client among any.
- Episodes do not need a harness. `sharp task start`, `sharp read`, `sharp task touch` and `sharp task finish` record the task from the command line. A harness that wants richer episodes writes the same refs through the library.
- Every verb has a machine-readable output, so any agent, including one driven by a plain shell tool, can use it. An MCP server is a thin adapter over the same verbs.
- The dogfood repository is this monorepo, and the first external user is any agent working in any git repository.

## 2. What git provides for free

| Need                       | Git mechanism                                                  | Replaces in the crate                        |
| -------------------------- | -------------------------------------------------------------- | -------------------------------------------- |
| Content-addressed objects  | blobs, trees, commits, packfiles, GC                           | `object.rs`, `workspace.rs`, `sharp.objects` |
| Compare-and-swap on refs   | `git update-ref <ref> <new> <old>`                             | `refs.rs::update_ref`, `RefCasFailed`        |
| Merge without a checkout   | `git merge-tree --write-tree`                                  | `projections.rs::combine_text`               |
| Merge base                 | `git merge-base`, `commit-graph` generation numbers            | the base-equals-target approximation         |
| Path history and blame     | `git log -- path`, `git blame`, `commit-graph --changed-paths` | `commit_paths`                               |
| Changed-path list          | `git diff-tree -r --no-commit-id`                              | `commit_paths` population                    |
| Batch object reads         | `git cat-file --batch`                                         | one-row-per-object loads                     |
| Import and export          | `git fetch`, `git push`                                        | `git_interop.rs`, `git_canonical.rs`         |
| Multi-parent merge commits | `git commit-tree -p a -p b`                                    | single-parent JSON commits                   |
| Hash                       | SHA-1 with collision detection, SHA-256 per git's transition   | the two SHA-256 schemes                      |

## 3. Changesets

A changeset is the unit of agent work, as in Scion: a parent commit, a list of changed paths with blob ids, and provenance. In Sharp on git a changeset is a commit, built by the `sharp` CLI in the repository's object database from the parent tree, with no working copy:

```sh
oid=$(git hash-object -w --stdin < file)              # per changed file

export GIT_INDEX_FILE=$(mktemp)
git read-tree "$parent"
printf '100644 blob %s\t%s\n' "$oid" "src/lib.rs"     | git update-index --index-info
printf '0 %s\t%s\n' 0000000000000000000000000000000000000000 "old/path.rs" | git update-index --index-info
tree=$(git write-tree)
commit=$(git commit-tree "$tree" -p "$parent" -F message)
```

Provenance travels as commit trailers: `Agent:`, `Model:`, `Harness:`, `Episode:`. The changed-path list is `git diff-tree`. No table stores it.

An agent never checks out. It sends changed files and receives a commit id. `commit.rs` becomes this writer.

## 4. Projections

For each `(branch, target)` pair, `sharp projection` runs:

```sh
git merge-tree --write-tree -z --name-only "$branch_tip" "$target_tip"
```

Exit 0 returns a merged tree id. Exit 1 returns the tree plus the conflicted paths. Git finds the merge base, which retires the base-equals-target approximation and the dropped target-side edits it caused.

Only the conflicted paths enter the Tier-1 ladder (`tier1.rs`). The three blobs for each path come from `git cat-file --batch`. A resolved blob is written with `hash-object -w` and overlaid on the merge-tree result through `read-tree`, `update-index` and `write-tree`. Paths the ladder cannot resolve form the dilemma payload.

The result is stored as a ref, `refs/sharp/projections/<branch>`, pointing at a commit of the merged tree, with the status and conflict paths in a git note on that commit. It is a cache. Losing it costs one recompute. Staleness needs no trigger: Sharp owns every ref move, so the request that moves a ref also deletes the projections that depend on it.

## 4.1 Conflicted commits and memoized resolution (from jj)

A clash must never leave the agent holding a broken working copy. It has no working copy. It holds a commit.

**A dilemma is a commit.** When `merge-tree` and the Tier-1 ladder leave paths unresolved, `sharp projection` still writes a projection commit. Its tree is git's own merge-tree output. A note on that commit under `refs/notes/sharp/conflict` holds the **term**: for each unresolved path, the three blob ids (base, ours, theirs), the Tier-1 classification, and a term id that is the hash of the three blob ids. The same three blobs always give the same term id, on any machine.

**Resolution is a changeset.** `sharp dilemma <branch>` prints the terms with the three sides materialised for the agent. The agent writes a resolved file and runs `sharp resolve <term-id> <file>`. Sharp stores the blob, records it under `refs/notes/sharp/resolutions/<term-id>`, appends a resolution changeset to the branch, and recomputes the projection. The resolution is in history, so it survives the agent, the sandbox, and a restart.

**Resolutions propagate.** Every later projection that meets the same term id applies the memoized blob without asking. A fleet pays for each genuine decision once. The memo is a note, so it is rebuildable from the resolution changesets if lost.

**Terms cancel by recomputation.** jj simplifies conflict algebra when a conflicted commit is rebased. Sharp never rebases a conflicted commit. It recomputes the projection from the branch tip and the current trunk. If trunk moved so that the other side now equals the base, the term is gone with no algebra. If a sibling superseded the branch, the projection is deleted. This gives jj's cancellation property for free, at the cost of a recompute, which `merge-tree` makes cheap.

**Recovery recipe for an agent.** On a dilemma: read the terms, resolve the ones it understands, leave the rest, land the landable prefix through fission (§8.2), and record the remainder in the episode. Nothing is lost at any step because every step is a commit.

## 5. The compile gate

The gate is the one place a tree touches disk. `sharp land`, never the agent, materialises the projection tree into a scratch directory:

```sh
git archive "$merged_tree" | tar -x -C "$scratch"
cargo check --manifest-path "$scratch/Cargo.toml"
```

Refusal deletes the scratch directory and leaves nothing behind. This retires the finding that refused merges stayed in the caller's workspace. Pre-merge hooks run here, with the same JSON contract as `hooks.rs`.

## 6. Landing

```sh
merge=$(git commit-tree "$merged_tree" -p "$target_tip" -p "$branch_tip" -F message)
git update-ref refs/heads/main "$merge" "$target_tip"
```

A real two-parent merge commit, landed by git's own compare-and-swap. A loser gets a non-zero exit, its projection is recomputed, and it tries again. No queue holds the tip ([`branch-semantics.md`](./branch-semantics.md), "Landing without a merge queue").

When the repository has a remote, landing ends with `git push origin main`. The remote refuses a non-fast-forward push, which is the same compare-and-swap one hop away. GitHub branch protection, if present, stays in force. Several agents on one machine share one repository and rely on git's ref locks. Several machines share the remote. In neither case does Sharp run as a service.

## 6.1 Operation log and undo (from jj)

Every Sharp verb that moves a ref appends an operation to `refs/sharp/ops`: a commit whose tree holds one file naming the refs it moved, each with the id before and after, the verb, and the episode. The log is linear and its ref moves by compare-and-swap like any other.

`sharp undo` reverses the last operation with `update-ref <ref> <before> <after>`, which fails loudly if anything moved since. `sharp undo --episode <id>` reverses every operation that episode performed, newest first, which is jj's episode-scoped restore. Reversed commits stay addressable by id and keep their notes, so a bad run becomes labelled data instead of lost work.

git's reflog remains underneath as the recovery of last resort.

**Change ids.** The `Change:` trailer is the stable identity jj calls a change id. Fan-out siblings share it. A changeset re-parented by fission keeps it and adds `Supersedes:`. An agent tracks its change, never a commit id.

**Recovery commits are unnecessary.** jj snapshots a crashed workspace into a recovery commit. Sharp agents have no workspace. Every `write-changeset` is already a durable commit, so a crash loses at most the work since the last write, which the agent chooses by how often it writes.

## 7. Episodes

Episodes are the one thing git does not already model. They live under refs:

```
refs/sharp/episodes/<episode-id>
  meta.json          agent, model, harness, tool versions, decoding params, parent commit
  events/0001.json   prompt, tool call, tool result, intermediate patch, validation, judge
  events/0002.json
  links.json         sibling, retry-of, replay-of, superseded-by
```

Each append is a new commit on the episode ref. Redaction is a commit that replaces the blob and names who redacted it, so the audit trail is the ref's own history. The promoted commit carries `Episode:` in its trailer, which is the link in the other direction. Failed siblings stay under their own refs, which is the negative-example corpus the whitepaper describes.

A query such as "every failed sibling of this task on this model" needs an index. The index is SQLite or in memory, built by walking `refs/sharp/episodes/*`, and deleted without loss. Nexum integration is out of scope.

## 8. The agent interface

Four verbs on the `sharp` CLI, matching the whitepaper's kernel, each run inside the repository:

- `read <ref> <path>` and `tree <ref>`, served by `cat-file --batch`.
- `write-changeset {parent, files, trailers}` returns a commit id.
- `projection <branch>` returns `clean`, `dilemma` with named paths, or `stale`.
- `land <branch>` runs the gate, then the compare-and-swap.

A task that needs tests runs them in the same scratch sandbox as the gate, from a tree id. The agent never owns a checkout.

Projections are computed on demand. `merge-tree` is cheap enough that no background refresh is needed. A `sharp watch` loop that recomputes projections on every ref move is an optional convenience, not a service the design depends on.

## 8.1 The monorepo projection

Owner decision, 2026-10-14: an organisation with many repositories gets one view of all of them, the way Scion's monorepo gives Anthropic one view, without merging any history. The view is a projection: derived, rebuildable, and read through the same verbs as any repository.

**Building the view.** A projection repository `org/` lists its members in `.sharp/mono.toml`: a name, a source (local path or remote URL, fetched into a bare clone), and a ref. Its object database reaches every member's objects through `objects/info/alternates`, so nothing is copied. The view commit is built with no working copy:

```sh
export GIT_INDEX_FILE=$(mktemp)
for member in $(sharp mono members); do
  git read-tree --prefix="$member/" "$(sharp mono ref "$member")"
done
tree=$(git write-tree)
commit=$(git commit-tree "$tree" -p "$(git rev-parse refs/sharp/mono/main)" -F message)
git update-ref refs/sharp/mono/main "$commit" "$old"
```

Only the root tree is new. Every member subtree is shared by id with the member repository. Rebuilding after a member ref moves costs one `read-tree` per member and one `write-tree`. The commit message records each member's ref and commit, so the view is reproducible from its own history.

**Reading.** `sharp read mono:main <member>/<path>`, `git grep` across the whole tree, and `git log -- <member>/<path>` over the view's history all work unchanged. An agent reads only the paths it needs through `cat-file`, so the view is sparse by construction. There is no fully materialised copy anywhere, which is the property Scion names.

**Writing.** A changeset against the view is split by its top-level prefix into one changeset per member repository. Each lands in its member with that member's compare-and-swap and that member's remote. The view is rebuilt afterwards. The `Change:` trailer carries one id across every member commit, which is the cross-repository change that [`monorepo-isolation.md`](./monorepo-isolation.md) proposes as the unit. Landing across members is ordered and recorded, not atomic. Git remotes offer no cross-repository transaction, and Sharp does not pretend to one. A member that refuses leaves the earlier members landed and the change marked partial in its episode.

**Mergeability.** A projection of a cross-member branch is the conjunction of `merge-tree` per member. One dilemma anywhere is a dilemma for the change.

**Why not submodules or subtree.** Submodules record pointers and need a checkout per member, which is the working copy the design removes. Subtree merges rewrite history into one repository, which is the migration the rails assumption forbids. The projection is a tree of trees, which git already understands.

## 8.2 Reconciliation with the whitepaper

The whitepaper makes sixteen promises. The git-backed plan as first drafted kept the storage-level ones and said nothing about the rest. The rest are the promises that make agentic development faster and conflict-free. This section states, for each promise, what the plan keeps, what it drops, and how the promise is delivered on git rails. "Notes" below means `git notes`, which attach data to any object by id and are a rebuildable cache.

| Whitepaper promise                                           | In the first draft   | On git rails                                                                                                                                                                                                                                                                                                                                                                |
| ------------------------------------------------------------ | -------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Content-addressed snapshots as the root                      | Kept                 | Git trees.                                                                                                                                                                                                                                                                                                                                                                  |
| Six-verb kernel, workflows composed on the client            | Kept                 | `sharp` verbs over plumbing.                                                                                                                                                                                                                                                                                                                                                |
| No-non-compiling merge                                       | Kept                 | The gate of §5.                                                                                                                                                                                                                                                                                                                                                             |
| Continuous speculative merge, landing is promotion           | Kept                 | `merge-tree` and `commit-tree` plus `update-ref`.                                                                                                                                                                                                                                                                                                                           |
| Landing without a merge queue                                | Kept                 | §6.                                                                                                                                                                                                                                                                                                                                                                         |
| Git interop with byte-identical ids                          | Kept, trivially      | It is git.                                                                                                                                                                                                                                                                                                                                                                  |
| Episodes: provenance, failed siblings, replay, redaction     | Kept, weaker queries | Refs of §7. Queries through a rebuilt SQLite index.                                                                                                                                                                                                                                                                                                                         |
| Footprints: read and write sets per operation                | Dropped              | **Write set** is `diff-tree` of the changeset. **Read set** is captured, not reconstructed: every `sharp read` during a task is recorded by Sharp itself, and a harness that reads files directly may report its reads through `sharp task touch`. Stored as a note on the commit under `refs/notes/sharp/footprint`. Path level first, symbol level when extractors exist. |
| Independence certificate, tri-state                          | Dropped              | Intersection of footprints. Empty is independent. Non-empty is dependent. A language with no extractor yields unknown, treated as dependent.                                                                                                                                                                                                                                |
| Semantic representations keyed by object id                  | Dropped              | Notes on blob ids under `refs/notes/sharp/symbols`, written by tree-sitter or rust-analyzer in the gate sandbox. Rebuildable.                                                                                                                                                                                                                                               |
| Resource-extended footprints across language seams           | Dropped              | `.sharp/resources.toml` maps paths to resources: schema files, config keys, proto files, migrations. Two changesets touching one resource interfere regardless of language.                                                                                                                                                                                                 |
| Dynamic phases: admission by disjoint footprints             | Dropped              | `sharp admit <task>`: the task's declared paths, given on the command line or in `.sharp/tasks/<id>.toml`, against the footprints of in-flight changesets. A planner such as forgectl is one client that supplies the paths. This is the prevention the goal requires.                                                                                                      |
| Branch fission: land the landable prefix                     | Dropped              | `merge-tree` each changeset of the branch onto trunk in order. Those that merge clean and avoid the conflict set land. The rest are re-parented onto the new trunk with `merge-tree --merge-base=<parent>`, committed as new changesets carrying `Supersedes:`. No working copy.                                                                                            |
| The plan loop: footprint hypothesis updated by measurement   | Dropped              | After landing, compare the task's declared paths with `diff-tree`. `sharp task drift <id>` prints the difference. A planner reads it and tightens its plan. Sharp stores the drift as a note and takes no planning decision itself.                                                                                                                                         |
| Oracle discipline, warm language servers                     | Deferred             | Language servers run in the gate sandbox from a tree id. Warming per `(feature, target)` is an optimisation, not a promise.                                                                                                                                                                                                                                                 |
| The queryable-substrate moat: joins across objects, episodes | Dropped on purpose   | Notes plus `git log --format` plus the rebuilt index. Weaker ad-hoc queries, accepted.                                                                                                                                                                                                                                                                                      |
| A concurrency runtime for the development plan               | Dropped by omission  | The four rows above (footprints, certificate, admission, plan loop) are the runtime. `sharp` holds the footprints and answers admit and drift. Any planner holds the plan: forgectl in the appliance, a Makefile or a person elsewhere. The loop closes through the two verbs.                                                                                              |

Three further gaps come from the adversarial review of 2026-10-14 and have no whitepaper row:

| Gap                                                      | On git rails                                                                                                                                                                  |
| -------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Every landing retry re-runs the gate, capping throughput | Re-gate only when the trunk delta since the last gate intersects the changeset's footprint. Disjoint deltas land without re-checking. Incremental admission at path level.    |
| Behavioural breakage lands and blocks every agent        | Run the tests of crates affected by the changed paths after landing. Auto-revert a red trunk with `update-ref` to the previous tip. Both are consumers of the footprint note. |
| Nothing bounds changeset size                            | A size limit per changeset in policy, until fission is built. Large changesets are split by the agent before `land`.                                                          |

**What this adds up to.** Every dropped promise returns as a note on a git object plus a verb that reads it. The read set comes from `sharp read` calls, which the whitepaper calls "capture, not reconstruction", and which Sharp records on its own. Admission, incremental re-gating, test selection and the plan loop are four consumers of one footprint note. None needs a server, a database, or a new object format.

**Order of delivery.** Footprint note first, since four promises consume it. Then `admit`, since prevention is the goal. Then incremental re-gate, then fission. Symbol-level extractors replace path-level footprints last, without changing any consumer.

**One honest limit remains.** The certificate ceiling is type-level, as whitepaper §6.1 states. Two changes with disjoint footprints can still break a runtime invariant together. Affected-crate tests after landing are the complement, not a replacement.

## 9. What stays, what goes

| Module                                                                            | Fate                                                   |
| --------------------------------------------------------------------------------- | ------------------------------------------------------ |
| `tier1.rs`, `oracle.rs`, `file_rename.rs`, `ast_equivalence.rs`, analyzer clients | Stay. They operate on blobs.                           |
| `semantic_merge.rs`, `cargo_check.rs`, `merge_flow.rs`                            | Stay, re-pointed at a scratch tree from `git archive`. |
| `hooks.rs`                                                                        | Stays. Runs in the gate.                               |
| `episode.rs`                                                                      | Rewritten to write refs instead of rows. Same model.   |
| `commit.rs`                                                                       | Becomes the changeset writer of §3.                    |
| `projections.rs`                                                                  | Becomes the `merge-tree` wrapper of §4.                |
| `refs.rs`                                                                         | Becomes `update-ref` calls.                            |
| `object.rs`, `workspace.rs`                                                       | Deleted. Git is the object store.                      |
| `git_interop.rs`, `git_canonical.rs`                                              | Deleted. Interop is `fetch` and `push`.                |
| `runtime_signal.rs`                                                               | Stays as a consumer, keyed by commit id.               |
| The `sharp` Postgres schema                                                       | Retired from `crates/sf-db/seed/schema.sql`.           |

## 10. Scale posture

The appliance is one node with a handful of agents. Git's packfiles and commit-graph serve that for free. No load test is claimed. The numbers in [`scale-limits.md`](./scale-limits.md) are retired with the Postgres store. When measurement shows a limit, the first move is the one Scion's write-up suggests for git: a smarter git remote, not a different store and not a Sharp service.

## 11. Open items

1. Whether the index of §7 is SQLite or in memory. Default: in memory, rebuilt at start, until episode volume says otherwise.
2. Whether projection refs are per branch or per `(branch, target)` pair. Default: per pair, named `refs/sharp/projections/<target>/<branch>`.
3. How the sandbox of §5 is provisioned. Default: the per-project microVM in `docs/architecture.md`.
4. Whether a member of the monorepo projection may itself be a projection, giving nested views. Default: no, until a need appears.
5. How a partial cross-member landing is retried or reverted. Default: the episode records which members landed, and the agent retries the remainder from the same change id.
6. Which plan features are re-scoped. Features `sharp-docs-storage`, `sharp-tests-no-silent-skips`, `sharp-ci-gate` and `sharp-projection-dilemma` are specced against the Postgres crate.

In one sentence: Sharp becomes a CLI over any git repository, with no server of its own, adding changesets built without a working copy, `merge-tree` projections, `update-ref` landing and episode refs, with the semantic merge ladder unchanged above it and no database underneath.
