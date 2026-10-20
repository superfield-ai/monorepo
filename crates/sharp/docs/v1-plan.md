# Sharp v1 Implementation Plan

> **Live target, owner decision 2026-10-14.** This plan is a live target, not a historical record. It is re-stated against the git-backed design of [`git-backed-design.md`](./git-backed-design.md): one binary on git's formats, no Postgres, no server. The re-statement was done on 2026-10-20 (feature sharp-docs-retired-stack). [`git-backed-design.md`](./git-backed-design.md) wins where the two disagree. The forgectl plan stays the only tracker of work (`docs/engineering-strategy.md` section 3). The table in §2 says only whether each deliverable exists in the code. It never schedules work.

> **TypeScript merge path, owner decision 2026-10-14 (review item 8).** The TypeScript merge path, `semantic_merge_ts`, is in v1 scope behind a gate. No production caller merges TypeScript until a TypeScript verification gate, `tsc --noEmit` on the merged tree, refuses a tree that does not type-check, the same way `cargo check` does for Rust.

This document is the engineering plan for Sharp v1. It pairs with the protocol specification in [`whitepaper.md`](./whitepaper.md), the design of record in [`git-backed-design.md`](./git-backed-design.md), and the differential test harness in [`test-plan.md`](./test-plan.md). Forward-looking research questions are in [`research.md`](./research.md); they are deliberately not on the v1 roadmap.

## 1. Scope of v1

v1 targets:

- A working VCS on git's formats: objects, refs, commits, merge commits, and the merge paths of whitepaper.md, "The merge paths as built". Git is the only store, written through gitoxide. Object ids are Git's, SHA-1 with collision detection by default (design §3).
- Git compatibility by construction. A Sharp repository is a git repository, so no import or export step exists. Sharp moves objects with its own `clone`, `fetch` and `push` and never runs the `git` program (design §2.4).
- The full provenance episode model of [`episodes.md`](./episodes.md), stored under `refs/sharp/episodes/<id>`, with a Rust library a harness uses to bracket a run and a `sharp task` command line for agents with no harness.
- The minimal semantic layer of §2 below, sufficient to run the Tier 1 merge model and the verification gate from whitepaper.md, "The merge paths as built", for **TypeScript** and **Rust**.

v1 explicitly defers cross-language semantic merge, control-flow graphs, multi-language semantic schemas, submodules, Git LFS object fetch, large-file policies, replication, forge integration APIs, and eval-loop tooling. Items deferred to research are tracked in `research.md`.

**Retired deliverables.** The owner decision of 2026-10-14 retired the Postgres store, the HTTP server and API, bearer-token auth, the SQL passthrough `sharp query`, the semantic-representation table, `sharp git import` and `sharp git export`, and the TypeScript episode package. They were built only in a TypeScript prototype, which is deleted. None is a v1 deliverable.

## 2. v1 Surface and Implementation Status

Each deliverable is **implemented**, with the module that implements it, or **specified**, meaning the design states it and no code does it yet. Paths are relative to `crates/sharp/`.

| Deliverable                                                         | Status                                                                                                  | Where                                                                        |
| ------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------- |
| Objects, trees, commits and refs on git's formats                   | Implemented                                                                                             | `src/gitlib.rs`                                                              |
| SHA-1 ids with collision detection on intake                        | Implemented, through gitoxide's `sha1dc`                                                                | `src/gitlib.rs`                                                              |
| Changesets built with no working copy                               | Implemented                                                                                             | `src/changeset.rs`                                                           |
| Merge commits (full DAG) on landing                                 | Implemented                                                                                             | `src/land.rs`                                                                |
| Projections: the speculative merge of a branch over a target        | Implemented                                                                                             | `src/projection_git.rs`                                                      |
| Dilemmas and memoized resolutions                                   | Implemented                                                                                             | `src/dilemma.rs`                                                             |
| The gate and landing by compare-and-swap                            | Implemented                                                                                             | `src/land.rs`                                                                |
| Pre-merge hooks wired into landing                                  | Implemented                                                                                             | `src/hooks.rs`, `src/land.rs`                                                |
| Operation log and `undo`                                            | Implemented                                                                                             | `src/ops.rs`                                                                 |
| Admission against in-flight footprints                              | Implemented, at path level                                                                              | `src/admit.rs`                                                               |
| `clone`, `fetch`, `push`                                            | Implemented for branches, tags and tracking refs                                                        | `src/transport.rs`                                                           |
| Monorepo view: `mono members`, `mono ref`, `mono build`             | Implemented                                                                                             | `src/mono.rs`                                                                |
| `mono land`, `watch`, the organisation workspace                    | Specified ([`workspace-backend.md`](./workspace-backend.md)); the verbs exit 64                         | `src/watch.rs`                                                               |
| Episode record: provenance, artifacts, links, finish, redaction     | Implemented                                                                                             | `src/episode.rs`, `src/task.rs`                                              |
| Episode replay primitives: inputs, re-open, `replay_of` link        | Implemented as a four-call recipe ([`agent-harness-integration.md`](./agent-harness-integration.md) §5) | `src/episode.rs`                                                             |
| A `replay()` driver that runs the harness against a new model       | Specified                                                                                               | none                                                                         |
| Episode index and the §6 sample queries                             | Specified (design §16.2, item 12)                                                                       | none                                                                         |
| Command line for agents: the `sharp` verbs of design §10            | Implemented                                                                                             | `src/cli.rs`, `src/main.rs`                                                  |
| Operator episode commands: `superfield episode`                     | Implemented                                                                                             | `crates/sf-cli/src/agent.rs`                                                 |
| Tier 1 Rust merge: rust-analyzer rename, `cargo check` verification | Implemented                                                                                             | `src/semantic_merge.rs`, `src/rust_analyzer_client.rs`, `src/cargo_check.rs` |
| Tier 1 driver: classification, file rename, AST equivalence         | Implemented; projections use its structural and whitespace steps                                        | `src/tier1.rs`, `src/file_rename.rs`, `src/ast_equivalence.rs`               |
| Tier 1 TypeScript merge through `ts.LanguageService`                | Implemented as a library behind the gate; no verb calls it                                              | `src/semantic_merge_ts.rs`, `src/tsserver_bridge_client.rs`, `ts-bridge/`    |
| TypeScript verification gate `tsc --noEmit`                         | Implemented as the landing gate for a tree with `tsconfig.json`                                         | `src/land.rs`                                                                |
| Tier 2 oracle                                                       | Implemented as a scoring scaffold called by `tier1::tier1_merge`; projections do not call it            | `src/oracle.rs`                                                              |
| Tier 3 structured dilemma                                           | Implemented as projection terms                                                                         | `src/projection_git.rs`, `src/dilemma.rs`                                    |
| Stock example hooks (`tsc --noEmit`, `cargo check`)                 | Specified; none ships                                                                                   | none                                                                         |
| Rust differential corpus                                            | Implemented                                                                                             | `tests/scenarios.rs`, `tests/scenarios/`                                     |
| Confounding-merge corpus                                            | Implemented                                                                                             | `tests/confound/`                                                            |
| TypeScript differential corpus                                      | Specified                                                                                               | none                                                                         |
| §3 performance thresholds and their benchmark                       | Specified                                                                                               | none                                                                         |
| Toolchain version recorded per landing (§7)                         | Specified                                                                                               | none                                                                         |
| Episode read scopes (§8.3)                                          | Specified; the git host's access control applies today                                                  | none                                                                         |
| Opt-in training-corpus export (§8.4)                                | Specified                                                                                               | none                                                                         |

### Semantic layer

Semantic analysis via language-native tooling:

- **TypeScript**: `ts.LanguageService` (TypeScript Compiler API), reached through the `ts-bridge/tsserver-bridge.ts` subprocess. Sharp calls `findRenameLocations()` to enumerate rename locations. The gate runs `tsc --noEmit` for structural verification.
- **Rust**: `rust-analyzer` LSP subprocess. Sharp issues `textDocument/rename` to enumerate rename locations and `cargo check --message-format=json` for structural verification.
- **Other languages**: Tree-sitter is retained as a lightweight parse check and for languages without a mature LSP.

These representations are consumed by the Tier 1 merge model (whitepaper.md, "The merge paths as built") and by Sharp's intrinsic structural verification (whitepaper.md, "The merge paths as built"). Additional project-specific checks are exposed through the hooks system (whitepaper.md, "The merge paths as built") under `.sharp/hooks/pre-merge/`. Stock example hooks are not built. Control-flow graphs and cross-language normalization are post-v1 (`research.md`).

## 3. What Gets Validated

- **Git-store thresholds.** v1 acceptance thresholds: `write-changeset` under 50ms p99, a projection of a 10k-file tree under 2s, episode ingest at >100 episodes/sec on a single node. If these are not met, the storage layout is rethought. No benchmark for them is built.
- **Git fidelity.** Every repository Sharp writes stays valid for stock git: `git fsck --strict` is clean after every verb (design §16.1). Object ids are Git's by construction, so no import or export round-trip is needed.
- **Episode replay.** Take an archived episode, replay it against a different `model_id`, and produce a valid linked replay episode (`replay_of` link). The library primitives are built and tested (`tests/episode_model.rs`, `replay_recipe_runs_end_to_end`). No driver runs a harness.
- **Storage amplification.** Measure the ratio of episode-artifact storage to source-tree storage on a representative agent-driven workload. Flag if the ratio exceeds 50× and require a dedup analysis before declaring v1 complete.
- **Differential test harness.** The corpus described in `test-plan.md` is meant to run in CI on every change. Today only the Rust corpus exists (`tests/scenarios.rs`). The gate of record runs it through `cargo test -p sharp`, and none of its scenarios is `#[ignore]`d (`docs/engineering-strategy.md`, "What CI evidence covers"). No TypeScript corpus and no differential workflow are built. Categories Sharp claims to handle (refactor, reorder, format, move-edit, delete-edit, import-merge, cross-file-rename, whitespace-only) must be green for both TypeScript and Rust scenarios.

## 4. Phased Delivery

The forgectl plan orders the work. The phases below say only which deliverables depend on which.

1. **Store and verbs.** Git's formats through gitoxide, changesets, the read verbs, transport. Implemented.
2. **Merge and landing.** Projections, dilemmas, the gate, hooks, landing, the operation log and undo. Implemented.
3. **Episodes.** The episode refs, the `task` verbs and `superfield episode`. Implemented. The index, a replay driver, read scopes and export are specified.
4. **Semantic ladder.** Tier 1 for Rust and TypeScript, the oracle, the TypeScript gate. Implemented as listed in §2. The TypeScript corpus is specified.

## 5. Out of Scope (Recap)

- Acting as a Git server or running a network service of Sharp's own (design §8).
- Continuous bidirectional sync with other forges, and forge integration APIs (whitepaper.md, "Git interop").
- Submodules, which Sharp refuses, and Git LFS object fetch (whitepaper.md, "Git interop").
- Cross-language algorithmic semantic merge and control-flow graphs (whitepaper.md, "Cross-language and resource seams"; tracked in `research.md`).
- Large-file storage policies and customer-held-key encryption at rest (§8.6 below).
- Eval-loop tooling and training-pipeline orchestration on top of episodes.

## 6. Success Criteria

- Every repository Sharp has written passes `git fsck --strict`, and any stock git client reads it without change.
- The git-store benchmarks meet the §3 thresholds, **or** the design changes the storage layout with a documented migration path.
- A reference agent harness can open, append to, and replay episodes via the library API.
- Queries over the episode refs produce useful answers. Sample queries that must work end-to-end: _"all episodes that touched file X"_, _"all failed siblings of commit Y"_, _"all episodes using model Z, with success rate broken down by harness version"_. They need the episode index, which is specified.
- Semantic diff is demonstrably useful on real changes — refactors, renames, and signature changes register as structural rather than purely textual deltas.
- The differential harness (`test-plan.md`) shows Sharp converting `git`'s `conflict` and `clean_wrong` outcomes into `clean_ok` for the seed corpus across both TypeScript and Rust.

## 7. Engineering Risks

These are tractable engineering items — not open research questions — that v1 must keep an eye on as it ships:

- **Toolchain version pinning** for the verification gate. `tsc` and `cargo check` versions affect outcomes; v1 must record the exact toolchain used per landing so reproducibility holds across machines. This is not implemented: the landing report names the gate command, not its version.
- **Storage overhead for full episode traces.** A blob-backed artifact is a git blob, so identical payloads share one object. The caller chooses inline or blob; no size cap routes them.
- **Byte-canonical git objects.** gitoxide writes them, and `git fsck --strict` checks them.
- **Submodules.** Sharp refuses them rather than half-supporting them (README, "Refused operations").
- **SHA-1 collision detection on intake** (SHA-1DC) is a hard requirement; v1 must not weaken it for performance.
- **Ref-update concurrency.** Every ref move is a compare-and-swap inside one gitoxide ref transaction. Implemented in `src/gitlib.rs`.

## 8. Security and Privacy Considerations

### 8.1 Data Sensitivity

Episodes record prompts, retrieved context, and tool I/O. This material is structurally more sensitive than typical VCS history: prompts may include customer queries, retrieved context may include private internal documents, and tool outputs may include API responses carrying credentials or PII. Sharp's threat model assumes episode content can contain anything the harness was exposed to.

### 8.2 Redaction

Sharp supports auditable redaction of episode artifacts; see whitepaper.md, "Episodes" for the mechanism. A redaction is a new commit on the episode ref. It replaces the event at the tip with a record of who redacted it and why, and removes a blob-backed artifact from the tip, while structural facts (parent commit, status, timing, links) are preserved. Earlier commits on the ref still reach the original content, so the ref's history is the audit trail and is not a scrub. Implemented in `src/episode.rs` (`redact`) and `sharp task redact`.

### 8.3 Access Control

Sharp serves nothing, so authentication and per-repo permissions are the git host's. For v1, episode-level read scopes are required: it must be possible to grant a principal access to commits and refs without granting access to the underlying episode trace. Code review, audit, and CI use cases need the commit graph; they do not need raw prompts and tool outputs. Not implemented. Today the episode refs stay local because transport does not carry them (design §16.2, item 7).

### 8.4 Training-Corpus Export

Bulk export of episodes for training or evaluation must filter on sensitivity flags. Default policy is **opt-in** for export, not opt-out: an episode is excluded from corpora unless it has been explicitly cleared. Redacted episodes carry their redaction provenance into the export. Not implemented.

### 8.5 Supply Chain and Forensics

Recording `tool_versions`, `harness_version`, `model_id`, and `decoding_params` on every episode means Sharp doubles as a forensic record of _what the harness was running when this commit landed_. This is a security feature — incident response on an agent-authored regression can pin the exact tool and model versions involved — not just a provenance nicety. The provenance fields are implemented in `src/episode.rs` (`Provenance`).

### 8.6 Out of Scope for v1

The following are known gaps in v1, called out explicitly rather than implied:

- end-to-end encryption of episode content at rest with customer-held keys
- multi-tenant cryptographic isolation between repos on a shared host
- data-residency controls (region pinning, geo-fenced storage)

These are reasonable v2 work items; they are not promised in v1.
