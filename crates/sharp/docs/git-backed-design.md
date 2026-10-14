# Sharp on Git: The Simplest Possible VCS

_Status: design of record, owner decisions of 2026-10-14. Nothing in this document is implemented. §12 names the module each part replaces in `crates/sharp/src`. Every "Owner decision" paragraph is the canonical record of that decision._

## 1. The decision

Sharp is the simplest possible version control system for agent-authored code. One git repository is the only store. There is no Postgres, no second object format and no second hash. Everything Sharp adds is either a git ref, a git object, or a cache that can be rebuilt from them.

There is no Sharp server. Sharp is a CLI and a library that run git plumbing against a repository's object database. It works inside any existing clone, including one cloned from GitHub today. The git remote is the only server, and the remote's refusal of a non-fast-forward push is the compare-and-swap. Nothing new is hosted, installed as a daemon, or operated. Adoption is a `cargo install`, not a migration.

The decision rests on four findings from the 2026-10-13 review and the Scion comparison ([`comparison-to-anthropic-scion.md`](./comparison-to-anthropic-scion.md)):

1. Every shipped Sharp capability had a cheaper git-native equivalent, and every unique capability was unbuilt.
2. The industry's agent-versus-git pain is the working copy and merge mechanics, not git's object store.
3. Native Sharp commits could not be exported, so adoption was a one-way door.
4. The target customer has no engineers and cannot operate a bespoke store.

Superseded by this decision: the Postgres schema `sharp`, the SHA-256 native ids, the JSON commit records, [`postgres-storage-plugin.md`](./postgres-storage-plugin.md), and the "single queryable substrate" argument in [`storage-substrate.md`](./storage-substrate.md). The semantic-merge thesis of the whitepaper is unchanged. The merge still happens at symbol altitude. Only the floor under it changes. §11 shows how every whitepaper promise is delivered on this floor.

## 2. Principles

### 2.1 Riding git's rails

Owner assumption, 2026-10-14: Sharp rides on the existing git rails until a better rail exists. Git repositories, git remotes, GitHub and its branch protection, packfiles, and the git CLI are the substrate. Sharp adds verbs on top and invents nothing underneath. When a limit appears, the first move is a better use of git, the second is a better git remote, and only the last is a different store. Anthropic's Scion write-up gives the same advice to everyone outside the largest monorepos.

### 2.2 Standalone

Owner decision, 2026-10-14: Sharp ships as one standalone program that is useful on its own, with no other Superfield tool present. The rules that follow:

- `cargo install sharp` or one static binary. Sharp has no runtime dependency, not even the `git` binary (§2.4). Language servers are optional and detected at run time.
- `sharp` runs inside any clone with no configuration. `.sharp/` is optional and holds only policy: resources, size limits, the gate command, task declarations.
- No verb imports forgectl, nexum, melt or sf-db. Anything a planner supplies, such as a task's declared paths, arrives as command-line input or a file under `.sharp/tasks/`. forgectl is one client among any.
- Episodes do not need a harness. `sharp task start`, `sharp read`, `sharp task touch` and `sharp task finish` record a task from the command line. A harness that wants richer episodes writes the same refs through the library.
- Every verb has a machine-readable output, so any agent, including one driven by a plain shell tool, can use it. An MCP server is a thin adapter over the same verbs.
- The dogfood repository is this monorepo. The first external user is any agent working in any git repository.

### 2.3 No working copy for agents

An agent never checks out. It reads objects by id, sends changed files, and receives commit ids. The only tree that touches disk is a scratch directory that Sharp creates for the gate and deletes afterwards. This is the property that removes checkouts, worktrees, dirty trees and stale copies from an agent's day, and it is the property Scion's write-up names first.

### 2.4 No `git` on the box

Owner decision, 2026-10-14: neither users nor agents run `git`. Every operation goes through `sharp`. The `git` binary may be uninstalled from the machine, and in the appliance sandbox it is absent, so an agent cannot route around Sharp's gate, its footprints or its operation log with git's own porcelain. Git gives an agent rope. Sharp gives it a handful of verbs.

What follows from this:

- Sharp embeds git's object model, refs, packfiles, diff, merge and transport through a library linked into the binary. It never shells out. The repository on disk stays a standard `.git` directory, so `git` can be reinstalled at any time and nothing is lost. The library choice is recorded in §14.
- The verb set covers everything a day's work needs, so there is nothing to miss: `clone`, `fetch`, `push`, `log`, `diff`, `blame`, `show`, in addition to the verbs of §9. Each is a thin, read-mostly wrapper over the library with JSON output.
- The scratch tree for the gate (§6) is extracted by Sharp from a tree id, not by `git archive`.
- Riding git's rails (§2.1) means git's formats and remotes, not git's command line. GitHub and every remote still see an ordinary repository.
- A harness that still has `git` on its PATH is a configuration error, not a Sharp failure. The appliance enforces absence; a standalone user chooses it.

## 3. What git provides for free

| Need                       | Git mechanism                                                  | Replaces in the crate                        |
| -------------------------- | -------------------------------------------------------------- | -------------------------------------------- |
| Content-addressed objects  | blobs, trees, commits, packfiles, GC                           | `object.rs`, `workspace.rs`, `sharp.objects` |
| Compare-and-swap on refs   | `git update-ref <ref> <new> <old>`                             | `refs.rs::update_ref`, `RefCasFailed`        |
| Merge without a checkout   | `git merge-tree --write-tree`                                  | `projections.rs::combine_text`               |
| Merge base                 | `git merge-base`, `commit-graph` generation numbers            | the base-equals-target approximation         |
| Path history and blame     | `git log -- path`, `git blame`, `commit-graph --changed-paths` | `commit_paths`                               |
| Changed-path list          | `git diff-tree -r --no-commit-id`                              | `commit_paths` population                    |
| Batch object reads         | `git cat-file --batch`                                         | one-row-per-object loads                     |
| Data attached to an object | `git notes --ref=<name>`                                       | the `representations` and `projections` rows |
| Import and export          | `git fetch`, `git push`                                        | `git_interop.rs`, `git_canonical.rs`         |
| Multi-parent merge commits | `git commit-tree -p a -p b`                                    | single-parent JSON commits                   |
| Hash                       | SHA-1 with collision detection, SHA-256 per git's transition   | the two SHA-256 schemes                      |

The command names in this document name git's plumbing semantics. The binary performs each of them through the gitoxide (`gix`) library (§2.4, §14), never by running `git`.

Notes are used throughout for anything Sharp derives from an object. A note is keyed by the object's id, lives under its own ref, and can be deleted and rebuilt without loss.

## 4. Changesets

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

Provenance travels as commit trailers: `Change:`, `Agent:`, `Model:`, `Harness:`, `Episode:`. The changed-path list is `git diff-tree`. No table stores it.

`Change:` is the stable identity jj calls a change id. Fan-out siblings share it. A changeset re-parented by fission (§11) keeps it and adds `Supersedes:`. An agent tracks its change, never a commit id.

## 5. Projections

For each `(target, branch)` pair, `sharp projection` runs:

```sh
git merge-tree --write-tree -z --name-only "$branch_tip" "$target_tip"
```

Exit 0 returns a merged tree id. Exit 1 returns the tree plus the conflicted paths. Git finds the merge base, which retires the base-equals-target approximation and the dropped target-side edits it caused.

Only the conflicted paths enter the Tier-1 ladder (`tier1.rs`). The three blobs for each path come from `git cat-file --batch`. A resolved blob is written with `hash-object -w` and overlaid on the merge-tree result through `read-tree`, `update-index` and `write-tree`.

The result is a commit of the merged tree under `refs/sharp/projections/<target>/<branch>`, with its status in a note. It is a cache. Losing it costs one recompute. Staleness needs no trigger: Sharp owns every ref move, so the verb that moves a ref also deletes the projections that depend on it. Projections are computed on demand. `merge-tree` is cheap enough that no background refresh is needed. A `sharp watch` loop that recomputes on every ref move is an optional convenience, not a service the design depends on.

### 5.1 Conflicted commits and memoized resolution (from jj)

A clash must never leave an agent holding a broken working copy. It has no working copy. It holds a commit.

**A dilemma is a commit.** When `merge-tree` and the ladder leave paths unresolved, `sharp projection` still writes the projection commit. Its tree is git's own merge-tree output. A note on it under `refs/notes/sharp/conflict` holds the **term**: for each unresolved path, the three blob ids (base, ours, theirs), the Tier-1 classification, and a term id that is the hash of the three blob ids. The same three blobs always give the same term id, on any machine. This note is the dilemma payload.

**Resolution is a changeset.** `sharp dilemma <branch>` prints the terms with the three sides materialised for the agent. The agent writes a resolved file and runs `sharp resolve <term-id> <file>`. Sharp stores the blob, records it under `refs/notes/sharp/resolutions/<term-id>`, appends a resolution changeset to the branch, and recomputes the projection. The resolution is in history, so it survives the agent, the sandbox and a restart.

**Resolutions propagate.** Every later projection that meets the same term id applies the memoized blob without asking. A fleet pays for each genuine decision once. The memo is a note, so it is rebuildable from the resolution changesets if lost.

**Terms cancel by recomputation.** jj simplifies conflict algebra when a conflicted commit is rebased. Sharp never rebases a conflicted commit. It recomputes the projection from the branch tip and the current trunk. If trunk moved so that the other side now equals the base, the term is gone with no algebra. If a sibling superseded the branch, the projection is deleted. This is jj's cancellation property at the cost of a recompute, which `merge-tree` makes cheap.

**Recovery recipe for an agent.** On a dilemma: read the terms, resolve the ones it understands, leave the rest, land the landable prefix through fission (§11), and record the remainder in the episode. Nothing is lost at any step because every step is a commit.

## 6. The gate

The gate is the one place a tree touches disk. `sharp land`, never the agent, materialises the projection tree into a scratch directory:

```sh
git archive "$merged_tree" | tar -x -C "$scratch"
cargo check --manifest-path "$scratch/Cargo.toml"
```

Refusal deletes the scratch directory and leaves nothing behind. This retires the finding that refused merges stayed in the caller's workspace. Pre-merge hooks run here, with the same JSON contract as `hooks.rs`.

The gate command is detected from the repository: `Cargo.toml` gives `cargo check`, `tsconfig.json` gives `tsc --noEmit`, `go.mod` gives `go vet`. `.sharp/policy.toml` overrides it. A repository with no detected gate lands on the merge result alone, and says so in the landing record.

A retry after a lost compare-and-swap re-runs the gate only when the trunk delta since the last gate intersects the changeset's footprint (§11). Disjoint deltas land without re-checking.

## 7. Landing

```sh
merge=$(git commit-tree "$merged_tree" -p "$target_tip" -p "$branch_tip" -F message)
git update-ref refs/heads/main "$merge" "$target_tip"
```

A real two-parent merge commit, landed by git's own compare-and-swap. A loser gets a non-zero exit, its projection is recomputed, and it tries again. No queue holds the tip ([`branch-semantics.md`](./branch-semantics.md), "Landing without a merge queue").

When the repository has a remote, landing ends with `git push origin main`. The remote refuses a non-fast-forward push, which is the same compare-and-swap one hop away. GitHub branch protection, if present, stays in force. Several agents on one machine share one repository and rely on git's ref locks. Several machines share the remote. In neither case does Sharp run as a service.

### 7.1 Operation log and undo (from jj)

Every Sharp verb that moves a ref appends an operation to `refs/sharp/ops`: a commit whose tree holds one file naming the refs it moved, each with the id before and after, the verb, and the episode. The log is linear and its ref moves by compare-and-swap like any other.

`sharp undo` reverses the last operation with `update-ref <ref> <before> <after>`, which fails loudly if anything moved since. `sharp undo --episode <id>` reverses every operation that episode performed, newest first, which is jj's episode-scoped restore. Reversed commits stay addressable by id and keep their notes, so a bad run becomes labelled data instead of lost work. git's reflog remains underneath as the recovery of last resort.

**Recovery commits are unnecessary.** jj snapshots a crashed workspace into a recovery commit. Sharp agents have no workspace. Every `write-changeset` is already a durable commit, so a crash loses at most the work since the last write, which the agent chooses by how often it writes.

## 8. Episodes

Episodes are the one thing git does not already model. They live under refs:

```
refs/sharp/episodes/<episode-id>
  meta.json          agent, model, harness, tool versions, decoding params, parent commit
  events/0001.json   prompt, tool call, tool result, intermediate patch, validation, judge
  events/0002.json
  links.json         sibling, retry-of, replay-of, superseded-by
```

Each append is a new commit on the episode ref. Redaction is a commit that replaces the blob and names who redacted it, so the audit trail is the ref's own history. The promoted commit carries `Episode:` in its trailer, which is the link in the other direction. Failed siblings stay under their own refs, which is the negative-example corpus the whitepaper describes.

A query such as "every failed sibling of this task on this model" needs an index. The index is in memory or SQLite, built by walking `refs/sharp/episodes/*`, and deleted without loss. Nexum integration is out of scope.

## 9. The agent interface

Every verb runs inside the repository, prints machine-readable output, and appends to the operation log when it moves a ref.

| Verb                                        | Does                                                                              | Whitepaper kernel verb |
| ------------------------------------------- | --------------------------------------------------------------------------------- | ---------------------- |
| `read <ref> <path>`, `tree <ref>`           | Serve objects by id through `cat-file --batch`. Record the read in the open task. | object get             |
| `write-changeset {parent, files, trailers}` | Build a commit with no working copy (§4). Return its id.                          | tree build, commit     |
| `projection <branch> [--target <ref>]`      | Return `clean`, `dilemma` with terms, or `stale` (§5).                            | merge                  |
| `dilemma <branch>`, `resolve <term> <file>` | Materialise terms, record a resolution, recompute (§5.1).                         | merge                  |
| `land <branch>`                             | Gate, then compare-and-swap, then push (§6, §7).                                  | ref CAS                |
| `undo [--episode <id>]`                     | Reverse operations (§7.1).                                                        | ref CAS                |
| `task start                                 | touch                                                                             | finish                 | drift`                                  | Open, annotate, close a task; report footprint drift (§8, §11). | episode append |
| `admit <task>`                              | Compare declared paths with in-flight footprints (§11).                           | advisory               |
| `mono members                               | ref                                                                               | build`                 | Maintain the monorepo projection (§10). | tree build                                                      |

A task that needs tests runs them in the same scratch sandbox as the gate, from a tree id.

## 10. The monorepo projection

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

**Reading.** `sharp read mono:main <member>/<path>`, `git grep` across the whole tree, and `git log -- <member>/<path>` over the view's history all work unchanged. An agent reads only the paths it needs, so the view is sparse by construction. There is no fully materialised copy anywhere, which is the property Scion names.

**Writing.** A changeset against the view is split by its top-level prefix into one changeset per member repository. Each lands in its member with that member's compare-and-swap and that member's remote. The view is rebuilt afterwards. The `Change:` trailer carries one id across every member commit, which is the cross-repository change that [`monorepo-isolation.md`](./monorepo-isolation.md) proposes as the unit. Landing across members is ordered and recorded, not atomic. Git remotes offer no cross-repository transaction, and Sharp does not pretend to one. A member that refuses leaves the earlier members landed and the change marked partial in its episode.

**Mergeability.** A projection of a cross-member branch is the conjunction of `merge-tree` per member. One dilemma anywhere is a dilemma for the change.

**Why not submodules.** Submodules record pointers and need a checkout per member, which is the working copy the design removes.

**One real monorepo remains the simpler answer.** An organisation that can consolidate its repositories into one, with `git subtree add` preserving history, gets one trunk, one compare-and-swap, one gate, and no partial landings. That consolidation is a one-time use of git's own tools and is within the rails principle. The projection serves organisations that cannot or will not consolidate. Which is the default for the appliance customer is open (§14).

## 11. Reconciliation with the whitepaper

The whitepaper's promises fall into two groups. The storage-level ones are kept by §3 to §8. The rest, which are the promises that make agentic development faster and conflict-free, are delivered by one mechanism: a **footprint note** on each changeset, and a few verbs that read it. This section states the status of every promise and its delivery on git rails.

| Whitepaper promise                                           | Status             | On git rails                                                                                                                                                                                                                                                                                                                                                 |
| ------------------------------------------------------------ | ------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Content-addressed snapshots as the root                      | Kept               | Git trees.                                                                                                                                                                                                                                                                                                                                                   |
| Six-verb kernel, workflows composed on the client            | Kept               | The verbs of §9 over plumbing.                                                                                                                                                                                                                                                                                                                               |
| No-non-compiling merge                                       | Kept               | The gate of §6.                                                                                                                                                                                                                                                                                                                                              |
| Continuous speculative merge, landing is promotion           | Kept               | `merge-tree`, then `commit-tree` and `update-ref` (§5, §7).                                                                                                                                                                                                                                                                                                  |
| Landing without a merge queue                                | Kept               | §7.                                                                                                                                                                                                                                                                                                                                                          |
| Git interop with byte-identical ids                          | Kept, trivially    | It is git.                                                                                                                                                                                                                                                                                                                                                   |
| Episodes: provenance, failed siblings, replay, redaction     | Kept               | Refs of §8. Queries through a rebuilt index.                                                                                                                                                                                                                                                                                                                 |
| Structured dilemmas, no conflict markers for the agent       | Kept, strengthened | A dilemma is a commit with a canonical term, and resolutions are memoized (§5.1).                                                                                                                                                                                                                                                                            |
| Footprints: read and write sets per operation                | Delivered here     | **Write set** is `diff-tree` of the changeset. **Read set** is captured, not reconstructed: every `sharp read` during a task is recorded by Sharp, and a harness that reads files directly reports them through `sharp task touch`. Stored as a note on the commit under `refs/notes/sharp/footprint`. Path level first, symbol level when extractors exist. |
| Independence certificate, tri-state                          | Delivered here     | Intersection of footprints. Empty is independent. Non-empty is dependent. A language with no extractor yields unknown, treated as dependent.                                                                                                                                                                                                                 |
| Semantic representations keyed by object id                  | Delivered here     | Notes on blob ids under `refs/notes/sharp/symbols`, written by tree-sitter or rust-analyzer in the gate sandbox. Rebuildable.                                                                                                                                                                                                                                |
| Resource-extended footprints across language seams           | Delivered here     | `.sharp/resources.toml` maps paths to resources: schema files, config keys, proto files, migrations. Two changesets touching one resource interfere regardless of language.                                                                                                                                                                                  |
| Dynamic phases: admission by disjoint footprints             | Delivered here     | `sharp admit <task>`: the task's declared paths, given on the command line or in `.sharp/tasks/<id>.toml`, against the footprints of in-flight changesets. A planner such as forgectl is one client that supplies the paths. This is the prevention that conflict-free trunk development requires.                                                           |
| Branch fission: land the landable prefix                     | Delivered here     | `merge-tree` each changeset of the branch onto trunk in order. Those that merge clean and avoid the conflict set land. The rest are re-parented onto the new trunk with `merge-tree --merge-base=<parent>`, committed as new changesets carrying `Supersedes:`. No working copy.                                                                             |
| The plan loop: footprint hypothesis updated by measurement   | Delivered here     | After landing, compare the task's declared paths with `diff-tree`. `sharp task drift <id>` prints the difference and stores it as a note. A planner reads it and tightens its plan. Sharp takes no planning decision itself.                                                                                                                                 |
| Oracle discipline, warm language servers                     | Deferred           | Language servers run in the gate sandbox from a tree id. Warming per `(feature, target)` is an optimisation, not a promise.                                                                                                                                                                                                                                  |
| The queryable-substrate moat: joins across objects, episodes | Declined           | Notes, `git log --format`, and the rebuilt index. Weaker ad-hoc queries, accepted.                                                                                                                                                                                                                                                                           |
| A concurrency runtime for the development plan               | Delivered here     | Footprints, certificate, admission and the plan loop are the runtime. `sharp` holds the footprints and answers `admit` and `drift`. Any planner holds the plan: forgectl in the appliance, a Makefile or a person elsewhere. The loop closes through those two verbs.                                                                                        |

Three further gaps come from the adversarial review of 2026-10-14 and have no whitepaper row:

| Gap                                                      | On git rails                                                                                                                                                                  |
| -------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Every landing retry re-runs the gate, capping throughput | Re-gate only when the trunk delta since the last gate intersects the changeset's footprint (§6). Disjoint deltas land without re-checking.                                    |
| Behavioural breakage lands and blocks every agent        | Run the tests of crates affected by the changed paths after landing. Auto-revert a red trunk with `update-ref` to the previous tip. Both are consumers of the footprint note. |
| Nothing bounds changeset size                            | A size limit per changeset in `.sharp/policy.toml`, until fission is built. Large changesets are split by the agent before `land`.                                            |

**What this adds up to.** Every promise that was not storage-level returns as a note on a git object plus a verb that reads it. The read set comes from `sharp read` calls, which the whitepaper calls "capture, not reconstruction", and which Sharp records on its own. Admission, incremental re-gating, test selection and the plan loop are four consumers of one footprint note. None needs a server, a database, or a new object format.

**Order of delivery.** Footprint note first, since four promises consume it. Then `admit`, since prevention is the goal. Then incremental re-gate, then fission. Symbol-level extractors replace path-level footprints last, without changing any consumer.

**One honest limit remains.** The certificate ceiling is type-level, as whitepaper §6.1 states. Two changes with disjoint footprints can still break a runtime invariant together. Affected-crate tests after landing are the complement, not a replacement.

## 12. What stays, what goes

| Module                                                                            | Fate                                                   |
| --------------------------------------------------------------------------------- | ------------------------------------------------------ |
| `tier1.rs`, `oracle.rs`, `file_rename.rs`, `ast_equivalence.rs`, analyzer clients | Stay. They operate on blobs.                           |
| `semantic_merge.rs`, `cargo_check.rs`, `merge_flow.rs`                            | Stay, re-pointed at a scratch tree from `git archive`. |
| `hooks.rs`                                                                        | Stays. Runs in the gate.                               |
| `episode.rs`                                                                      | Rewritten to write refs instead of rows. Same model.   |
| `commit.rs`                                                                       | Becomes the changeset writer of §4.                    |
| `projections.rs`                                                                  | Becomes the `merge-tree` wrapper of §5.                |
| `refs.rs`                                                                         | Becomes `update-ref` calls plus the operation log.     |
| `object.rs`, `workspace.rs`                                                       | Deleted. Git is the object store.                      |
| `git_interop.rs`, `git_canonical.rs`                                              | Deleted. Interop is `fetch` and `push`.                |
| `runtime_signal.rs`                                                               | Stays as a consumer, keyed by commit id.               |
| The `sharp` Postgres schema                                                       | Retired from `crates/sf-db/seed/schema.sql`.           |

## 13. Scale posture

The appliance is one node with a handful of agents. Git's packfiles and commit-graph serve that for free. No load test is claimed. The numbers in [`scale-limits.md`](./scale-limits.md) are retired with the Postgres store. When measurement shows a limit, the first move is the one Scion's write-up suggests for git: a smarter git remote, not a different store and not a Sharp service.

## 14. Open items

1. Whether the episode index of §8 is SQLite or in memory. Default: in memory, rebuilt at start, until episode volume says otherwise.
2. How the scratch directory of §6 is provisioned. Default: a temporary directory. The appliance uses its per-project microVM from `docs/architecture.md`.
3. Whether the appliance customer gets one consolidated repository by default or the projection of §10. Default: the projection, since the owner asked for a Scion-style view. The consolidated repository is the simpler answer where it is possible.
4. Whether a member of the monorepo projection may itself be a projection, giving nested views. Default: no, until a need appears.
5. How a partial cross-member landing is retried or reverted. Default: the episode records which members landed, and the agent retries the remainder from the same change id.
6. Decided 2026-10-14: the embedded git library is gitoxide (`gix`), pure Rust and already a dependency of the crate. Push is not implemented in gitoxide yet, so Sharp implements send-pack over `gix-transport` itself. libgit2 was declined for its C build, its static-binary cost, and because the loop cannot improve it.
7. Which plan features are re-scoped. Features `sharp-docs-storage`, `sharp-tests-no-silent-skips`, `sharp-ci-gate` and `sharp-projection-dilemma` are specced against the Postgres crate.

In one sentence: Sharp becomes a standalone CLI over any git repository, with no server of its own, in which agents never hold a working copy, changesets are commits, projections are `merge-tree`, landing is `update-ref`, dilemmas are commits with memoized resolutions, bad runs are undone from an operation log, episodes and footprints are refs and notes, and every whitepaper promise is delivered through one footprint note and the verbs that read it.
