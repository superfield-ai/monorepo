# Sharp Engineering Plan

> **Live target, owner decision 2026-10-14.** This plan is a live target, not a historical record. It is re-stated against the git-backed design of [`git-backed-design.md`](./git-backed-design.md): one binary on git's formats, no Postgres, no server. The re-statement was done on 2026-10-20 (feature sharp-docs-retired-stack). Sections that described the retired TypeScript server on Postgres keep their numbers, so older references still land, and now say what replaced them. [`git-backed-design.md`](./git-backed-design.md) wins where the two disagree. The forgectl plan stays the only tracker of work (`docs/engineering-strategy.md` section 3). The table in §1.1 says only whether each part exists in the code.

Concrete plan for implementing Sharp v1. Pairs with the protocol specification in [`whitepaper.md`](./whitepaper.md), the high-level scope in [`v1-plan.md`](./v1-plan.md), and the differential test substrate in [`test-plan.md`](./test-plan.md). Forward-looking research is in [`research.md`](./research.md).

This document is the design-level breakdown of what to build, in what order, and how the pieces fit together. It is not a task list. Tasks live in the forgectl plan.

## 1. Goals

The Rust scenario corpus in `crates/sharp/tests/scenarios.rs` and the confounding-merge corpus in `crates/sharp/tests/confound/` define what "done" looks like for merges. To get there, this plan delivers:

- **Agent verbs with no working copy.** An agent reads objects by id, sends changed files as a changeset, and receives commit ids (design §2.3, §5). The verbs are listed in design §10.
- **Merge checks and execution.** The three-tier merge model from whitepaper.md, "The merge paths as built" — deterministic semantic merge using language server APIs (`ts.LanguageService.findRenameLocations()` for TypeScript, rust-analyzer `textDocument/rename` for Rust), intrinsic structural verification (`tsc --noEmit` for TypeScript, `cargo check --message-format=json` for Rust), automatic Tier 2 oracle resolution against in-development branches, and structured Tier 3 dilemma escalation. Additional project-specific checks are layered on through pre-merge **hooks** that users opt into.
- **Continuous speculative merge.** Per whitepaper.md, "Projections: continuous speculative merge", every `(branch, target)` pair has a projection ref. Branches never need to be rebased on the trunk; the projection absorbs the merge work, and landing is a compare-and-swap of the trunk ref behind the gate.
- **Git as the only store.** Objects, refs, notes and episodes live in one git repository through gitoxide. Sharp never runs the `git` program (design §2.4).
- **Episode history.** Queries such as "all episodes that touched file X" answered from the episode refs through a rebuildable index (design §9).
- **Git compatibility by construction.** A Sharp repository is a git repository. Any stock git client reads it. `clone`, `fetch` and `push` move objects between hosts.
- **Agent episode library.** A Rust library agent harnesses use to bracket runs, append artifacts, link siblings, finalize promotions, redact, and read replay inputs.

This plan does **not** cover anything in [`research.md`](./research.md): cross-language semantic merge, control-flow graph analysis, AST stability across Tree-sitter grammar bumps, episode retention policy, the Tier 3 dilemma format DSL beyond a minimum viable shape, or the replay-as-evaluation methodology.

### 1.1 Implementation status

Each part is **implemented**, with its module, or **specified**, meaning this plan or the design states it and no code does it yet. Paths are relative to `crates/sharp/`. [`v1-plan.md`](./v1-plan.md) §2 holds the same table per v1 deliverable.

| Section | Part                                                   | Status                                                        | Where                                                                                   |
| ------- | ------------------------------------------------------ | ------------------------------------------------------------- | --------------------------------------------------------------------------------------- |
| §3      | Git object store, refs by compare-and-swap, changesets | Implemented                                                   | `src/gitlib.rs`, `src/changeset.rs`                                                     |
| §3.5    | Episode refs                                           | Implemented                                                   | `src/episode.rs`, `src/task.rs`                                                         |
| §4      | HTTP API                                               | Retired 2026-10-14; Sharp serves nothing                      | none                                                                                    |
| §5      | Agent verbs, `clone`, `fetch`, `push`                  | Implemented                                                   | `src/cli.rs`, `src/readverbs.rs`, `src/transport.rs`                                    |
| §6.1    | Language server backends                               | Implemented                                                   | `src/rust_analyzer_client.rs`, `src/tsserver_bridge_client.rs`, `ts-bridge/`            |
| §6.2    | Call graph analysis                                    | Specified                                                     | none                                                                                    |
| §6.3    | Symbol notes `refs/notes/sharp/symbols`                | Specified; never written                                      | none                                                                                    |
| §7.1    | Tier 1 merge                                           | Implemented                                                   | `src/tier1.rs`, `src/semantic_merge.rs`, `src/semantic_merge_ts.rs`, `src/textmerge.rs` |
| §7.2    | Intrinsic verification and the landing gate            | Implemented                                                   | `src/cargo_check.rs`, `src/land.rs`                                                     |
| §7a     | Pre-merge hooks in landing                             | Implemented; the other hook events are specified              | `src/hooks.rs`, `src/land.rs`                                                           |
| §7.3    | Tier 2 oracle                                          | Implemented as a scaffold; only `tier1::tier1_merge` calls it | `src/oracle.rs`                                                                         |
| §7.4    | Tier 3 dilemma                                         | Implemented as projection terms                               | `src/projection_git.rs`, `src/dilemma.rs`                                               |
| §7.6    | Projections                                            | Implemented                                                   | `src/projection_git.rs`                                                                 |
| §8      | Git interop                                            | Implemented by construction; import and export retired        | `src/gitlib.rs`, `src/transport.rs`                                                     |
| §9      | Episode library                                        | Implemented; a `replay()` driver is specified                 | `src/episode.rs`                                                                        |
| §10     | Episode index and analytics queries                    | Specified                                                     | none                                                                                    |
| §11     | Operator commands                                      | Implemented                                                   | `src/cli.rs`, `crates/sf-cli/src/agent.rs` (deleted 2 November 2026)                    |
| §13     | Metrics                                                | Specified                                                     | none                                                                                    |
| §14.1   | Rust scenario corpus                                   | Implemented                                                   | `tests/scenarios.rs`                                                                    |
| §14.3   | Performance benchmarks                                 | Specified                                                     | none                                                                                    |
| §14.4   | 10-repo round-trip suite                               | Retired with import and export                                | none                                                                                    |

## 2. Build Order at a Glance

```
+--------------------------------------+
| Git store through gitoxide (§3)      |
| objects, refs by CAS, changesets     |
+------------------+-------------------+
                   |
     +-------------+--------------+
     |                            |
     v                            v
+----+------------------+  +------+------------------+
| Agent verbs (§5)      |  | Episode refs (§3.5, §9) |
| read, write-changeset |  | task verbs, library     |
| clone, fetch, push    |  +------+------------------+
+----+------------------+         |
     |                            |
     v                            |
+----+------------------+         |
| Semantic layer (§6)   |         |
| LS + tree-sitter      |         |
+----+------------------+         |
     |                            |
     v                            |
+----+-----------------------+    |
| Merge engine (§7)          |    |
| Tier 1 / gate / hooks /    |    |
| Tier 2 oracle / dilemma    |    |
| projections and landing    |    |
+----+-----------------------+    |
     |                            |
     v                            v
+----+----------------------------+---+
| Episode index and analytics (§10)   |
+-------------------------------------+
```

The git store is the single hard dependency; everything else hangs off it. The episode refs are independent of the merge engine. The episode index reads the episode refs and the footprint notes, and it is a cache.

## 3. Storage Layer (Git Repository)

### 3.1 Layout, no migrations

The store is one git repository, bare or not. Sharp's layout inside it is in design §4: branches and tags, the notes under `refs/notes/sharp/*`, the operation log `refs/sharp/ops`, projections under `refs/sharp/projections/<target>/<branch>`, and episodes under `refs/sharp/episodes/<id>`. Runtime state lives under `<git-dir>/sharp/`. There is no schema and no migration. The retired Postgres relations of [`postgres-storage-plugin.md`](./postgres-storage-plugin.md), including `commit_paths`, have git equivalents: the footprint note on each changeset records the paths it wrote.

### 3.2 Objects

Object ids are Git's, SHA-1 by default (design §3). gitoxide hashes with `sha1dc`, so a collision attempt is detected on intake. Only `src/gitlib.rs` talks to gitoxide. Every other module goes through it.

### 3.3 Refs (Atomic CAS)

Every ref move is a compare-and-swap inside one gitoxide ref transaction: the update names the value it expects, and a mismatch fails the whole transaction. A lost race retries, then exits 3. Creating a ref expects the ref to be absent. Implemented in `src/gitlib.rs`, exercised by `tests/ref_cas.rs`.

### 3.4 Commit Creation

`write-changeset` builds a commit from a parent and a set of files with no working copy (`src/changeset.rs`, design §5). It refuses unsafe paths before writing any object, writes the footprint note, and moves `--branch` by compare-and-swap. It cannot create a root commit (design §16.2, item 8).

### 3.5 Episode Refs

An episode is an append-only tree on `refs/sharp/episodes/<id>`: `meta.json`, `events/NNNN.json`, `links.json`, and `artifacts/<blob-id>` for blob-backed content (design §9, [`episodes.md`](./episodes.md)). Each append is one commit. Redaction is a new commit.

### 3.6 Storage Risks

- **Episode growth under fan-out.** Blob-backed artifacts are git blobs, so identical payloads dedupe across episodes. A harness that produces a unique patch per attempt still grows the object database linearly. Retention is research-track.
- **Many refs.** Every episode and every projection is a ref. Packed refs keep this cheap. Scale posture is in design §15 and [`scale-limits.md`](./scale-limits.md).
- **Ref contention.** Concurrent landings on one trunk race; one wins and the rest retry or exit 3. v1 needs no queue (whitepaper Positioning).

## 4. Server HTTP API

Retired by the owner decision of 2026-10-14. Sharp runs no server, so there is no HTTP surface, auth model, router or HTTP error model (design §8). The former subsections map as follows:

- **4.1 Surface.** Each endpoint is a `sharp` verb (§11), or a git transport operation.
- **4.2 Auth model.** Access control is the git host's. Episode read scopes are specified in [`v1-plan.md`](./v1-plan.md) §8.3.
- **4.3 HTTP runtime.** None.
- **4.4 Error model.** Each verb prints `{"error":{"kind":"...","message":"..."},"exit":N}` on stderr with a fixed exit code (design §10).

## 5. Agent Verbs and Transport

### 5.1 No Working Tree for Agents

An agent never checks out (design §2.3). The only tree on disk is the gate's scratch directory, deleted after each landing. `.sharp/` in the repository tree holds policy only ([`server-config.md`](./server-config.md) §2).

### 5.2 Reading and Writing

`read`, `tree`, `show`, `log`, `diff` and `blame` read by ref, path or id. `write-changeset` writes. Reads are recorded in the open task (design §5, §9). Implemented in `src/readverbs.rs`, `src/show.rs`, `src/logverb.rs`, `src/diffverb.rs`, `src/blameverb.rs` and `src/changeset.rs`.

### 5.3 Branches, Fetch and Push

Branches move only by `write-changeset --branch`, `resolve`, `land` and `undo`, always by compare-and-swap. `push` refuses anything that is not a fast-forward of the remote ref. There is no force push (README, "Refused operations").

### 5.4 Network Negotiation

`clone`, `fetch` and `push` speak git's own transport through gitoxide, plus Sharp's send-pack (`src/transport.rs`). `file://` and `git://` remotes are verified (design §16.1).

### 5.5 Conflict Output

A merge Sharp cannot resolve is a dilemma: the projection's JSON lists its terms and the verb exits 2. Sharp writes no conflict markers into any working tree, because there is none.

## 6. Semantic Layer: Language Servers, Not DIY Parsing

The primary path for semantic analysis in Sharp is the language's own production toolchain. When a language already has a production-grade language server, Sharp calls it — it does not reimplement symbol extraction, reference resolution, or rename tracking itself. Tree-sitter is retained as a lightweight parse check and as a fallback for languages that do not yet have a mature LSP.

### 6.1 Language Server Backends

**TypeScript** — `ts.LanguageService` (TypeScript Compiler API), hosted by the `ts-bridge/tsserver-bridge.ts` subprocess and driven over JSON-RPC by `src/tsserver_bridge_client.rs`. The bridge builds a `LanguageServiceHost` over one standalone file per request, not over the candidate tree. §6.4 is the contract.

**Rust** — `rust-analyzer` LSP subprocess, driven by `src/rust_analyzer_client.rs`. Sharp initializes an LSP session against the candidate project root and issues `textDocument/references`. §6.5 is the contract. See `research.md` §9 for the known gaps (initialization latency, indexing time, clean shutdown).

**Other languages** — Tree-sitter as a fallback approximation. Files outside the TypeScript/Rust set are still tracked as blobs; their merges fall back to the three-way text merge of `src/textmerge.rs`, or are reported as dilemma terms.

### 6.2 Call Graph Analysis

Specified, not implemented. Call hierarchy analysis would give Sharp a cross-file understanding of a change's blast radius before the merge engine attempts resolution:

- **TypeScript**: `languageService.getCallHierarchyItems()` / `callHierarchy/incomingCalls` — enumerates every call site of a function transitively.
- **Rust**: rust-analyzer `callHierarchy` — equivalent LSP call hierarchy capability.
- **Use case**: before Tier 1 attempts rename propagation, Sharp queries the call graph to enumerate all files that reference the renamed symbol. This scopes the edit set precisely and allows the merge engine to fail fast if a referenced file is not in the candidate tree.

### 6.3 Storage and Cache Lifecycle

Semantic facts are computed per merge and not stored. The design keeps symbol-level footprints in `refs/notes/sharp/symbols` (design §12). That note is specified and never written today, so footprints are path level. Any cache of language-server output is rebuildable and keyed by the toolchain version that produced it.

### 6.4 The TypeScript merge path (tsserver-bridge)

This is the contract of `semantic_merge_ts` (`src/semantic_merge_ts.rs`), its client `src/tsserver_bridge_client.rs`, and the bridge script `ts-bridge/tsserver-bridge.ts`.

**Status.** No production code calls `semantic_merge_ts`. Neither `tier1_merge` nor the CLI path (`projection`, `land`) reaches it, and there is no TypeScript scenario corpus. Its proofs are its unit tests: a rename round trip through the bridge and a vetoing `pre-merge` hook.

**What it does.** For each `.ts` or `.tsx` file that `ours` changed, the bridge's `analyze` reports the renamed top-level exports. The union of those renames goes through `apply` into every TypeScript file of `theirs`. Every file then goes through `three_way_merge`, which writes `<<<<<<<` markers on a real conflict. When `TsMergeOptions::workspace_root` is set, the merged tree is written to a scratch directory and the project's `pre-merge` hooks run on it. A veto is `SharpError::HookVeto`.

**No compile gate.** Nothing type-checks the merged tree. A project that wants `tsc --noEmit` installs it as a `pre-merge` hook ([`hooks-guide.md`](./hooks-guide.md) §5). The CLI path's gate detects `tsconfig.json` and runs `tsc --noEmit` (§7 of [`git-backed-design.md`](./git-backed-design.md)), but that gate is not on this path.

**Runtime.** `TsserverBridgeClientOptions::runtime`, or the first of `bun` and `node` on `PATH`. When the runtime is `bun`, the client passes `--no-install`, so a missing package fails instead of downloading. A `node` runtime must run `.ts` files directly. No runtime on `PATH` is `TsserverBridgeProcess`.

**Script discovery.** `TsserverBridgeClientOptions::bridge_script`, or `ts-bridge/tsserver-bridge.ts` under the crate's source directory as compiled in, or a `tsserver-bridge` executable on `PATH`. None found is `TsserverBridgeProcess`.

**Install.** The bridge imports `typescript` at the version `ts-bridge/bun.lock` pins. It must resolve from a `node_modules` directory beside the bridge script, or from `NODE_PATH`. The README's "Developing" section installs it for a checkout. The CI image installs it under `/opt/sharp-ts-bridge` and sets `NODE_PATH` (`ci/Dockerfile`).

**Protocol.** Newline-delimited JSON-RPC 2.0 on the bridge's stdin and stdout. The bridge logs to stderr, which the client passes through.

| Method     | Params                                            | Result                                                 |
| ---------- | ------------------------------------------------- | ------------------------------------------------------ |
| `analyze`  | `base_content`, `new_content`                     | `renames`: a list of `old_name`, `new_name` and `kind` |
| `apply`    | `content`, `renames` of `old_name` and `new_name` | `content` rewritten, and `changed`                     |
| `shutdown` | none                                              | an empty success, then the bridge exits                |

The bridge treats each string as one standalone file. It takes no file path, so it sees no imports, no project and no `tsconfig.json`. `analyze` parses the two strings in memory. `apply` writes the string to a `file.ts` in a fresh temporary directory and asks `findRenameLocations` for each rename, so identifier nodes change and string literals and comments keep the old name. Where the LanguageService cannot rename at a position, `apply` falls back to a whole-word replace, which does touch strings and comments. A JSON-RPC error reply, or a reply that is not valid JSON-RPC, is `SharpError::Protocol`.

**Timeout.** Each request waits `TsserverBridgeClientOptions::timeout_ms`, 30 000 ms by default. A late reply is `SharpError::Timeout` naming the method. A bridge that exits early is `TsserverBridgeProcess`.

### 6.5 The rust-analyzer client

This is the contract of `src/rust_analyzer_client.rs`, which `semantic_merge_rust` uses.

**Discovery.** `RustAnalyzerClientOptions` names the binary, or the client takes `rust-analyzer` from `PATH`, then from a rustup toolchain directory on disk. It does not run `rustup`. None found is `SharpError::RustAnalyzerProcess`.

**Protocol.** LSP over stdio, framed by `Content-Length` headers. The client sends `initialize`, then `initialized`, and waits for an `experimental/serverStatus` notification with `quiescent: true`, so references are not asked for before indexing ends. It opens, changes and closes files with `textDocument/didOpen`, `didChange` and `didClose`. Rename enumeration is `textDocument/references` (`get_rename_locations`). It sends no `textDocument/rename`, no call hierarchy and no diagnostics requests. `stop` sends `shutdown` and `exit`.

**Timeout.** `RustAnalyzerClientOptions::timeout_ms`, 60 000 ms by default, bounds the wait for quiescence and each request. A late reply is `SharpError::Timeout`.

## 7. Merge Engine

> **As built.** This section is the engine's specification. v1 has four merge paths, not one pipeline, and whitepaper.md, "The merge paths as built", names what each refuses. `tier1_merge` (`src/tier1.rs`) runs no `cargo check` and only tests call it. `semantic_merge_rust` (`src/semantic_merge.rs`) gates on `cargo check` and runs no hooks. `semantic_merge_ts` (`src/semantic_merge_ts.rs`) has no compile gate. The CLI path (`src/projection_git.rs`, `src/land.rs`) gates through `land`. The Tier-2 oracle of §7.3 is a scoring function that never fires: its branches are caller-supplied, nothing enumerates `refs/heads/`, and Tier 1 emits one candidate (`src/oracle.rs`). The tree-sitter AST merge, the candidate set and the dropping of failed candidates in §7.1 and §7.2 are not built.

### 7.1 Tier 1 — Deterministic Semantic Merge

Inputs: three trees (base, branch_a, branch_b). For each path:

1. **Both branches identical to base** → take base.
2. **One branch identical to base, the other modified** → take the modified.
3. **Both branches modified, but to identical content** → take either.
4. **Both branches modified, content differs** → semantic merge:
   - Both files are in supported languages → AST-level merge (see below).
   - Otherwise → three-way text merge at line and Rust-token level (`src/textmerge.rs`), and a dilemma term where that fails.

The AST-level merge:

- Match nodes between base, A, B by structural identity (kind + scoped name) plus a stable-id heuristic for anonymous nodes.
- For each matched node:
  - If A and B both modified and the modifications are non-overlapping (different child subtrees) → take both.
  - If A and B both modified and overlap → either pick the one consistent with the other's renames, or surface as a conflict candidate.
- Rename propagation calls `findRenameLocations()` (TypeScript via `ts.LanguageService`) or `textDocument/rename` (Rust via rust-analyzer LSP) to get the complete set of edit locations for any detected rename. This is the same API editors use for F2-rename; Sharp gets a correct-by-construction reference list rather than approximating it via pattern matching. References to the old name in B-side files are rewritten to the new name during merge — this is the move that converts the canonical `clean_wrong` cross-file-rename scenario into `clean_ok`.
- File-level renames (path move + content edit) are reconstructed by matching tree entries by content-hash and moderate-similarity body comparison.

The output of Tier 1 is a _set_ of candidate merge trees (typically one, sometimes more when rename detection has multiple plausible interpretations).

### 7.2 Intrinsic Verification

Every Tier 1 candidate must pass Sharp's **intrinsic structural verification** before being emitted as a candidate merge tree. Structural verification uses the language's own diagnostic APIs:

- Every modified file parses cleanly (Tree-sitter parse-level check).
- TypeScript candidates: `tsc --noEmit` runs against the merged tree as the landing gate. Any error drops the candidate.
- Rust candidates: `cargo check --message-format=json` runs against the merged candidate tree. Any `error`-level message drops the candidate.
- Symbol references resolve against the merged symbol table (as reported by the language server).
- Cross-file rename propagation, when performed, leaves no dangling references to the renamed-away identifier.

A candidate that fails any intrinsic check is dropped. If only one candidate exists and it fails, Sharp escalates directly to Tier 3 with the failures attached.

This is distinct from the hooks system: intrinsic verification is always on and uses the LS diagnostic APIs Sharp already invokes for rename. Hooks (§7a) layer on additional project-specific or operator-chosen checks beyond what the language server reports.

Future work: control-flow graph analysis (research.md §2) catches a further class of merge breakages and would slot into the intrinsic verification layer; v1 stops at Tree-sitter parse + symbol resolution.

### 7a. Hooks (Decoupled Toolchain Integration)

The engine's design keeps toolchains out of the merge decision. As built, `semantic_merge_rust` starts rust-analyzer and gates on `cargo check`, `semantic_merge_ts` starts the tsserver bridge, and `land` runs a detected gate command. Anything else that involves a language toolchain, project layout, or operator policy is layered on through **hooks**, modeled on Git's hooks: per-repository executable scripts triggered at lifecycle events. [`hooks.md`](./hooks.md) is the reference.

**Why hooks instead of a built-in compiler step.** Coupling the merge engine to `tsc`/`cargo` would make Sharp's contract dependent on toolchain versions, install layouts, monorepo conventions, and per-project tsconfig/cargo settings — none of which Sharp can reasonably own. Hooks delegate that variance to the user, while keeping Sharp's intrinsic contract portable.

**Events.** Only `pre-merge` is implemented. The others are specified.

| Event         | When it fires                                                  | Veto? | Status      |
| ------------- | -------------------------------------------------------------- | ----- | ----------- |
| `pre-commit`  | Before `write-changeset` writes a commit                       | Yes   | Specified   |
| `post-commit` | After a changeset has been written and its ref advanced        | No    | Specified   |
| `pre-merge`   | In the gate directory of `land`, after the gate command passes | Yes   | Implemented |
| `post-merge`  | After a successful landing                                     | No    | Specified   |
| `pre-push`    | Before `push` sends objects                                    | Yes   | Specified   |

**Layout.** Hooks live in `.sharp/hooks/<event>/` in the repository tree; multiple hooks per event are allowed and run in lexical order. No stock example hooks ship. A user writes their own, as [`hooks-guide.md`](./hooks-guide.md) shows.

**Execution model.**

- Each hook receives context as JSON on stdin: the event, the candidate tree id, the trunk, and the candidate directory on disk.
- A non-zero exit code is a veto. Stdout and stderr are captured and surfaced in the landing report.
- The wall-clock timeout is the gate's: `[gate] timeout_seconds` in `.sharp/policy.toml`, default 600 seconds, passed as `HookExecOptions::timeout_ms`. A timed-out hook's process group is killed.
- Hooks run with `SHARP_HOOK=1` set.

**Pre-merge integration.** `land` materializes the candidate tree into a scratch directory, runs the gate, then every installed `pre-merge` hook in lexical order. Any veto refuses the landing (`src/land.rs`).

### 7.3 Tier 2 — Automatic Downstream Oracle

When more than one candidate survives the gate, Sharp consults the repo's **other in-development branches** as ground truth. Specifically:

- Enumerate refs under `refs/heads/` reachable from the same parent commit as the merge.
- Exclude the two branches being merged.
- For each candidate, compute a 3-way merge of `(parent, candidate, oracle_branch_tip)` for each oracle branch.
- The candidate that introduces the fewest new conflicts (across all oracle branches) wins. Ties → fall through to Tier 3.

This is the implementation of the test plan's `branch_c/` mechanism. No fixture-author tuning, no scoring weights — just "which candidate composes most cleanly with how the codebase is actually evolving."

### 7.4 Tier 3 — Structured Dilemma

A projection that cannot merge cleanly reports `"status": "dilemma"` and exits 2. Its JSON lists **terms**: one per conflicted path, with the path, the classification (`both-modified`, `add-add`, `modify-delete`, and the rename classes), and a term id that is the SHA-256 of the base, ours and theirs blob ids (`src/projection_git.rs`, design §6.1). `sharp dilemma <branch>` materialises each term's three sides. `sharp resolve <term> <file>` writes a resolution changeset and memoizes it, so another branch meeting the same three blobs reuses it.

The candidate-list shape of whitepaper.md, "The merge paths as built" — several verified candidate trees with oracle scores — is specified. The format will evolve once real dilemmas appear in the corpus (research.md §7).

### 7.5 Merging and Landing Verbs

The single `sharp merge` command of the retired client is replaced by three verbs (design §6, §7, §10):

```
sharp projection <branch> --target <trunk>   # clean (exit 0) or dilemma (exit 2)
sharp resolve <term> <file>                  # a resolution changeset on the branch
sharp land <branch> [--dry-run|--fission|--no-push]
```

`land` gates the projection in a scratch directory, runs the pre-merge hooks, and moves the trunk by compare-and-swap. `undo` takes a landing back as a logged forward operation.

### 7.6 Continuous Speculative Merge

Implements the "no rebase ever" feature from whitepaper.md, "Projections: continuous speculative merge" (`src/projection_git.rs`).

#### Storage

A projection is a commit on `refs/sharp/projections/<target>/<branch>`, with `/` in either name encoded as `%2F`. Its parent is the branch tip; its message names the target tip and the merge base ([`projections.md`](./projections.md)). The status and dilemma terms live in `refs/notes/sharp/conflict` and resolutions in `refs/notes/sharp/resolutions`.

#### Compute path

`sharp projection <branch> --target <trunk>`:

1. Find the merge base of the two tips.
2. Merge with gitoxide's tree merge, which runs rename detection on both sides.
3. Run each conflicted path through the Tier 1 steps of `tier1.rs`, then apply memoized resolutions.
4. Write the projection commit, move the projection ref by compare-and-swap, and write the conflict note.
5. Exit 0 on `clean`, 2 on `dilemma`.

Recompute is lazy and is not single-flighted. Eight processes racing on one projection ref still write one commit and one log entry (design §16.1). `land`, `undo` and `push` delete projections that depend on a ref they move. `write-changeset --branch` does not yet (design §16.2, item 10).

#### API

The verbs are the API: `projection`, `dilemma`, `resolve`, `land`. There is no HTTP route.

#### Why this is not just an auto-merge loop

A naive "auto-merge main into feature" loop produces merge commits on the feature branch every time main advances, polluting history and forcing force-pushes anyway. The projection is a **separate ref** with its own commit; the feature's tip is always exactly what its author/agent committed. Merge churn lives on the projection ref, never on the feature.

#### Failure modes

- **Gate or hook failure.** The landing is refused with the gate's or hook's output; the projection itself is unchanged.
- **Branch advances mid-projection.** The compare-and-swap on the projection ref fails, and the next read recomputes against the new tip.
- **Recompute storm when many branches share a target and the target advances.** Recomputation is lazy (on read); only actively-read branches pay the cost.

## 8. Git Interoperability

A Sharp repository is a git repository, so interoperability holds by construction. The bounded `sharp git import` and `sharp git export` operations of the retired design are gone with the Postgres store (design §14). No translation step exists to get wrong.

### 8.1 Import

Any git repository is already a Sharp repository. `sharp clone <url> <dir>` fetches one through gitoxide. Submodules are refused (README, "Refused operations"). LFS pointer files are ordinary blobs.

### 8.2 Export

Any git client clones a Sharp repository directly. `sharp push <remote> <branch>` sends a fast-forward. There is no linear-only restriction, because Sharp's merge commits are ordinary git merge commits.

### 8.3 Playback Guarantee

The user-facing contract: **a stock `git` client reads every commit Sharp wrote, byte for byte**. Operationally:

- `git fsck --strict` is clean after every verb (design §16.1).
- Commit ids are Git's, because gitoxide wrote Git-canonical bytes.
- Signed-commit signatures in imported history are untouched, because Sharp never rewrites a commit.

### 8.4 Object Byte-Canonicalization

gitoxide serializes blobs, trees, commits and tags, including tree-entry sort order and mode strings. Sharp writes no object bytes of its own. `src/gitlib.rs` unit tests such as `blob_tree_commit_roundtrip` check the round trip.

## 9. Agent Episode Library

### 9.1 Library Boundary

The library is the Rust module `src/episode.rs`. `src/task.rs` and the `sharp task` verbs use it, and so does `superfield episode` (`crates/sf-cli/src/agent.rs` (deleted 2 November 2026)). [`agent-harness-integration.md`](./agent-harness-integration.md) and [`episodes.md`](./episodes.md) document the API:

```rust
use sharp::episode::{self, ArtifactKind, EpisodeStatus, Provenance};

let (id, _) = episode::open(&repo, &provenance)?;
episode::add_artifact_inline(&repo, &id, ArtifactKind::Prompt, prompt_json)?;
episode::add_artifact(&repo, &id, ArtifactKind::IntermediatePatch, &patch_bytes)?;
episode::finish(&repo, &id, EpisodeStatus::Completed, Some(commit), Map::new())?;
```

Design notes:

- The caller chooses inline JSON or a blob-backed artifact. A blob-backed artifact is stored once under `artifacts/<blob-id>`.
- Each call is one commit on the episode ref, serialised by compare-and-swap.
- `open` takes the provenance; the parent commit is optional.

### 9.2 Replay Primitive

`episode::replay_inputs` returns an episode's `prompt` and `context` artifacts in order, leaving out redacted ones. With `open`, the artifact calls and `link(new, old, ReplayOf)`, a harness replays an episode in four calls ([`agent-harness-integration.md`](./agent-harness-integration.md) §5). A `replay()` driver that runs the harness itself is specified and not built. The replay-as-evaluation methodology is research-track (research.md §6).

### 9.3 Failed-Sibling Linking

`episode::link` writes a `sibling`, `retry_of`, `superseded_by` or `replay_of` link into `links.json`. Fan-out harnesses link peers; the chosen episode's losers get `superseded_by`.

### 9.4 Redaction

`episode::redact` (and `sharp task redact <id> <seq> --reason ...`) replaces an event at the tip with a redaction record naming who and why, and removes a blob-backed artifact from the tip unless another event still names it. Earlier commits on the episode ref still reach the original content. The ref's history is the audit trail.

## 10. Episode Index and Analytics

### 10.1 Queries

The three queries v1 must answer (v1-plan §6):

- **"all episodes that touched file X"** — episodes whose promoted commit's footprint note names the path.
- **"all failed siblings of commit Y"** — from the episode that produced commit Y (`episode::promoted_episode`), walk its `sibling` links and keep the peers whose status is `failed` or `abandoned`.
- **"all episodes using model Z, with success rate by harness version"** — group episodes by `model` and `harness`, counting completed-with-promoted-commit runs as wins.

They need the in-memory episode index of design §9, a rebuildable cache over `refs/sharp/episodes/*`. It is specified and not built (design §16.2, item 12).

### 10.2 SQL Passthrough

Retired with the Postgres store. There is no `sharp query`.

### 10.3 Materialized Views

Retired. The index of §10.1 is the only derived structure.

## 11. Operator CLI

The operator surface is the `sharp` binary and one `superfield` command ([`server-operations.md`](./server-operations.md) §2):

- `sharp task start|touch|finish|drift|redact` — record and audit an agent task as an episode.
- `sharp log refs/sharp/ops` and `sharp undo` — read and reverse the operation log.
- `sharp land`, `sharp projection`, `sharp dilemma`, `sharp resolve` — merge and land.
- `superfield episode start|touch|finish|drift|list` — the same episode refs from the `superfield` binary.

`sharp episode list|show`, a replay command, and any token or repository-admin command are not built. `superfield repo init|list` is deleted.

## 12. Configuration, Build, and Deployment

### 12.1 Build

`cargo build -p sharp --bin sharp`, or `cargo install --path crates/sharp`. One binary with no runtime dependency.

### 12.2 Configuration

The policy files under `.sharp/` and a few environment variables, listed in [`server-config.md`](./server-config.md). There is no config file per user.

### 12.3 Container Image

None ships. The binary needs only the toolchains the gate runs.

### 12.4 Local Dev

`cargo test -p sharp` runs every test. The TypeScript bridge needs its pinned dependencies installed once (`crates/sharp/README.md`, "Developing").

### 12.5 Migrations

None. The store is a git repository.

## 13. Observability and Operations

Each verb prints one JSON object and a fixed exit code; that is the whole signal today. Sharp emits no metrics and has no health endpoint. [`server-operations.md`](./server-operations.md) §6 lists what an operator watches instead. A metrics surface is specified and not built.

## 14. Test Strategy Beyond the Corpus

### 14.1 The Sharp Lane

The Rust scenario corpus runs in `tests/scenarios.rs` against `tier1::tier1_merge`. It is in the gate of record through `cargo test -p sharp` (`docs/engineering-strategy.md`, "What CI evidence covers"). The confounding-merge corpus runs the `sharp` binary through `tests/confound/run.sh` by hand. No gate runs it. A TypeScript corpus is specified.

### 14.2 Unit and Integration Tests

`cargo test -p sharp` covers the module unit tests and the integration tests in `tests/`: `ref_cas.rs` (compare-and-swap races), `projection_lifecycle.rs` and `projection_id.rs` (projections), `episode_model.rs` (episode invariants and replay inputs), `merge_refusal_clean.rs`, `integration.rs`, and `no_database.rs`, which keeps Sharp free of any database dependency.

### 14.3 Performance Benchmarks

Specified, not built. Per v1-plan §3 thresholds, three suites are planned:

- `changeset-throughput` — 10k changesets, p50/p99 latency.
- `projection-throughput` — 10k-file tree, projection time.
- `episode-ingest` — 10k episodes with mixed inline and blob artifacts; sustained throughput.

A failing bench is **not** a CI-blocker in v1; it is a release-note item flagged for follow-up.

### 14.4 The 10-Repo Round-Trip Suite

Retired. `sharp git import` and `sharp git export` were removed with the Postgres store (`git-backed-design.md` §14), and so were their tests. Sharp now writes objects through `gix` into a git object database. `gitlib.rs` unit tests such as `blob_tree_commit_roundtrip` check those reads and writes, and the gate of record runs them (`docs/engineering-strategy.md`, "What CI evidence covers").

## 15. Phased Delivery (Refined Against v1-plan §4)

The forgectl plan orders the work. These phases name dependencies, not dates.

### Phase 1 — Store and Verbs

- Git store through gitoxide, refs by compare-and-swap, changesets, read verbs, transport. Implemented.
- **Done =** every verb runs with `git` absent and `git fsck --strict` is clean afterwards.

### Phase 2 — Episodes and Operator Surface

- Episode refs, the `task` verbs, `superfield episode`, redaction. Implemented.
- The episode index and the §10.1 queries. Specified.
- **Done =** a reference agent harness opens, appends to, finishes and reads back episodes through the library, and the §10.1 queries return correct results.

### Phase 3 — Semantic Merge and Landing

- Tier 1 for Rust and TypeScript, the gate, pre-merge hooks, Tier 2 oracle scaffold, dilemmas and memoized resolutions, landing and undo. Implemented as §1.1 lists.
- A TypeScript scenario corpus. Specified.
- **Done =** the Rust and TypeScript corpora reach their target outcomes. The `dilemma` scenarios report `dilemma`; everything else reports `clean_ok`.

## 16. Risks and Mitigations

| Risk                                                                    | Mitigation                                                                                                                             |
| ----------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- |
| Language server rename detection mis-fires and Sharp emits wrong merges | The gate (`cargo check`, `tsc --noEmit`) refuses anything that fails to type-check; the corpora catch semantic regressions per fixture |
| The git store misses the §3 thresholds of v1-plan                       | v1-plan §6 allows a change of storage layout with a documented migration path                                                          |
| Many refs from episodes and projections                                 | Packed refs; projections are deleted when the refs they depend on move                                                                 |
| Tier 2 oracle is too aggressive, picks wrong candidate                  | Rare in practice (most cases land at Tier 1); when it happens, gate failure on the "wrong" candidate drops it                          |
| Episode storage growth under high fan-out                               | Blob dedup of artifact payloads; retention policy is research-track                                                                    |
| Sharp's refs do not travel to remotes                                   | Back up the git directory ([`server-operations.md`](./server-operations.md) §4); which refs a remote carries is an open owner decision |
| No access control of Sharp's own                                        | The git host's access control applies; episode read scopes are specified in v1-plan §8.3                                               |

## 17. Out of Scope

Pointers, not duplications:

- **Cross-language semantic merge** — research.md §1.
- **Control-flow graph analysis** — research.md §2.
- **AST stability across grammar bumps** — research.md §3.
- **Multi-language symbol normalization** — research.md §4.
- **Episode retention policy** — research.md §5.
- **Replay-as-evaluation methodology** — research.md §6.
- **Tier 3 dilemma format DSL beyond the §7.4 minimum** — research.md §7.
- **Closed-loop learning, multi-tenant crypto isolation, OSS conflict mining** — research.md §10.

Anything in the v1-plan §5 "Out of Scope" list (Git server / wire protocol, bidirectional sync, submodule recursion, LFS object fetch, large-file policies, customer-held-key encryption, eval-loop tooling) is also out of scope here by reference.

## 18. Definition of Done for v1

A reasonable observer can verify v1 is shipped by checking the list below. Items 1 and 6 hold today, and item 2 holds when run by hand. The rest are specified.

1. `cargo test -p sharp` passes in the gate of record, with no scenario `#[ignore]`d (`docs/engineering-strategy.md`, "What CI evidence covers").
2. The confounding-merge corpus reports 0 git mismatches and 0 sharp mismatches (`crates/sharp/tests/confound/run.sh`), and a gate runs it.
3. The TypeScript scenario corpus converts all of git's `conflict` and `clean_wrong` cells to `clean_ok`, except the deliberate `dilemma` scenarios.
4. A reference agent harness opens, appends to, finishes, and replays episodes end to end through the library.
5. The §10.1 queries return correct results within the v1-plan §3 budget.
6. Every repository Sharp writes passes `git fsck --strict`.
7. The forgectl plan shows every v1 feature merged with its CI evidence.

That's v1. Everything past it is post-v1 by definition.
