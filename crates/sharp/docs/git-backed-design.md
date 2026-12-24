# Sharp: Agent Version Control on Git's Formats

_Status, 2026-10-14, branch `sharp-git-backed`: implemented. Every verb of the §10 table runs through gitoxide with the `git` binary absent, except `watch` and `mono land`, which exit 64. Built and verified: `write-changeset` with footprint notes (§5); `projection`, `dilemma`, `resolve` with memoized resolutions (§6, §6.1); the gate in a scratch directory, incremental re-gate, `land` by compare-and-swap with push, and `land --fission` (§7, §8, §12); the operation log and `undo [--episode]` (§8.1); `task start|touch|finish|drift|redact` on episode refs (§9); `admit` (§12); `clone`, `fetch` and `push` with Sharp's own send-pack (§3); `mono members|ref|build` over local members (§11); and the confounding-merge corpus, 28 cases, every expectation met with `git` shimmed (§13). The Postgres modules of §14 are deleted, with `sqlx`, the `postgres` cargo feature and the `sf-db` dev-dependency (2026-10-20, `sharp-retire-postgres-modules`). §16 lists what is missing, every deviation taken, and the spec text that proved wrong. `README.md` is the user's guide. The organisation workspace of [`workspace-backend.md`](./workspace-backend.md) is a design and is not built. Every "Owner decision" paragraph is the canonical record of that decision._

## 1. The decision

Sharp is the simplest possible version control system for agent-authored code. It stores everything in a standard git repository: blobs, trees, commits, refs and packfiles, in the formats git defines. It adds a small set of verbs that an agent uses instead of git. It adds no server, no database, no second object format and no second hash. Everything Sharp derives is a git ref, a git object, or a note that can be rebuilt from them.

Sharp is one binary. It embeds git's object model through the gitoxide library (§3) and never runs the `git` program. A machine running Sharp does not need git installed. A repository Sharp has worked on is an ordinary repository that any git client, including GitHub, reads without change.

The decision rests on four findings from the 2026-10-13 review and the Scion comparison ([`comparison-to-anthropic-scion.md`](./comparison-to-anthropic-scion.md)):

1. Every shipped Sharp capability had a cheaper git-native equivalent, and every unique capability was unbuilt.
2. The industry's agent-versus-git pain is the working copy and merge mechanics, not git's object store.
3. Native Sharp commits could not be exported, so adoption was a one-way door.
4. The target customer has no engineers and cannot operate a bespoke store.

Superseded by this decision: the Postgres schema `sharp`, the SHA-256 native ids, the JSON commit records, [`postgres-storage-plugin.md`](./postgres-storage-plugin.md), and the "single queryable substrate" argument in [`storage-substrate.md`](./storage-substrate.md). The semantic-merge thesis of the whitepaper is unchanged. The merge still happens at symbol altitude. Only the floor under it changes. §12 shows how every whitepaper promise is delivered on this floor.

Owner decision, 2026-10-14, revising this section for organisations only: agents across many repositories share a **workspace**, the monorepo projection plus a messaging layer for early conflict avoidance. Its correct backend is Postgres. A git repository on a dumb remote is the poor man's backend. The two are swappable behind one contract. Source code stays in git under both. The workspace is advisory: anyone may push member trunks directly, and the manifest follows them, so using Sharp stays optional. The workspace exists to compress: an agent publishes a small summary of its edits, interface changes and dependencies. It broadcasts changesets only to agents it collides with, by shared code or by breaking a symbol they depend on. A lock decides who writes first when they truly conflict. It is ephemeral by default and garbage collected once no conflict needs it. A single repository needs no workspace, so "no database" still holds for it. [`workspace-backend.md`](./workspace-backend.md) is the design.

## 2. Principles

### 2.1 Git's formats, not git's commands

Owner assumption, 2026-10-14: Sharp rides on git's rails until a better rail exists. The rails are git's formats and protocols: the object model, the `.git` directory, packfiles, refs, notes, and the fetch and push protocols that every remote speaks. Sharp invents nothing underneath them. When a limit appears, the first move is a better use of those formats, the second is a better remote, and only the last is a different store. Anthropic's Scion write-up gives the same advice to everyone outside the largest monorepos.

The rails do not include git's command line. §2.4 says why.

### 2.2 Standalone

Owner decision, 2026-10-14: Sharp ships as one standalone program that is useful on its own, with no other Superfield tool present.

- `cargo install sharp` or one static binary. Sharp has no runtime dependency. Language servers are optional and detected at run time.
- `sharp` runs inside any clone with no configuration. `.sharp/` is optional and holds only policy (§4).
- Owner decision, 2026-10-14: **Sharp is a foundational component.** It imports no Superfield crate, including Melt, nexum, sf-db and forgectl, not even as a dev-dependency. It inherits no Superfield dependency through one. Superfield crates may depend on Sharp. The dependency never points the other way.
- Owner decision, 2026-10-14: **Sharp uses the same third-party dependencies as the rest of Superfield.** Where Sharp needs a crate Superfield also uses, it takes the same crate at the same version through the workspace's shared pins. It chooses new crates by the same buy-versus-build rules in `docs/engineering-strategy.md` §3, so `sqlx` is refused here too. Independence means no Superfield code, not a separate dependency set.
- Known violations, 2026-10-14: the `sf-db` dev-dependency used by `tests/postgres.rs` (deleted); the optional `sqlx` dependency; and the legacy modules `episode.rs`, `repo.rs`, `runtime_signal.rs` and `merge_flow.rs` behind the `postgres` feature (§14). Those modules were Superfield code that served sf-cli and sf-loop against sf-db's schema. Removed 2026-10-20: sf-cli's episode commands write the episode refs through `task`, `repo init` and `repo list` are gone, sf-loop calls `semantic_merge_rust` directly, and sf-db owns the runtime signals table. `tests/no_database.rs` keeps them out. Still open: `clap` and `serde-saphyr` are used by more than one crate without a shared workspace pin, and move to one.
- No verb imports forgectl, nexum, melt or sf-db. Anything a planner supplies, such as a task's declared paths, arrives as command-line input or a file under `.sharp/tasks/`. forgectl is one client among any.
- Episodes do not need a harness. `sharp task start`, `sharp read`, `sharp task touch` and `sharp task finish` record a task from the command line. A harness that wants richer episodes writes the same refs through the library.
- Every verb prints one JSON object on stdout, prints a JSON error on stderr on failure, and uses a fixed exit code per failure class (§10). Any agent, including one driven by a plain shell tool, can use it. An MCP server is a thin adapter over the same verbs.
- The dogfood repository is this monorepo. The first external user is any agent working in any git repository.

### 2.3 No working copy for agents

An agent never checks out. It reads objects by id, sends changed files, and receives commit ids. The only tree that touches disk is a scratch directory that Sharp creates for the gate and deletes afterwards. This removes checkouts, worktrees, dirty trees and stale copies from an agent's day. It is the property Scion's write-up names first.

### 2.4 No `git` on the box

Owner decision, 2026-10-14: neither users nor agents run `git`. Every operation goes through `sharp`. The `git` binary may be uninstalled, and in the appliance sandbox it is absent, so an agent cannot route around Sharp's gate, footprints or operation log with git's own porcelain. Git gives an agent rope. Sharp gives it a handful of verbs.

- Sharp never shells out, to git or to anything else except the gate command and hooks (§7).
- The verb set covers a whole day's work, so there is nothing to miss (§10). `clone`, `fetch`, `push`, `log`, `diff`, `blame` and `show` exist as thin wrappers with JSON output.
- The repository on disk stays a standard `.git` directory. Reinstalling git loses nothing.
- A harness that still has `git` on its PATH is a configuration error, not a Sharp failure. The appliance enforces absence. A standalone user chooses it.

Changed for the hosted forge. Owner decision, 2026-12-22: agents push with plain Git. An agent needs no Sharp install, and Sharp runs on the commits an agent pushed (`docs/engineering-strategy.md` section 5, "The hosted forge", decision 9). Everywhere else this section stands.

What the prototype does with that decision is an engineering choice, compile only and untested. Platform's hook refuses a push to Sharp's own refs, and a push that moves an existing trunk. Trunk moves by a queue landing behind a protected flowd receipt. Sharp's gate is no part of that rule: it runs on a candidate only when ctl composes with `--sharp`, in ctl's own checkout, and plain Git composes otherwise. The verb `compose-candidate` first has Git refuse pushes to `refs/sharp` and `refs/notes/sharp` in the repository it runs in, through `receive.hideRefs`. A request with `"gate": "caller"` says that the caller runs the gate on the candidate itself, before it lands it (forge prototype, 23 December 2026: the hosted queue's own flowd run of the candidate, forge plan section 4.9 step 6). Sharp then runs no command and needs no sandbox. The report says `gated: false` and names the gate command it owes in `gate_owed`. Without that field nothing changes: Sharp runs the gate, and refuses with `sandbox_unavailable` when no launcher is named. Compile only, untested. It ran once on the development host's demo.

**Minimal by design.** Owner decision, 2026-10-14: Sharp exposes only the operations trunk-based development needs, so an agent cannot perform surgery that breaks it. The verb set of §10 is the whole surface. Sharp has no verb for, and refuses through the library:

- rebase, cherry-pick, amend, squash, filter, or any other rewrite of an existing commit;
- force push, or any push that is not a fast-forward of the remote ref;
- reset, checkout, switch, stash, or any other working-copy manipulation;
- deleting or moving the trunk ref except through `land` and `undo`;
- `reflog expire`, `gc --prune`, or anything that makes an object unreachable on purpose;
- submodules.

The rule protects history: member trunks, branches, tags, episodes, notes and the operation log. Two kinds of ref are not history and are deleted on purpose, always by a delete that checks the ref's current value. Projection refs are caches, deleted when their inputs move (§6). The organisation workspace's coordination refs, and the `refs/sharp/pending/` refs it pushes to members while two agents are in contact, are ephemeral records collected once no conflict needs them ([`workspace-backend.md`](./workspace-backend.md) §3.7). The workspace manifest stores each member as a gitlink, the tree entry submodules use, only because a gitlink names a commit without needing its objects. Sharp writes no `.gitmodules` and never checks out, clones or updates a submodule.

History only grows. The only way backward is `undo`, which is itself a logged, forward operation. A branch that has drifted is not rebased. It is projected (§6), and fission lands what can land (§12). A changeset that must be redone is superseded by a new one carrying `Supersedes:`, never replaced in place.

### 2.5 One footprint note

Every promise in the whitepaper that makes agents faster and conflict-free is a consumer of one piece of data: the footprint of a changeset, stored as a note on its commit (§5). Admission, incremental re-gating, test selection, fission and the plan loop all read it and nothing else. §12 lays this out.

## 3. The library

Owner decision, 2026-10-14: the embedded git library is gitoxide (`gix`), pure Rust, already a dependency of the crate. libgit2 was declined for its C build, its static-binary cost, and because the loop cannot improve it.

| Need                            | gitoxide mechanism                                                             | Replaces in the crate                        |
| ------------------------------- | ------------------------------------------------------------------------------ | -------------------------------------------- |
| Content-addressed objects       | object database read and write, loose and packed                               | `object.rs`, `workspace.rs`, `sharp.objects` |
| Compare-and-swap on refs        | ref transactions with an expected previous value                               | `refs.rs::update_ref`, `RefCasFailed`        |
| Build a tree without a checkout | tree editor over an existing tree id                                           | `workspace.rs`                               |
| Merge without a checkout        | tree merge with conflict listing                                               | `projections.rs::combine_text`               |
| Merge base and ancestry         | revision walk, merge-base, commit-graph                                        | the base-equals-target approximation         |
| Changed-path list               | tree diff between two commits                                                  | `commit_paths`                               |
| Path history and blame          | revision walk filtered by path, blame                                          | `commit_paths`                               |
| Data attached to any object     | notes: a ref whose tree is keyed by object id, written with the tree editor    | the `representations` and `projections` rows |
| Extract a tree to a directory   | worktree checkout from a tree id into a scratch path                           | `git archive`                                |
| Fetch and clone                 | transport and negotiation                                                      | `git_interop.rs` import                      |
| Push                            | **not in gitoxide yet.** Sharp implements send-pack over `gix-transport` (§16) | `git_interop.rs` export                      |
| Hash                            | SHA-1 with collision detection, SHA-256 per git's transition                   | the two SHA-256 schemes                      |

Owner decision, 2026-10-14 (review-docs-042): **object ids are git's ids, SHA-1 by default.** A repository uses SHA-256 only when git's own object-format transition puts it there. Sharp has no native id scheme of its own. The SHA-256 native ids, the JSON single-parent commit records and the two SHA-256 id schemes are retired, so the question of converging them is closed.

Every verb in this document is implemented through these calls. Where a later section describes a step in git's vocabulary, such as "read-tree then write-tree", it names the semantics, not a command.

## 4. Repository layout

A repository Sharp works on is a standard `.git` directory plus three things.

**Refs Sharp owns.**

| Ref                                        | Holds                                                   | Rebuildable |
| ------------------------------------------ | ------------------------------------------------------- | ----------- |
| `refs/sharp/projections/<target>/<branch>` | the speculative merge of a branch over a target (§6)    | yes         |
| `refs/sharp/episodes/<episode-id>`         | an episode's append-only tree (§9)                      | no          |
| `refs/sharp/ops`                           | the operation log (§8.1)                                | no          |
| `refs/sharp/mono/main`                     | the monorepo projection's view commit (§11)             | yes         |
| `refs/notes/sharp/footprint`               | per commit: read set and write set (§5)                 | partly      |
| `refs/notes/sharp/conflict`                | per projection commit: status and conflict terms (§6.1) | yes         |
| `refs/notes/sharp/resolutions`             | per term id: the resolved blob (§6.1)                   | yes         |
| `refs/notes/sharp/symbols`                 | per blob: symbols defined and referenced (§12)          | yes         |
| `refs/notes/sharp/drift`                   | per episode tip: declared paths versus actual (§12)     | yes         |

Notes keyed by a term id or an episode id attach to a blob whose content is that id, so every note still hangs off a real object.

**Policy, versioned in the repository under `.sharp/`.** All optional.

- `policy.toml`: the gate command, the changeset size limit, the push remote.
- `resources.toml`: path patterns mapped to named resources (§12).
- `mono.toml`: members of a monorepo projection (§11), when no workspace is configured.
- `workspace.toml`: the organisation workspace's URL and name, and `retain` ([`workspace-backend.md`](./workspace-backend.md) §6). Design only.
- `tasks/<id>.toml`: a planner's declared paths for a task (§12).
- `hooks/<event>/*`: pre-merge hooks, same contract as `hooks.rs`.

**Runtime state, unversioned, under `<git-dir>/sharp/`.**

- `task/current.json`: the open task, if any (§9). `task/lock` serialises its readers and writers across processes.
- `mono/<member>.git`: bare clones of remote members (§11).
- `gate-target/`: cargo's build cache for the gate (§7), so a second landing does not rebuild the world.

## 5. Changesets

A changeset is the unit of agent work, as in Scion: a parent commit, a set of changed paths with blob ids, and provenance. In Sharp a changeset is an ordinary commit, built with no working copy.

`sharp write-changeset` takes a parent commit, a list of files to add or replace with their bytes and modes, a list of paths to delete, a message, and trailers. It:

1. Writes each file's bytes as a blob.
2. Opens the parent's tree in the tree editor, applies the adds, replacements and deletions, and writes the new tree.
3. Writes a commit with that tree, the parent, the message, and the trailers `Change:`, `Agent:`, `Model:`, `Harness:`, `Episode:`.
4. Diffs the parent tree against the new tree to get the write set. Takes the read set from the open task (§9), if any.
5. Writes the footprint note on the commit: `{writes: [paths], reads: [paths], resources: [names]}`, with resources derived from `.sharp/resources.toml`.
6. Returns the commit id. It moves no ref. A branch ref, if the caller names one, is moved by compare-and-swap and the move is logged (§8.1).

`Change:` is the stable identity jj calls a change id. Fan-out siblings share it. A changeset re-parented by fission (§12) keeps it and adds `Supersedes:`. An agent tracks its change, never a commit id.

## 6. Projections

A projection is the merge of a branch over a target, kept as a commit, recomputed on demand.

`sharp projection <branch> [--target <ref>]`:

1. Finds the merge base of the two tips.
2. Runs the library's tree merge. The result is a tree plus a list of conflicted paths.
3. For each conflicted path only, fetches the base, ours and theirs blobs and runs the Tier-1 ladder from `tier1.rs`: file-rename redirection, symbol-rename propagation through rust-analyzer or the tsserver bridge, AST whitespace equivalence, concat additions, modify/delete escalation. A resolved path's blob replaces the conflicted entry through the tree editor.
4. For each path still unresolved, computes a term (§6.1) and applies a memoized resolution if one exists.
5. Writes a commit of the final tree with the branch tip as parent, the target tip and merge base in its message, and the later tip's time as its time, so the same inputs give the same commit id and a moved tip gives a new one. Moves `refs/sharp/projections/<target>/<branch>` to it, and writes the status note: `clean`, or `dilemma` with the terms.
6. Prints the status, the commit, the tree, and the terms.

A projection is a cache. Losing it costs one recompute. Staleness needs no trigger: Sharp owns every ref move, so the verb that moves a ref also deletes the projections that depend on it. `merge-tree` is cheap enough that nothing runs in the background. `sharp watch` is an optional convenience that recomputes on every ref move, not a service the design depends on.

### 6.1 Conflicted commits and memoized resolution (from jj)

A clash must never leave an agent holding a broken working copy. It has no working copy. It holds a commit.

**A dilemma is a commit.** When the ladder leaves paths unresolved, `sharp projection` still writes the projection commit. Its tree is the library's merge output for those paths. The conflict note holds the **term** for each: the three blob ids (base, ours, theirs), the Tier-1 classification, and a term id that is the hash of the three blob ids. The same three blobs give the same term id on any machine. This note is the dilemma payload.

**Resolution is a changeset.** `sharp dilemma <branch>` prints the terms with the three sides materialised. The agent writes a resolved file and runs `sharp resolve <term-id> <file>`. Sharp writes the blob, records it under the resolutions note for that term id, appends a resolution changeset to the branch, and recomputes the projection. The resolution is in history, so it survives the agent, the sandbox and a restart.

**Resolutions propagate.** Every later projection that meets the same term id applies the memoized blob without asking. A fleet pays for each genuine decision once. The memo is a note, rebuildable from the resolution changesets.

**Terms cancel by recomputation.** jj simplifies conflict algebra when a conflicted commit is rebased. Sharp never rebases a conflicted commit. It recomputes the projection from the branch tip and the current trunk. If trunk moved so that the other side now equals the base, the term is gone with no algebra. If a sibling superseded the branch, the projection is deleted.

**Recovery recipe for an agent.** On a dilemma: read the terms, resolve the ones it understands, leave the rest, land the landable prefix through fission (§12), and record the remainder in the episode. Nothing is lost at any step because every step is a commit.

### 6.2 Projection contract

The confounding-merge corpus (§13) exposed eight points a builder must not guess. They are fixed here.

1. **Output.** `sharp projection` prints `{"status": "clean"|"dilemma", "commit": <id>, "tree": <id>, "target": <ref>, "branch": <ref>, "base": <id>, "terms": [...]}`. Exit 0 on `clean`, 2 on `dilemma`. There is no `stale` status. A projection is recomputed whenever it is asked for and its inputs moved, so the verb never reports staleness; `sharp watch` is the only thing that uses the word.
2. **The ref is always written.** On both statuses the projection commit exists and `refs/sharp/projections/...` points at it before the verb prints, so a dilemma tree is addressable for inspection and for the corpus check.
3. **Ref naming.** A `/` in a target or branch name is encoded as `%2F` in the projection ref. The conflict note carries the decoded `target` and `branch`, and every lookup goes through the note, never by parsing the ref name.
4. **Sides are symmetric.** The ladder runs rename detection and symbol-rename propagation on both sides. A rename on the branch with a stale call on the target, and the same merge with the sides swapped, both resolve clean.
5. **Rename plus edit.** When the renaming side also edited the file, the rename-redirect rung merges three-way at the new path. Both sides' edits land. Dropping the renaming side's in-file edit is a defect.
6. **Modes.** Tree entries carry modes everywhere: in the footprint, the tree editor, and the merge. A mode change on one side with a content change on the other is clean and both apply. A mode conflict is a dilemma term with the two modes in place of blob ids.
7. **`.sharp/resources.toml` schema.** A list of `[[resource]]` tables, each with `name = "<string>"` and `paths = ["<glob>", ...]`. A path matching any glob carries that resource name in its footprint. Two changesets that add or modify different paths under one resource interfere, which is how two migrations with the same number become a dilemma.
8. **Honesty.** A signature change on one side and a new caller of the old signature on the other is a dilemma. A deleted declaration and a new caller is a dilemma. A trait method added on one side and a new implementor on the other is a dilemma. The ladder never returns clean for a tree the gate would refuse when both sides compiled alone.

## 7. The gate

The gate is the one place a tree touches disk. `sharp land`, never the agent, extracts the projection tree into a scratch directory through the library's checkout, runs the gate command there, and deletes the directory whether the gate passes or fails. Nothing is left behind. This retires the finding that refused merges stayed in the caller's workspace.

The gate command is detected from the tree: `Cargo.toml` gives `cargo check`, `tsconfig.json` gives `tsc --noEmit`, `go.mod` gives `go vet`. `.sharp/policy.toml` overrides it. The policy file and the pre-merge hooks are read from the target tip, never from the candidate projection tree (SUITE-9), so the branch being landed cannot change its own gate. A tree with no detected gate lands on the merge result alone and says so in the landing record.

Pre-merge hooks come from the target tip and run in the candidate directory with the JSON contract of `hooks.rs`. A non-zero exit or a timeout vetoes.

**Incremental re-gate.** The projection note records the trunk commit the gate last ran against. On a landing retry, if trunk moved, Sharp diffs the old and new trunk trees and intersects the changed paths with the changeset's footprint. An empty intersection lands without re-running the gate. This is what keeps landing throughput above one per gate-time.

The gate command and the hooks are the only subprocesses Sharp ever starts.

## 8. Landing

`sharp land <branch> [--target <ref>] [--no-push]`:

1. Requires a clean projection. On a dilemma it prints the terms and stops.
2. Runs the gate (§7), unless the incremental rule skips it.
3. Writes a two-parent merge commit of the projection tree, parents target tip then branch tip.
4. Moves the target ref to it by compare-and-swap against the tip the projection was computed from. On failure, recomputes the projection and retries, up to a bounded count.
5. Logs the operation (§8.1), deletes dependent projections.
6. If the repository has a push remote and `--no-push` is absent, pushes the target ref. A rejected push is the same compare-and-swap one hop away and is retried the same way. GitHub branch protection, if present, stays in force.

A real merge commit, landed by git's own compare-and-swap semantics. No queue holds the tip ([`branch-semantics.md`](./branch-semantics.md), "Landing without a merge queue"). Several agents on one machine share one repository and rely on ref transactions. Several machines share the remote. In neither case does Sharp run as a service.

### 8.1 Operation log and undo (from jj)

Every verb that moves a ref appends an operation to `refs/sharp/ops`: a commit whose tree holds one file naming the refs moved, each with the id before and after, the verb, and the episode. The log is linear. Its ref moves by compare-and-swap like any other.

`sharp undo` reverses the last operation by moving each ref from its after-id back to its before-id, failing loudly if anything moved since. `sharp undo --episode <id>` reverses every operation that episode performed, newest first, which is jj's episode-scoped restore. Reversed commits stay addressable by id and keep their notes, so a bad run becomes labelled data instead of lost work. The reflog remains underneath as the recovery of last resort.

**Recovery commits are unnecessary.** jj snapshots a crashed workspace into a recovery commit. Sharp agents have no workspace. Every `write-changeset` is a durable commit, so a crash loses at most the work since the last write.

## 9. Tasks and episodes

A task is the unit of agent attention. An episode is its record. Episodes are the one thing git does not already model, so they live under refs.

`sharp task start [--change <id>] [--agent --model --harness] [--paths ...]` opens `<git-dir>/sharp/task/current.json` with an episode id, the declared paths, and provenance, and writes the episode's first commit. `sharp read` and `sharp task touch` append to the task's read set. `sharp task finish [--status completed|failed|abandoned] [--promoted <commit>]` writes the closing event and clears the open task. `sharp task drift <id>` compares declared paths with the union of footprint writes of commits carrying `Episode: <id>` and stores the result as a note (§12). `sharp task redact <id> <event>` replaces one event blob with a redaction record in a new commit.

```
refs/sharp/episodes/<episode-id>
  meta.json          agent, model, harness, tool versions, decoding params, parent commit, declared paths
  events/0001.json   start, touch, tool call, tool result, intermediate patch, validation, judge, finish
  events/0002.json
  links.json         sibling, retry-of, replay-of, superseded-by
  artifacts/<blob>   bytes of every blob-backed artifact, kept reachable from the ref
```

`src/episode.rs` is the library that writes and reads this tree. A second finish, and any event after finish, is refused. [`agent-harness-integration.md`](./agent-harness-integration.md) states its invariants and the replay recipe.

Each append is a new commit on the episode ref, built with the tree editor. Redaction is a commit that replaces the blob and names who redacted it, so the audit trail is the ref's own history. The promoted commit carries `Episode:` in its trailer, which is the link in the other direction. Failed siblings stay under their own refs, which is the negative-example corpus the whitepaper describes.

A query such as "every failed sibling of this task on this model" needs an index. The index is in memory, built by walking `refs/sharp/episodes/*`, and never persisted. Nexum integration is out of scope.

## 10. The verb set

Every verb runs inside the repository found from `--repo` or the current directory, prints one JSON object on stdout, and appends to the operation log when it moves a ref. Exit codes: 0 success, 2 dilemma or refusal (the output says which), 3 compare-and-swap lost after retries, 64 not implemented, 1 any other error.

| Verb                                                                   | Does                                                                                                                            | Section                                                   |
| ---------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------- |
| `read <ref> <path>`, `tree <ref> [<path>]`                             | Serve a blob or a tree listing by id. Record the read in the open task.                                                         | §5, §9                                                    |
| `show <commit>`                                                        | Commit metadata, trailers, changed paths, footprint note.                                                                       | §5                                                        |
| `log [<ref>] [-- <path>]`                                              | Revision walk with trailers and changed paths.                                                                                  | §3                                                        |
| `diff <a> <b> [-- <path>]`                                             | Tree diff as JSON, with per-file patches on request.                                                                            | §3                                                        |
| `blame <ref> <path>`                                                   | Line attribution.                                                                                                               | §3                                                        |
| `write-changeset`                                                      | Build a commit from a parent and changed files, with footprint note.                                                            | §5                                                        |
| `projection <branch> [--target]`                                       | `clean` or `dilemma` with terms (§6.2).                                                                                         | §6                                                        |
| `dilemma <branch>`, `resolve <term> <file>`                            | Materialise terms, record a resolution, recompute.                                                                              | §6.1                                                      |
| `land <branch> [--target] [--no-push] [--fission]`                     | Gate, compare-and-swap, push; or land the landable prefix.                                                                      | §7, §8                                                    |
| `undo [--episode <id>]`                                                | Reverse operations.                                                                                                             | §8.1                                                      |
| `task start\|touch\|finish\|drift\|redact`                             | Open, annotate, close a task; report drift; redact an event.                                                                    | §9                                                        |
| `admit <task> [--paths ...]`                                           | Compare declared paths with in-flight footprints.                                                                               | §12                                                       |
| `clone <url> [<dir>]`, `fetch [<remote>]`, `push [<remote>] [<ref>]`   | Transport, through the library and Sharp's send-pack.                                                                           | §3                                                        |
| `mono members\|ref\|build`                                             | Maintain the monorepo projection.                                                                                               | §11                                                       |
| `symbol-selection --base <rev> --metadata <file> [--drop-trait-impls]` | The tests that reach the items a diff changed, by rust-analyzer, or the reason it falls back. CI's level three, in shadow mode. | `docs/engineering-strategy.md`, "Symbol-level merge runs" |
| `ci-trace --base <oid> --head <oid> [--check <id>=<kind>]...`          | What two commits of a bare repository differ in by meaning, and which checks must run. Prototype.                               | Forge prototype plan, section 4.6                         |
| `workspace status\|watch\|lock\|release\|land\|sync\|gc`               | The organisation workspace. Design only; replaces `watch` and `mono land`.                                                      | §11, [`workspace-backend.md`](./workspace-backend.md) §7  |

A task that needs tests runs them in the same scratch directory as the gate, from a tree id, through `sharp land --dry-run` or a dedicated `sharp scratch <tree> -- <command>` verb that extracts, runs, and deletes.

### 10.1 Errors

Every verb and every library function returns `SharpError` (`src/error.rs`). A verb prints it as `{"error":{"kind":...,"message":...},"exit":<code>}` on stderr and exits with its code. `SharpError::kind` is the stable name a caller matches on. `SharpError::exit_code` is the mapping above. "Retry" says whether running the same call again can succeed without a change to its inputs.

| Variant                 | `kind`                    | Exit | Returned by                                                                  | Retry                                             |
| ----------------------- | ------------------------- | ---- | ---------------------------------------------------------------------------- | ------------------------------------------------- |
| `RepoNotFound`          | `repo_not_found`          | 1    | `transport`, when a local remote path holds no repository                    | No                                                |
| `RefNotFound`           | `ref_not_found`           | 1    | Any verb given a ref, branch or episode id that does not exist               | No                                                |
| `RefCasFailed`          | `ref_cas_failed`          | 3    | `gitlib`'s compare-and-swap, after the caller's own retries are spent        | Yes: re-read the ref and recompute on the new tip |
| `NotImplemented`        | `not_implemented`         | 64   | `watch`, and the parts of `mono` that are not built (§16)                    | No                                                |
| `Refused`               | `refused`                 | 2    | A policy, size limit, non-fast-forward, finished episode or double finish    | No: the message names what to change              |
| `Dilemma`               | `dilemma`                 | 2    | `projection` and `land`, when terms are open (§6.1)                          | After `resolve`                                   |
| `Usage`                 | `usage`                   | 1    | Bad command-line input or a bad argument to a library call                   | No                                                |
| `Git`                   | `gitlib`                  | 1    | gitoxide, through `gitlib`                                                   | Only if the cause was transient, such as a lock   |
| `ObjectNotFound`        | `object_not_found`        | 1    | `read`, `blame` and the episode reader, for an id the store does not hold    | No                                                |
| `InvalidArtifact`       | `invalid_artifact`        | 1    | `episode`, for an unknown kind or an event with both or neither payload      | No                                                |
| `InvalidRedaction`      | `invalid_redaction`       | 1    | Nothing today: the variant is kept for the API and never returned            | No                                                |
| `GitInterop`            | `git_interop`             | 1    | Nothing today: the import and export modules are deleted (§14)               | No                                                |
| `RustAnalyzerProcess`   | `rust_analyzer_process`   | 1    | `rust_analyzer_client`, when the server is missing, will not start, or dies  | After installing rust-analyzer                    |
| `TsserverBridgeProcess` | `tsserver_bridge_process` | 1    | `tsserver_bridge_client`, when the runtime or script is missing, or dies     | After installing the runtime and `typescript`     |
| `Protocol`              | `protocol`                | 1    | Either language-server client, for a bad message; `ast_equivalence`'s parser | No                                                |
| `Timeout`               | `timeout`                 | 1    | Either language-server client, when a reply exceeds `timeout_ms`             | Yes, with a larger `timeout_ms`                   |
| `CargoCheckFailed`      | `cargo_check_failed`      | 1    | `cargo_check`, when `cargo check` reports an error                           | No                                                |
| `SandboxUnavailable`    | `sandbox_unavailable`     | 1    | `cargo_check`, when no sandbox launcher is configured                        | No, until `SHARP_CHECK_SANDBOX` is set            |
| `CargoCheckProcess`     | `cargo_check_process`     | 1    | `cargo_check`, when `cargo` cannot be started or its output is unreadable    | After fixing the toolchain                        |
| `MergeRefused`          | `merge_refused`           | 2    | `semantic_merge_rust` and `land`, when the gate fails or times out (§7)      | No: the diagnostics name what to fix              |
| `HookVeto`              | `hook_veto`               | 2    | `hooks`, `land` and `semantic_merge_ts`; `tier1_merge` turns it into a term  | No: the hook's reason names what to fix           |
| `Io`                    | `io`                      | 1    | Any file or process operation                                                | Only if the cause was transient                   |
| `Json`                  | `json`                    | 1    | Any read of a note, an episode file or a bridge reply that is not valid JSON | No                                                |

## 11. The monorepo projection

> **Extended by [`workspace-backend.md`](./workspace-backend.md), owner decision 2026-10-14.** The manifest moves into a workspace backend, git or Postgres. The workspace is advisory: the manifest follows member trunks and never gates them. A cross-member change still lands one member at a time, in dependency order, and can stop partway, as "Writing" below says.

Owner decision, 2026-10-14: an organisation with many repositories gets one view of all of them, the way Scion's monorepo gives Anthropic one view, without merging any history. The view is a projection: derived, rebuildable, and read through the same verbs as any repository.

**Building the view.** With a workspace configured, the members and their commits come from the workspace manifest ([`workspace-backend.md`](./workspace-backend.md) §3.1). Without one, a projection repository lists its members in `.sharp/mono.toml`: a name, a source (local path or remote URL, fetched into a bare clone under `<git-dir>/sharp/mono/`), and a ref. Its object database reaches every member's objects through `objects/info/alternates`, so nothing is copied. `sharp mono build` opens an empty tree in the editor, inserts each member's tip tree under its name as a subtree, writes the root tree, writes a commit with the previous view as parent and a message listing each member's ref and commit, and moves `refs/sharp/mono/main` by compare-and-swap. Only the root tree is new. Every member subtree is shared by id with the member repository. A rebuild after a member ref moves costs one subtree insertion per member.

**Reading.** `sharp read`, `sharp log -- <member>/<path>` and `sharp diff` over the view work unchanged. An agent reads only the paths it needs, so the view is sparse by construction. There is no fully materialised copy anywhere, which is the property Scion names.

**Writing.** A changeset against the view is split by its top-level prefix into one changeset per member repository. Each lands in its member with that member's compare-and-swap and that member's remote. The view is rebuilt afterwards. The `Change:` trailer carries one id across every member commit, which is the cross-repository change that [`monorepo-isolation.md`](./monorepo-isolation.md) proposes as the unit. Landing across members is ordered and recorded, not atomic. Remotes offer no cross-repository transaction, and Sharp does not pretend to one. A member that refuses leaves the earlier members landed and the change marked partial in its episode.

**Mergeability.** A projection of a cross-member branch is the conjunction of the per-member projections. One dilemma anywhere is a dilemma for the change.

**Why not submodules.** Submodules record pointers and need a checkout per member, which is the working copy the design removes.

**One real monorepo remains the simpler answer.** An organisation that can consolidate its repositories into one, importing each with its history as a subtree, gets one trunk, one compare-and-swap, one gate, and no partial landings. The projection serves organisations that cannot or will not consolidate. Which is the default for the appliance customer is open (§16).

## 12. Reconciliation with the whitepaper

The whitepaper's promises fall into two groups. The storage-level ones are kept by §3 to §9. The rest, which make agentic development faster and conflict-free, are delivered by the footprint note of §5 and a few verbs that read it.

| Whitepaper promise                                           | Status             | On git's formats                                                                                                                                                                                                                                                                                                                          |
| ------------------------------------------------------------ | ------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Content-addressed snapshots as the root                      | Kept               | Git trees.                                                                                                                                                                                                                                                                                                                                |
| Six-verb kernel, workflows composed on the client            | Kept               | The verbs of §10.                                                                                                                                                                                                                                                                                                                         |
| No-non-compiling merge                                       | Kept               | The gate of §7.                                                                                                                                                                                                                                                                                                                           |
| Continuous speculative merge, landing is promotion           | Kept               | §6 and §8.                                                                                                                                                                                                                                                                                                                                |
| Landing without a merge queue                                | Kept               | §8.                                                                                                                                                                                                                                                                                                                                       |
| Git interop with byte-identical ids                          | Kept, trivially    | It is git's format.                                                                                                                                                                                                                                                                                                                       |
| Episodes: provenance, failed siblings, replay, redaction     | Kept               | §9.                                                                                                                                                                                                                                                                                                                                       |
| Structured dilemmas, no conflict markers for the agent       | Kept, strengthened | A dilemma is a commit with a canonical term, and resolutions are memoized (§6.1).                                                                                                                                                                                                                                                         |
| Footprints: read and write sets per operation                | Delivered here     | **Write set** is the tree diff of the changeset. **Read set** is captured, not reconstructed: every `sharp read` during a task is recorded, and a harness that reads files directly reports them through `sharp task touch`. Stored as the footprint note. Path level first, symbol level when extractors exist.                          |
| Independence certificate, tri-state                          | Delivered here     | Intersection of footprints. Empty is independent. Non-empty is dependent. A language with no extractor yields unknown, treated as dependent.                                                                                                                                                                                              |
| Semantic representations keyed by object id                  | Delivered here     | Notes on blob ids under `refs/notes/sharp/symbols`, written by tree-sitter or rust-analyzer in the gate directory. Rebuildable.                                                                                                                                                                                                           |
| Resource-extended footprints across language seams           | Delivered here     | `.sharp/resources.toml` maps paths to resources: schema files, config keys, proto files, migrations. Two changesets touching one resource interfere regardless of language.                                                                                                                                                               |
| Dynamic phases: admission by disjoint footprints             | Delivered here     | `sharp admit <task>`: the task's declared paths against the footprints of every commit reachable from a branch or projection ref but not from the target, plus open task declarations. A planner such as forgectl supplies the paths. This is the prevention that conflict-free trunk development requires.                               |
| Branch fission: land the landable prefix                     | Delivered here     | `sharp land --fission`: merge each changeset of the branch onto trunk in order. Those that merge clean and whose footprint avoids the conflict set land. The rest are re-parented onto the new trunk by a merge with the old parent as base, committed as new changesets carrying `Supersedes:`, on `<branch>-deferred`. No working copy. |
| The plan loop: footprint hypothesis updated by measurement   | Delivered here     | `sharp task drift <id>` compares declared paths with actual writes, prints the difference, stores it as a note. A planner reads it and tightens its plan. Sharp takes no planning decision itself.                                                                                                                                        |
| Oracle discipline, warm language servers                     | Deferred           | Language servers run in the gate directory from a tree id. Warming per `(feature, target)` is an optimisation, not a promise.                                                                                                                                                                                                             |
| The queryable-substrate moat: joins across objects, episodes | Declined           | Notes, `sharp log`, and the in-memory episode index. Weaker ad-hoc queries, accepted.                                                                                                                                                                                                                                                     |
| A concurrency runtime for the development plan               | Delivered here     | Footprints, certificate, admission and the plan loop are the runtime. `sharp` holds the footprints and answers `admit` and `drift`. Any planner holds the plan: forgectl in the appliance, a Makefile or a person elsewhere.                                                                                                              |

Three further gaps come from the adversarial review of 2026-10-14:

| Gap                                                      | On git's formats                                                                                                                                          |
| -------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Every landing retry re-runs the gate, capping throughput | Incremental re-gate (§7).                                                                                                                                 |
| Behavioural breakage lands and blocks every agent        | Run the tests of crates affected by the changed paths after landing. Auto-revert a red trunk with `sharp undo`. Both are consumers of the footprint note. |
| Nothing bounds changeset size                            | A size limit per changeset in `.sharp/policy.toml`, until fission is built. Large changesets are split by the agent before `land`.                        |

**Order of delivery.** Footprint note first, since four promises consume it. Then `admit`, since prevention is the goal. Then incremental re-gate, then fission. Symbol-level extractors replace path-level footprints last, without changing any consumer.

**One honest limit remains.** The certificate ceiling is type-level, as whitepaper.md, "The type-level ceiling", states. Two changes with disjoint footprints can still break a runtime invariant together. Affected-crate tests after landing are the complement, not a replacement.

## 13. Proof: the confounding-merge corpus

Owner decision, 2026-10-14: the experiment passes when merges that confound plain git are seamless under Sharp. The acceptance test is a corpus under `crates/sharp/tests/confound/`.

- Each case is a script that builds a throwaway repository with a base and two branches such that git's own merge either conflicts or silently produces a wrong result, plus an `expect.toml` naming the taxonomy row from [`merge-conflict-taxonomy.md`](./merge-conflict-taxonomy.md), the git outcome, the required Sharp outcome (`clean`, or `dilemma` where two resolutions are both valid), and a check command the merged tree must pass.
- `run.sh` runs every case under git and under `sharp projection`, runs the check in the projection tree, and prints a scoreboard.
- The corpus runs with the `git` binary shadowed by a shim that fails, so a Sharp that shells out fails the whole corpus.
- Honesty rule: a case where one side changes a signature and the other adds a caller must be a dilemma or a refusal, never clean-but-broken. A case that git handles correctly is not a confounding merge and is removed.

Every case green, with dilemmas only where `expect.toml` says so, is the definition of done for the experiment. The whitepaper's base-rate experiment, the split between structural and behavioural integration failures, is measured on the same corpus.

## 14. What stays, what goes

| Module                                                                            | Fate                                                                       |
| --------------------------------------------------------------------------------- | -------------------------------------------------------------------------- |
| `tier1.rs`, `oracle.rs`, `file_rename.rs`, `ast_equivalence.rs`, analyzer clients | Stay. They operate on blobs.                                               |
| `semantic_merge.rs`, `cargo_check.rs`, `merge_flow.rs`                            | Stay, re-pointed at a scratch directory extracted by the library.          |
| `hooks.rs`                                                                        | Stays. Runs in the gate directory.                                         |
| `episode.rs`                                                                      | Rewritten to write refs instead of rows. Same model.                       |
| `commit.rs`                                                                       | Becomes the changeset writer of §5.                                        |
| `projections.rs`                                                                  | Becomes the tree-merge wrapper of §6.                                      |
| `refs.rs`                                                                         | Becomes ref transactions plus the operation log.                           |
| `object.rs`, `workspace.rs`                                                       | Deleted. The library is the object store.                                  |
| `git_interop.rs`, `git_canonical.rs`                                              | Deleted. Interop is fetch, push and clone.                                 |
| `runtime_signal.rs`                                                               | Moves to sf-db as `forge.runtime_signals`, keyed by commit id.             |
| `sqlx` and the `sharp` Postgres schema                                            | Removed from the crate. Retired from `crates/sf-db/seed/schema.sql`.       |
| New: `gitlib.rs`                                                                  | The one module that talks to gitoxide. Every other module goes through it. |
| New: one module per verb, `main.rs`, `cli.rs`                                     | The binary.                                                                |

Done 2026-10-20. `sf-cli`, `sf-loop`, `nexum` and `sf-db` no longer use a Postgres path in Sharp, and the `postgres` cargo feature is deleted. The `sharp` schema is out of the master seed: an older database keeps its `sharp` tables untouched, and only `runtime_signals` moves, rows and all, to sf-db's `forge` schema (`crates/sf-db/seed/schema.sql`, schema version 4).

## 15. Scale posture

The appliance is one node with a handful of agents. Git's packfiles and commit-graph serve that for free. No load test is claimed. The numbers in [`scale-limits.md`](./scale-limits.md) are retired with the Postgres store. When measurement shows a limit, the first move is the one Scion's write-up suggests for git: a smarter remote, not a different store and not a Sharp service.

## 16. Open items

Recorded at the Cleanup of §14, 2026-10-14. Every claim below was checked by running the binary against throwaway repositories with the `git` binary shadowed by a shim that fails.

### 16.1 What works

Every verb was exercised with `git` absent, and `git fsck --strict` was clean afterwards in every repository.

| Verb                                       | Verified behaviour                                                                                                                                                                                                                                                                                                      |
| ------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `read`, `tree`                             | Blobs and listings by ref, path or raw tree id; base64 for binary; reads recorded in the open task.                                                                                                                                                                                                                     |
| `show`, `log`, `diff`, `blame`             | Commit order, changed paths, renames, `-U` hunk headers and blame lines match git's output on the same history.                                                                                                                                                                                                         |
| `write-changeset`                          | Adds, replacements (modes 100644, 100755, 120000), deletes, `--json` on stdin, trailers, footprint note with resources, empty-tree results, `--branch` by compare-and-swap (a lost race exits 3), paths with `.`, `..`, `.git` or empty components refused before any object is written.                                |
| `projection`                               | Clean or dilemma with terms; the ref is written on both; `/` in names encoded as `%2F`; eight processes racing on one projection ref write one commit and one log entry.                                                                                                                                                |
| `dilemma`, `resolve`                       | Sides materialised (utf8 or base64); a resolution is a changeset on the branch; the memo propagates to a second branch meeting the same three blobs; the memo is written only after the branch compare-and-swap wins.                                                                                                   |
| `land`                                     | Gate detected from `Cargo.toml` or `.sharp/policy.toml`, scratch directory always deleted (read-only leftovers made writable, a timed-out gate's process group killed), incremental re-gate skipping a disjoint trunk delta across processes, hooks veto, compare-and-swap retry, push unless `--no-push`, `--dry-run`. |
| `land --fission`                           | Lands the landable prefix as one merge commit per changeset, defers the rest on `<branch>-deferred` with `Supersedes:`; a followed conflict stays open as an `inherited` term; nothing landed is a dilemma, exit 2.                                                                                                     |
| `undo`, `undo --episode`                   | Every reverse move in one ref transaction; a ref that moved since refuses with exit 2 naming it; a race between check and transaction exits 3; undo of undo redoes; an interleaved episode is refused before anything moves.                                                                                            |
| `task start\|touch\|finish\|drift\|redact` | Episode refs with `meta.json`, `events/NNNN.json`, `links.json`; a file lock serialises concurrent starts and touches; drift covers changesets that moved no ref; finish survives a deleted episode ref.                                                                                                                |
| `admit`                                    | Declared paths, `.sharp/tasks/<id>.toml`, globs and directories against in-flight footprints and open tasks; projection commits and landed commits are not counted.                                                                                                                                                     |
| `clone`, `fetch`, `push`                   | `file://` and `git://` remotes; annotated tags travel as tag objects; a non-fast-forward push is refused with exit 2 before any object is sent; a lost remote race exits 3.                                                                                                                                             |
| `mono members`, `mono ref`, `mono build`   | Three local members through `objects/info/alternates`; rebuild after a member advances is one linear view commit; an empty-tree member is a real object in the view; concurrent builds converge on one commit.                                                                                                          |
| The confound corpus (§13)                  | 28 cases, 0 git mismatches, 0 sharp mismatches, with the honesty gate turning a clean-but-broken tree into `gate` terms.                                                                                                                                                                                                |

### 16.2 What is missing

1. `watch` exits 64. [`workspace-backend.md`](./workspace-backend.md) replaces it with `workspace watch`, which is also unbuilt.
2. `mono land` exits 64, and a member whose source is a URL exits 64: `mono` needs `clone` into `<git-dir>/sharp/mono/` wired in. The split of a view changeset into per-member changesets (§11, "Writing") is not built. [`workspace-backend.md`](./workspace-backend.md) replaces `mono land` with `workspace land`. No part of the workspace design is built.
3. The `sharp scratch <tree> -- <command>` verb of §10 is not built. `sharp land --dry-run` runs the gate from a tree id and deletes the directory, which covers the stated need.
4. `refs/notes/sharp/symbols` is never written. Footprints are path level only; the symbol-level extractors of §12 are not built. `admit` therefore answers at path level.
5. The changeset size limit of `.sharp/policy.toml` (§12, third gap) is not read. The policy keys that exist are `[gate] command`, `[gate] timeout_seconds` and `[push] remote`.
6. Affected-crate tests after landing and the auto-revert of a red trunk (§12, second gap) are not built.
7. Transport moves only `refs/heads/*`, `refs/tags/*` and tracking refs. Footprint, conflict, resolution and drift notes, the operation log and episode refs do not travel over `push`, `fetch` or `clone`. Which Sharp refs a remote carries is an owner decision.
8. `write-changeset` needs `--parent <commit>`, so Sharp cannot create a root commit in an empty repository. `push` takes a ref name, not a `src:dst` refspec.
9. `resolve` always re-adds the file, so a modify/delete term cannot be resolved by deletion. A resolution that returns a path to its base content is lost on recompute, because git's three-way rule then takes the other side (§6.1, "terms cancel by recomputation"): an agent cannot express "revert both sides" through `resolve`.
10. `write-changeset --branch` moves a ref without deleting the projections that depend on it; `land`, `undo` and `push` do. §6 says every ref move does.
11. If a ref transaction succeeds but the append to `refs/sharp/ops` loses sixteen compare-and-swap retries, the refs are moved and the operation is unlogged. The log ref and the moved ref cannot share one transaction.
12. The in-memory episode index of §9 ("every failed sibling of this task on this model") is not built.
13. The two-code situation an agent sees when a push loses the remote race: exit 3 when the compare-and-swap is observed, exit 2 with "fetch first" when the remote already holds an unknown commit. Both are within §10.
14. Closed 2026-10-20: the `sharp` Postgres schema is retired from `crates/sf-db/seed/schema.sql`. The seed neither creates nor drops the retired tables, because they can hold rows.

### 16.3 Deviations taken

1. **§14 module fates.** `commit.rs`, `projections.rs` and `refs.rs` were deleted rather than rewritten; their roles live in `changeset.rs`, `projection_git.rs`, `gitlib.rs` and `ops.rs`. The Postgres `episode.rs` was not rewritten to refs; it was deleted, and on 2026-10-20 a new `episode.rs` became the refs-based episode library that `task.rs` calls. The Postgres `episode.rs`, `repo.rs`, `runtime_signal.rs` and `merge_flow.rs` were deleted on 2026-10-20 once `sf-cli` and `sf-loop` stopped calling them. `runtime_signal.rs` lives on in sf-db, not in Sharp, and `merge_flow.rs` has no successor: sf-loop calls `semantic_merge_rust`, whose gate already runs in a scratch directory. `object.rs`, `workspace.rs`, `git_interop.rs` and `git_canonical.rs` are deleted as §14 says. No build has `sqlx`.
2. **Subprocesses.** §7 says the gate command and the hooks are the only subprocesses. Sharp also starts the language servers the ladder detects at run time, as §2.2 allows (`rust-analyzer`, `tsserver-bridge`), and `cargo check` as the gate of `semantic_merge.rs`. A `rustup which rust-analyzer` call was removed; the toolchain directories are read from disk instead. Sharp never starts `git`: `grep -rn 'Command::new' crates/sharp/src` lists clap's builder plus exactly those spawns.
3. **The semantic-merge gate.** `semantic_merge_rust` seeds a scratch directory from the `HEAD` tree of the repository that contains `workspace_root` through `gitlib::checkout_tree`, or from a copy of a plain directory, writes the merged files there, runs `cargo check` there with the cache under `<git-dir>/sharp/gate-target`, and deletes it. That check runs the merged crate's `build.rs` and proc macros, so it runs in a sandbox (`sharp-semantic-merge-rust-runs-no-build-scripts`, owner decision of 14 November 2026: option (a), a sandbox). `MergeOptions::check` holds a `CheckRunner`. The default is `SandboxedCheck`, which starts the launcher named by `SHARP_CHECK_SANDBOX` in front of `cargo check`, passes the mounts as `SHARP_SANDBOX_WORKSPACE` (read-only) and `SHARP_SANDBOX_TARGET` (the one writable path), and kills it after `SHARP_CHECK_SANDBOX_TIMEOUT_SECS` (default 600). With no launcher it refuses with `SandboxUnavailable` and never runs on the host. `HostCheck` is the explicit opt-out for a tree you trust. Sharp links no Superfield crate (§2.2), so it cannot link `forge-sandbox` or fastenv. The launcher is a program. The repository ships one, `crates/sharp/scripts/sharp-check-sandbox`, a shell script over `fastenv-ns` (the one container launcher, owner ruling 23 October 2026). `SHARP_CHECK_SANDBOX=<path>/sharp-check-sandbox` names it. It runs the command with no network (a private network namespace holding loopback only), the scratch tree, `/usr`, `CARGO_HOME` and `RUSTUP_HOME` read-only, the target dir as the one writable mount, the invoking uid, a time limit that kills the job and every process it started, and an environment of a short allowlist. A tree with no `Cargo.lock` gets one empty file that the launcher makes and mounts writable, because cargo writes it. It needs the fastenv host grant and refuses with exit status 2 when `fastenv-ns` is absent. It never runs the command unsandboxed. `crates/sharp/tests/sandbox_launcher.rs` runs it for real (`grant_host_*` tests, `FASTENV_HOST_GRANT=1`, listed in `ci/not-run-in-ci.tsv`) with a defeat run that shows the marker on the host without it. The `land` gate and `sharp projection` run the detected gate command through the same seam (`sharp-land-gate-and-projection-run-in-sandbox`): the command goes to the `CheckRunner` as `CheckRequest::command`, with `SHARP_GATE=1`, the scratch tree read-only and the gate cache as the one writable mount. With no launcher they refuse with `SandboxUnavailable` and move no ref. `--trusted-tree` on `land` and `projection` selects `HostCheck`, the explicit opt-out for a tree you trust; `land_with`, `fission_with`, `compute_with`, `ensure_with` and `gate_with` take the runner. Trunk's pre-merge hooks still run on the host: they are trunk's code, not the candidate's. `crates/sharp/tests/land_gate_sandbox.rs` holds the fake-runner tests, the refusal, the marker fixture, the defeat run and one `grant_host_` test. Nothing is written under `workspace_root` any more. `sf-loop` receives the merged files in `MergeOutcome::merge_result` and no longer finds them on disk.
4. **The honesty rule in `projection`.** §6.2 item 8 is enforced by running the detected gate on the merged tree inside `sharp projection` whenever both sides changed something and the tree declares a gate. A failure with the branch passing alone becomes `gate` terms naming the paths; a pass is stored as `gated_at` so `land` skips the re-run. §7 placed the gate in `land` only, so a projection in a Cargo tree costs one `cargo check`.
5. **Symbol-rename propagation** in the projection ladder is token based through tree-sitter, applied by identifier token to the Rust files the other side touched, not rust-analyzer backed as §6 step 3 names. A rename mixed with other edits to the same identifier in one commit falls to the honesty gate rather than resolving clean.
6. **Fission's deferred chain** carries git conflict markers at conflicted paths in its trees, as §6.1 allows for a dilemma commit, and a changeset deferred for following a conflict carries an `inherited` term classification that §6.1 does not name. The terms in the conflict note are the agent's contract, not the tree.
7. **`undo` and episode refs.** Operations whose moves are all on `refs/sharp/episodes/*` are logged but never reversed, so a reversed run keeps its record (§4, append-only; §8.1, labelled data). Plain `undo` after `task finish` skips the episode append and reverses the ref move before it.
8. **Strict creation.** gix's `MustNotExist` accepts an existing ref that already holds the new value. `gitlib::update_ref_cas` reports a lost compare-and-swap when the returned edit shows the ref already existed, so two first-ever builds of one view or two fetches of one new tag cannot both log the same move.
9. **`clone`** makes a bare repository: there is no working copy to populate (§2.3).
10. **`write-changeset`** refuses a changeset that leaves the tree unchanged and an empty message is accepted.
11. **Direct `gix-pack` and `gix-zlib` pins** remain beside the `gix` umbrella, because the umbrella does not enable gix-pack's `generate` feature that the send-pack writer needs. `gix-actor`, `gix-hash` and `gix-object` pins are gone.

### 16.4 Spec text that proved wrong

1. §3 and the former item 1 here said gitoxide has no send-pack and `push` may exit 64. Sharp's send-pack over `gix-transport` is built and verified against `file://` and `git://` remotes; `push` never exits 64.
2. §7 "the gate command and the hooks are the only subprocesses Sharp ever starts" contradicts §2.2 "language servers are optional and detected at run time" and §6 step 3, which names rust-analyzer and the tsserver bridge. The language servers are subprocesses. §2.4's rule, no `git` and no shelling out around the gate, holds.
3. §14 said `commit.rs`, `projections.rs` and `refs.rs` "become" new things and `episode.rs` is "rewritten". New modules replaced them and the old ones were deleted or feature-gated (16.3 item 1).
4. §4 listed `refs/notes/sharp/symbols` and §12 promised symbol-level footprints. Neither exists; the consumers run at path level.
5. §6.1 "terms cancel by recomputation" is true, and it also cancels a resolution to the base content (16.2 item 9). The spec did not say so.
6. §8.1 "`undo --episode` reverses every operation that episode performed" cannot include the episode's own ref without erasing the record §4 calls append-only. Episode appends are excluded (16.3 item 7).
7. §10's verb table rendered its `task` and `mono` rows as extra columns, because the `|` separators were unescaped. Fixed in place.
8. §10 said exit 2 means "dilemma or refusal (the output says which)". A fission that lands nothing prints its landing object on stdout and the dilemma on stderr, both, which is what an agent needs; the sentence should say the stdout object is still printed.
9. §4's runtime state list lacked `task/lock` and `gate-target/`. Added.
10. §6.2 item 7's `[[resource]]` schema was right, and the first implementation read an older `[resources] name = [globs]` shape instead; both now parse.

### 16.5 Open decisions

1. Whether the appliance customer gets one consolidated repository by default or the projection of §11. Default: the projection, since the owner asked for a Scion-style view. The consolidated repository is the simpler answer where it is possible.
2. Whether a member of the monorepo projection may itself be a projection. Default: no, until a need appears.
3. How a partial cross-member landing is retried or reverted. Settled by [`workspace-backend.md`](./workspace-backend.md) §3.4: members land in dependency order, the episode records which landed, the agent retries the remainder with the same change id, and breaking changes follow expand and contract.
4. How the scratch directory of §7 is provisioned. Default: a temporary directory under `TMPDIR`. The appliance uses its per-project microVM from `docs/architecture.md`.
5. Which plan features are re-scoped. Features `sharp-docs-storage`, `sharp-tests-no-silent-skips`, `sharp-ci-gate` and `sharp-projection-dilemma` are specced against the Postgres crate. Each is re-scoped to this design before it runs. The re-scope needs the `replan` capability.
6. Which Sharp refs transport carries (16.2 item 7), and whether the honesty gate's cost inside `projection` (16.3 item 4) is acceptable on the monorepo.
7. The organisation workspace's own open decisions are in [`workspace-backend.md`](./workspace-backend.md) §9.

## 17. Decisions from the 2026-10-13 docs review

The docs review (`docs/code-reviews/20261013-review-docs-claude.md` §10) left twelve questions open. The owner decided them on 2026-10-14. This table points at the doc that records each. It is an index, and the owning doc is the record.

Two rules frame every answer. **The docs are the target and the code converges** on them. **Sharp is the simplest possible VCS**: git is its only store, and this document is the design of record.

| Review item | Question                                            | Decision                                                                                                       | Recorded at                                                                        |
| ----------- | --------------------------------------------------- | -------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------- |
| 1           | Substrate contract (018)                            | A bare git repository plus a rebuildable index. `postgres-storage-plugin.md` is retired.                       | `crates/sharp/docs/storage-substrate.md:52`                                        |
| 2           | `server-config.md` and `server-operations.md` (015) | Kept and rewritten as `[design target]` for the git-backed design, with no Postgres or TypeScript specifics.   | `crates/sharp/docs/server-config.md:3`, `crates/sharp/docs/server-operations.md:3` |
| 3           | Native object ids (042)                             | Git's ids, SHA-1 by default. Native SHA-256 ids and JSON commits are retired.                                  | `crates/sharp/docs/git-backed-design.md:93`                                        |
| 4           | CI evidence (071)                                   | Sharp joins `scripts/ci-gates.sh ci` through `cargo test -p sharp`. The GitHub mirror job is not the evidence. | `docs/engineering-strategy.md:245`                                                 |
| 5           | `v1-plan.md` and `engineering-plan.md`              | Live targets, re-stated against this design.                                                                   | `crates/sharp/docs/v1-plan.md:3`, `crates/sharp/docs/engineering-plan.md:3`        |
| 6           | Canonical episode model                             | The full provenance model, stored under `refs/sharp/episodes/<id>`.                                            | `crates/sharp/docs/episodes.md:3`                                                  |
| 7           | Pre-merge hooks                                     | Wired into the landing path, not dormant.                                                                      | `crates/sharp/docs/hooks.md:3`                                                     |
| 8           | TypeScript merge path                               | In v1 scope behind a gate.                                                                                     | `crates/sharp/docs/v1-plan.md:5`                                                   |
| 9           | FORCE RLS on `sharp.repos`                          | Moot. Sharp has no Postgres schema.                                                                            | `crates/sharp/docs/postgres-storage-plugin.md:148`                                 |
| 10          | Taxonomy A7                                         | Comment-only edits are whitespace-equivalent.                                                                  | `crates/sharp/docs/merge-conflict-taxonomy.md:338`                                 |
| 11          | Scenario `expected/` trees                          | The scenario lane implements `expected/` comparison.                                                           | `crates/sharp/docs/test-plan.md:83`                                                |
| 12          | Merge queues at agent scale                         | Sharp runs no queue and lands by compare-and-swap behind the gate.                                             | `crates/sharp/docs/whitepaper.md:571`                                              |

In one sentence: Sharp is one standalone binary that embeds git's formats through gitoxide so the `git` program can be uninstalled, gives agents a handful of verbs and no working copy, builds changesets as commits, merges as projections with memoized dilemma resolution, lands by compare-and-swap behind a gate, records every ref move for undo and every task as an episode under refs, delivers each whitepaper promise through one footprint note, and is proven by a corpus of merges that confound git.
