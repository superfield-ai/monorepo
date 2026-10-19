# Documentation Drift Review — Sharp (`crates/sharp/docs`)

Review: `review-docs` · Reviewer: claude · Date: 2026-10-13

Paired summary: [`20261013-review-docs-claude.json`](./20261013-review-docs-claude.json)

## 1. Scope and pinned commit

- **Repository:** `git@github.com:superfield-ai/monorepo.git`
- **Branch:** `sharp-docs` (worktree `~/tmp/superfield-worktrees/monorepo/sharp-docs`)
- **Commit:** `2a27bd5c43a37fd25464b688f6633916141ebeb4`, plus one uncommitted new file, `crates/sharp/docs/comparison-to-anthropic-scion.md`
- **Reviewed at:** 2026-10-13
- **In scope:** all 27 docs in `crates/sharp/docs/`. Each normative statement was mapped to `crates/sharp/src`, `crates/sharp/tests`, `crates/sharp/ts-bridge`, `crates/sharp/Cargo.toml`, the sharp section of `crates/sf-db/seed/schema.sql`, the crate's consumers (`sf-cli`, `sf-loop`, `nexum`, `sf-db`), source back-links, and CI execution (`scripts/ci-gates.sh`, `.github/workflows/rust.yml`).
- **Canonical sources consulted:** `docs/engineering-strategy.md` (plan of record; section 3 "GitHub is a mirror only", section 4 "What CI evidence covers"), `docs/architecture.md`, `docs/technical-requirements.md`, `AGENTS.md`.
- **Prior reviews deduplicated against:** `docs/code-reviews/20260701-review-docs-0o-de-lally.{md,json}` and `docs/code-reviews/2026-06-18-sharp-design-review.md`. Findings still open from the 20260701 review carry its ID in `related_findings`.
- **Out of scope:** the correctness of the Git and merge-theory background the design papers argue; non-Sharp crates except where they consume Sharp.

## 2. Headline verdict

Sharp's docs overstate what ships and what is proven: 71 findings (5 high, 33 medium, 32 low, 1 info). The highs are two projection defects (dilemma unreachable; commit ids collide), a refused merge that leaves non-compiling files in the caller's workspace, CI claims for tests the gate of record never runs, and a nonexistent 10-repo Git round-trip suite cited as enforcement.

The crate is a Rust library. Many docs still describe the deleted TypeScript/Bun server, CLI and harness as present. That drift is wide but cheap to fix. The findings that matter are the ones where a doc asserts a guarantee the code or CI does not deliver:

- Projections never report a dilemma, and target-side edits to shared files are silently dropped.
- Projection commit ids do not identify their content, so recomputes mix old and new files under one id.
- A refused Rust merge leaves the non-compiling files in the caller's real workspace. The sf-loop code-change step hits this path.
- Nine docs say CI proves the compile gate and the scenario corpus. The gate of record never runs a Sharp test.
- `git-interop.md` says a 10-repo round-trip suite enforces byte-identical export. The suite does not exist.

## 3. Severity and classification summary

| Severity | Count |
| -------- | ----- |
| critical | 0     |
| high     | 5     |
| medium   | 33    |
| low      | 32    |
| info     | 1     |

| Classification      | High | Medium | Low | Info | Total |
| ------------------- | ---- | ------ | --- | ---- | ----- |
| GAP_DOC             | 0    | 3      | 4   | 0    | 7     |
| GAP_IMPL            | 1    | 7      | 3   | 0    | 11    |
| INCONSISTENT        | 2    | 8      | 7   | 1    | 18    |
| MISSING_HEADER      | 0    | 0      | 1   | 0    | 1     |
| STALE               | 0    | 12     | 8   | 0    | 20    |
| STALE_COMMENT       | 0    | 0      | 5   | 0    | 5     |
| STALE_HEADER        | 0    | 0      | 2   | 0    | 2     |
| TEST_MISSING        | 1    | 2      | 1   | 0    | 4     |
| TEST_NOT_EXECUTED   | 1    | 0      | 1   | 0    | 2     |
| UNRESOLVED_DECISION | 0    | 1      | 0   | 0    | 1     |
| **Total**           | 5    | 33     | 32  | 1    | 71    |

Owners: code defects surfaced as doc-versus-code contradictions are kept as findings with owner `code`. The docs should be corrected in the same change as the code fix, or now with a "not yet" note.

## 4. Methodology

1. Five workers each reviewed a subset of the 27 docs read-only against the shared brief. The subsets were scion and design papers, plans and client, server and storage, episodes/hooks/merge, and taxonomy plus a reverse map from code to docs.
2. Each worker mapped normative statements to code, tests and schema with `path:line` on both sides. They checked every path, symbol, table, command, link and `§N` reference, and tried to refute each candidate before keeping it.
3. Runtime claims ("tested", "CI runs", "enforced by suite X") were checked for the test's existence, its `#[ignore]` status, its `DATABASE_URL` early return, and whether `scripts/ci-gates.sh ci` runs it. Compilation and skipped tests were not counted as coverage.
4. The synthesizer merged 103 worker findings into 71. It clustered mechanical path, migration-directory, TypeScript-path and `§N` drift per theme, and merged duplicate reports (the CI claim came from four workers, the whitepaper SHA-1DC contradiction from three).
5. The synthesizer re-read the cited code for every high finding before keeping it:
   - `projections.rs:331` with `semantic_merge.rs:491-493` (observed);
   - `projections.rs:376-416` with `object.rs:59-83` and `schema.sql:1020-1030` (mechanism observed; corrupted output not reproduced by a run);
   - `semantic_merge.rs:292-310` with `sf-loop/src/steps/code_change_proposal.rs:127-214` (observed);
   - `scripts/ci-gates.sh:14-22,160-189` with `docs/engineering-strategy.md:40,248` and `.github/workflows/rust.yml:429` (observed);
   - `git-interop.md:128` against the absent `apps/` tree (observed).
6. One worker claim was dropped on verification. It said `run_merge_flow` has no caller outside tests. `crates/sf-loop/src/steps/code_change_proposal.rs:213` calls it.

Every finding rests on observed evidence. Impact statements may include reviewer inference, and the two Scion-post findings rest on a summarising fetch.

## 5. Findings

Ordered by severity, then ID. IDs follow primary evidence path and line.

### review-docs-001 · HIGH · TEST_MISSING · owner: tests

- **Requirement:** `crates/sharp/docs/git-interop.md:128`
- **Confidence:** high (observed)
- **Evidence:**
  - apps/ (absent at the pinned commit; apps/server/bench/git-roundtrip.ts does not exist)
  - crates/sharp/tests/integration.rs:1181-1183 (the only import-then-export DB test is #[ignore])
  - crates/sharp/tests/git_codec.rs:291-427 (codec tests on locally generated repos; no 10-repo corpus; not in CI)
  - crates/sharp/docs/engineering-plan.md:697,722,731,757
  - crates/sharp/docs/v1-plan.md:68,81 ('the 10-repo round-trip suite is the regression net')
- **Impact:** The Playback Guarantee says byte-identical SHA round-trip 'is enforced by the 10-repo round-trip suite'. No such suite exists in any language, and no executed test imports a real repository and bit-compares export SHAs. engineering-plan's risk table says 'any drift is caught' by it. A reader relying on 'enforced' for release integrity relies on nothing.
- **Recommendation:** Replace git-interop.md:128 with: 'The guarantee is checked by crates/sharp/tests/git_codec.rs (needs the git binary) and by the #[ignore]d DB test git_import_of_delta_packed_repo_then_export. Neither runs in CI. The 10-repo round-trip suite in engineering-plan.md §14.4 is not built.' Mark the same suite 'not built' in engineering-plan.md §14.4, §16 risk table and §18, and v1-plan.md §5-§6. File a plan feature for the suite.

### review-docs-044 · HIGH · INCONSISTENT · owner: code

- **Requirement:** `crates/sharp/docs/projections.md:31-39`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/projections.rs:331 (combine_text calls three_way_merge(theirs, ours, theirs): base == target)
  - crates/sharp/src/semantic_merge.rs:491-493 (`if base == theirs { return ours }` returns the branch side before any diff3)
  - crates/sharp/src/projections.rs:347-352,489-519 (has_conflict and the dilemma branch are unreachable from recompute_projection)
  - crates/sharp/src/projections.rs:589-600 (only test is branch-only change; no test edits a shared path on the target side)
  - crates/sharp/docs/whitepaper.md:286-291 (repeats that conflicts surface at authoring time)
  - crates/sharp/docs/branch-semantics.md:20-22 ('conflicts surface as a queryable dilemma status')
  - crates/sharp/docs/comparison-to-anthropic-scion.md:47 ('Status dilemma is recorded when the text merge conflicts')
- **Impact:** Because the target is passed as both base and theirs, every path present on both sides resolves to the branch content. Target-side edits to shared files are silently dropped and the projection reports status clean. The documented dilemma signal never fires, so a pipeline polling list_projections(Dilemma) sees no trouble while the projection commit loses target changes. Assertion-integrity claim that fails unsafe. Observed by reading code; not executed.
- **Recommendation:** Code: compute a real merge base (LCA of branch_tip and target_tip) and pass it as base; add a DB test that edits a shared path on the target and asserts status dilemma or a merged result. Docs until fixed: in projections.md 'Architecture / Design' and 'Failure / conflict handling', whitepaper.md §4.2, branch-semantics.md [v1] paragraph and comparison-to-anthropic-scion.md §4, state that target-side edits to shared paths are dropped and status dilemma is currently unreachable. Add it to projections.md Known Limitations.

### review-docs-045 · HIGH · INCONSISTENT · owner: code

- **Requirement:** `crates/sharp/docs/projections.md:81`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/projections.rs:376-383 (projection commit payload is {tree:null, parent:branch_tip, message, author}; no target_tip, no content digest)
  - crates/sharp/src/object.rs:59-83 (commit id = sha256 of payload, ON CONFLICT DO NOTHING)
  - crates/sharp/src/projections.rs:404-416 (commit_paths INSERT with no ON CONFLICT)
  - crates/sf-db/seed/schema.sql:1020-1030 (commit_paths has a UUID PK and no unique (commit_sha, path))
  - crates/sharp/src/projections.rs:279-305 (materialize_tree orders only by path; duplicate paths resolve by row order into a BTreeMap)
- **Impact:** After the target advances while the branch tip is unchanged, or under the documented concurrent duplicate recompute, the new merged files are appended under the same projection commit id. The id no longer identifies its content, and materialize_tree returns a nondeterministic mix of old and new blobs. The doc's 'wasteful but not incorrect' reassurance is false. Release-integrity harm (content identity) that fails unsafe. Mechanism observed in code; corrupted output not reproduced by a run.
- **Recommendation:** Code: include target_tip and a content or tree digest in the projection commit payload, and make commit_paths writes idempotent (unique (commit_sha, path) plus ON CONFLICT). Docs: in projections.md 'Tradeoffs' delete 'so this is wasteful but not incorrect' and state that projection commit ids depend only on branch_tip and ref names until the fix lands.

### review-docs-051 · HIGH · GAP_IMPL · owner: code

- **Requirement:** `crates/sharp/docs/semantic-patches.md:22-23`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/semantic_merge.rs:292-310 (std::fs::write of every merged file into opts.workspace_root before run_cargo_check; MergeRefused returns with no restore)
  - crates/sharp/src/merge_flow.rs:18-21 ('refused before it reaches storage')
  - crates/sharp/src/merge_flow.rs:132-156 (refusal only records merge_refused and finishes the episode)
  - crates/sf-loop/src/steps/code_change_proposal.rs:127-131 (workspace_root is SF_CODE_CHANGE_WORKSPACE or current_dir, a real checkout)
  - crates/sf-loop/src/steps/code_change_proposal.rs:184-214 (ours = proposed file, passed to run_merge_flow)
  - crates/sf-loop/src/steps/code_change_proposal.rs:35-42 ('No-store guarantee')
  - crates/sharp/docs/branch-semantics.md:18-19
  - crates/sharp/docs/hooks-guide.md:24-26
  - crates/sharp/docs/comparison-to-anthropic-scion.md:80
- **Impact:** Docs promise a non-compiling merge is refused before storage, implying refusal is side-effect free. The code writes the refused, non-compiling files into the caller's workspace and leaves them there. The production caller (sf-loop code-change step) passes the real checkout, so each refused agent proposal stays on disk and later proposals are diffed against a broken base. Release-integrity harm that fails unsafe.
- **Recommendation:** Code: run cargo check in a scratch copy (tempdir or overlay of workspace_root), or snapshot and restore touched files on refusal; add a test asserting workspace files are unchanged after MergeRefused. Docs until fixed: semantic-patches.md:22-23, branch-semantics.md:18-19, hooks-guide.md:24-26, merge_flow.rs:18-21 and the Scion comparison §7 should say 'refused before it reaches the Sharp store; the merged files are written into workspace_root first and are not restored, so pass a scratch workspace'.
- **Related (prior 20260701 review):** review-docs-009, review-docs-011

### review-docs-071 · HIGH · TEST_NOT_EXECUTED · owner: tests

- **Requirement:** `crates/sharp/docs/whitepaper.md:245-254`
- **Confidence:** high (observed)
- **Evidence:**
  - scripts/ci-gates.sh:14-22 (ci tests only platform/, melt/, ccsd/, anomaly/; crates/* left out on purpose)
  - scripts/ci-gates.sh:160-189 (package filter and cargo test step)
  - docs/engineering-strategy.md:40 (GitHub CI is short-term, not kept in step; forgectl is the only gate of record)
  - docs/engineering-strategy.md:248 (sharp is not tested in CI; a green run would not prove its tests ran)
  - .github/workflows/rust.yml:429-574 (sharp-merge-guarantee runs --run-ignored on the GitHub mirror only)
  - crates/sharp/tests/integration.rs (21 of 24 tests #[ignore])
  - crates/sharp/tests/scenarios.rs:403-418 (11 of 12 scenario tests #[ignore])
  - crates/sharp/tests/scenarios/ (Rust fixtures only; no TypeScript scenarios)
  - crates/sharp/src/merge_flow.rs:23-33
  - crates/sharp/docs/whitepaper.md:36,359
  - crates/sharp/docs/branch-semantics.md:18-19
  - crates/sharp/docs/v1-plan.md:49
  - crates/sharp/docs/test-plan.md:11,275
  - crates/sharp/docs/engineering-plan.md:723,756-761
  - crates/sharp/docs/comparison-to-anthropic-scion.md:31,64,107
  - crates/sharp/docs/merge-conflict-taxonomy.md:16
  - crates/sharp/docs/git-interop.md:161
  - docs/architecture.md:377 ('runs in CI' for self_hosting_gate_semantic_merge_on_sharp_source)
- **Impact:** Nine documents and two source comments say the compile-refusal gate and the scenario corpus are proven by CI on every change ('a green check means the refusal path actually ran'). The gate of record (forgectl, scripts/ci-gates.sh ci) never runs a sharp test. The only executing job is a GitHub mirror job that runs after forgectl has already merged and that the plan of record says is not kept in step. The TypeScript half of the corpus does not exist. A regression in the refusal path or in merge correctness can land on trunk unseen. Assertion integrity, fails unsafe. Whether the GitHub job runs green on current pushes was not checked.
- **Recommendation:** Replace each CI claim with the observed state: 'The refusal proofs and the Rust scenario corpus (12 scenarios, 11 #[ignore]) need rust-analyzer and cargo. forgectl ci does not run them (docs/engineering-strategy.md, What CI evidence covers). A GitHub Actions mirror job, sharp-merge-guarantee, runs them outside the gate of record. There is no TypeScript corpus.' Apply to whitepaper.md (Abstract line 36, §4.1, §5 line 359), merge_flow.rs:23-33, branch-semantics.md:18-19, v1-plan.md §3, test-plan.md lines 11 and 275, engineering-plan.md §18, Scion comparison table row and §5 item 10 (delete the §10 uncertainty bullet), merge-conflict-taxonomy.md coverage key, git-interop.md Tests paragraph, and docs/architecture.md:377. File a plan feature that removes sharp's silent skips and brings it into ci-gates.sh ci; restore the claim only once it lands.
- **Related (prior 20260701 review):** review-docs-009, review-docs-011, review-docs-012

### review-docs-004 · MEDIUM · STALE · owner: operations

- **Requirement:** `crates/sharp/docs/scale-limits.md:30,71-77`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sf-db/seed/schema.sql (no representations table)
  - crates/sharp/src (no HTTP code; no metrics, latency_ms, slow-query or tracing instrumentation)
- **Impact:** scale-limits.md tells operators to watch per-route p99 latency, a ref-CAS retry counter and a slow-query counter on a Prometheus /metrics endpoint, and describes /representations routes. None exists. An operator watching for these signals sees nothing and may conclude the system is healthy.
- **Recommendation:** Drop the representations paragraph or mark it 'not implemented'. Replace §7 monitoring with Postgres-side signals that exist (pg_stat_statements on sharp.objects point reads, sharp.objects and sharp.commit_paths size, count of sharp.projections by status) and state that Sharp emits no metrics.

### review-docs-006 · MEDIUM · STALE · owner: architecture

- **Requirement:** `crates/sharp/docs/server-operations.md:78-110`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sf-db/seed/schema.sql:1-15 (one convergent seed; a schema change is a seed edit plus SCHEMA_VERSION bump)
  - crates/sharp/migrations/ (absent)
  - crates/sf-db/tests/legacy_chain/sharp/ (0001-0010 survive only as fixtures)
  - crates/sf-db/src/migrate.rs:35,78,140-165 (runner exists under pg_advisory_xact_lock)
  - crates/superfield/src/main.rs:40 (superfield migrate)
  - crates/sharp/src/lib.rs:32-41 (Schema section lists crates/sharp/migrations/0001-0007)
  - crates/sharp/src/projections.rs:8; crates/sharp/src/runtime_signal.rs:33-34 (dead migration names)
  - crates/sharp/docs/server-operations.md:173-186 (§5.2 psql loop over the missing directory)
  - crates/sharp/docs/postgres-storage-plugin.md:19-23,172-184 (names crates/sharp/migrations as executable source of truth; says a later change adds a new ALTER file)
  - crates/sharp/docs/whitepaper.md:308-313; crates/sharp/docs/projections.md:17; crates/sharp/docs/agent-harness-integration.md:28
- **Impact:** Six docs and three source headers point at crates/sharp/migrations/, which is gone. server-operations §5.2 tells operators to psql a glob over it and would apply nothing, missing 0008-0010 (runtime_signals workspace_id, RLS, objects.algo). postgres-storage-plugin.md tells contributors to add numbered ALTER files, which contradicts the single-seed migration policy, so a contributor adds a file nobody applies.
- **Recommendation:** Everywhere: replace crates/sharp/migrations/ with 'the sharp section of crates/sf-db/seed/schema.sql'. server-operations.md §3.2 and §5.2: 'superfield migrate (or daemon boot) applies the whole seed in one transaction under an advisory lock and records SCHEMA_VERSION. A schema change is a seed edit plus a version bump (docs/engineering-strategy.md, Database migration policy).' Replace the psql loop with `DATABASE_URL=... superfield migrate`. postgres-storage-plugin.md conventions bullet: state the seed policy. Fix lib.rs:32-41, projections.rs:8 and runtime_signal.rs:33-34 the same way.
- **Related (prior 20260701 review):** review-docs-007

### review-docs-008 · MEDIUM · INCONSISTENT · owner: data

- **Requirement:** `crates/sharp/docs/postgres-storage-plugin.md:33-168`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sf-db/seed/schema.sql:976-983 (objects: sha256 TEXT PK, object_type, size_bytes; not id bytea/kind/size)
  - crates/sf-db/seed/schema.sql:990-997,1225-1275 (refs: id UUID PK, ref_name, target_sha TEXT)
  - crates/sf-db/seed/schema.sql:1004-1012 (commit_metadata has no namespace/key/value)
  - crates/sf-db/seed/schema.sql:1020-1030 (commit_paths single-column indexes; no (repo_id, path))
  - crates/sf-db/seed/schema.sql:1050-1059,1307-1324 (episodes; no composite or GIN indexes)
  - crates/sf-db/seed/schema.sql:1080-1103,1334-1372 (episode_artifacts/episode_links vs episode_typed_artifacts/episode_relations)
  - crates/sf-db/seed/schema.sql (no sharp.representations table, no repos.default_branch, no inline size CHECK)
  - crates/sharp/docs/engineering-plan.md:80-86,126-128,264-266,583-587 (same index and table drift)
  - crates/sf-serve/src/routes (no query passthrough endpoint)
- **Impact:** postgres-storage-plugin.md calls itself normative for the Postgres layout, yet nearly every relation differs in key, type, columns or indexes, and it omits git_objects, git_refs, runtime_signals, projections, episode_events and episode_redactions. engineering-plan §3 repeats the drift. Anyone writing a query, a second substrate or a contract from these docs builds against a schema that does not exist.
- **Recommendation:** Regenerate postgres-storage-plugin.md §1-4 as field tables from the sharp section of the seed (keep the no-DDL rule) and add the missing tables. Mark representations, commit annotations, repos.default_branch, the 64 KB inline cap, the composite/GIN indexes and the query passthrough 'target, not built'. In engineering-plan.md §3.1/§3.5 replace the index list with the shipped set or point to the seed.
- **Related (prior 20260701 review):** review-docs-008

### review-docs-009 · MEDIUM · INCONSISTENT · owner: data

- **Requirement:** `crates/sharp/docs/episodes.md:11,118,129,140,153,161`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sf-db/seed/schema.sql:1095-1103 (episode_links kinds are precedes/derives_from/references; sibling/superseded_by/replay_of live in episode_relations at :1363-1372)
  - crates/sf-db/seed/schema.sql:1080-1089,1334-1352 (inline/content_ref live in episode_typed_artifacts)
  - crates/sharp/src/episode.rs:476-533 (appends after finish succeed)
  - crates/sharp/src/episode.rs:630-641 (redact UPDATEs the artifact row in place)
- **Impact:** Analysts writing queries from episodes.md target the wrong tables and relation vocabulary, and harness authors rely on immutability ('appendArtifact after finish is an error'; annotations layered without rewriting) that the code does not enforce.
- **Recommendation:** Replace episode_links with episode_relations(from_episode, to_episode, relation) and episode_artifacts with episode_typed_artifacts. Line 118: 'The Rust library does not reject appends after finish; the harness must enforce it.' Line 11: 'redaction rewrites the payload and records an episode_redactions audit row'; mark re-labels and eval scores [design target].

### review-docs-011 · MEDIUM · STALE · owner: security

- **Requirement:** `crates/sharp/docs/server-operations.md:268-272`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sf-db/seed/schema.sql:1607-1660 (ENABLE + FORCE RLS and four policies on sharp.repos and sharp.runtime_signals keyed on app.workspace_id)
  - docs/architecture.md:129
  - crates/sharp/src/repo.rs:32-43 (repo::init inserts sharp.repos without workspace_id)
- **Impact:** The doc says the sharp schema has no RLS and isolation is repo_id filtering only. The seed forces RLS on sharp.repos and sharp.runtime_signals. Because repo::init never sets workspace_id, a non-BYPASSRLS role cannot insert or see repos, while child tables carry no RLS. Operators get the wrong mental model in both directions.
- **Recommendation:** Replace the bullet: 'sharp.repos and sharp.runtime_signals carry FORCE RLS keyed on app.workspace_id. Other sharp tables have no RLS and rely on repo_id filtering. repo::init does not set workspace_id, so it works only under a BYPASSRLS or superuser role.' Record the RLS intent as a decision (see Unresolved decisions).
- **Related (prior 20260701 review):** review-docs-017

### review-docs-013 · MEDIUM · GAP_DOC · owner: architecture

- **Requirement:** `crates/sharp/README.md (absent)`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/ (no README.md)
  - crates/sharp/src/lib.rs:1-50 (only overview; cites missing migrations and CLI verbs)
  - crates/sharp/ts-bridge/package.json:1-10; crates/sharp/src/tsserver_bridge_client.rs:136-160
  - crates/sharp/src/semantic_merge.rs:73-92 (rust-analyzer lookup: PATH then rustup)
  - crates/sharp/tests/scenarios.rs:38-44
- **Impact:** The crate has 27 docs, many describing a retired server, design targets or comparisons, and no entry point saying what is real. A new reader cannot learn the prerequisites (seeded Postgres, DATABASE_URL, rust-analyzer, cargo, bun or node plus typescript) or which tests run where.
- **Recommendation:** Add crates/sharp/README.md: library only (no CLI, no server); module-to-doc map; prerequisites; test commands (cargo test -p sharp, -- --ignored, --test scenarios -- --ignored); CI status (not in forgectl ci); a doc index labelling each doc implemented-reference, design target, comparison or retired; consumers (sf-cli, sf-loop, nexum, sf-db); an Errors table for SharpError.

### review-docs-014 · MEDIUM · GAP_IMPL · owner: product

- **Requirement:** `crates/sharp/docs/v1-plan.md:7-40`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/Cargo.toml:9-11 (no HTTP API, no sharp CLI)
  - crates/sharp/src/episode.rs:321-331 (ReplayOf is an enum value only; no replay, no harness library)
  - crates/sf-db/seed/schema.sql (no representations, api_keys, repo_hooks or analytics role)
  - crates/sharp/src/git_interop.rs:435-439,768-772 (local paths; no URL import or push)
  - crates/sharp/src/commit.rs:52-71 (single parent; contradicts 'full DAG support')
  - crates/sharp/docs/engineering-plan.md:9-17 (Goals)
- **Impact:** v1-plan.md says in present tense that v1 'ships' a server, HTTP API, CLI, episode harness library and full DAG. Most do not exist. A reader building against them, or judging v1 complete, is misled.
- **Recommendation:** Change '§1 v1 ships:' to 'v1 targets:'. Add an 'Implementation status' table to §2 with one row per deliverable (Implemented / Specified only / Contradicted) citing the Rust module, using the deliverable map in this review's Documentation changes section.

### review-docs-015 · MEDIUM · STALE · owner: operations

- **Requirement:** `crates/sharp/docs/server-config.md:1-201`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/Cargo.toml:9-11 (library only, no [[bin]])
  - crates/sf-db/src/config.rs:4,53 (the real DSN variable is DATABASE_URL)
  - crates/superfield/src/main.rs:30-41 (real binary: superfield serve|migrate|repo|episode)
  - crates/sf-db/src/migrate.rs:1-35,140-165 (one embedded seed applied by superfield migrate)
  - crates/sharp/src/hooks.rs:27-33,73-91 (no pre-receive; timeout is HookExecOptions::timeout_ms)
  - crates/sf-serve/src (no Sharp route, /readyz or /metrics)
- **Impact:** server-config.md presents a Bun server as current: SHARP_DSN, PORT, LOG_LEVEL, AUTH_DISABLED, MIGRATE_ON_BOOT, HOOK_TIMEOUT_MS, SLOW_QUERY_MS, `bun apps/server/src/index.ts`, an oven/bun compose file, /readyz, `sharp admin issue-token` and four token scopes. None exists. Unlike server-operations.md it has no target-design banner, so an operator running it runs nonexistent commands.
- **Recommendation:** Owner decision (see Unresolved decisions): either delete server-config.md and fold the env-var list into server-operations.md §4 as 'target, not built', or add a top banner: 'Target design. None of this exists. Sharp is a library linked into the superfield binary; the DSN is DATABASE_URL; the schema is applied by superfield migrate from crates/sf-db/seed/schema.sql.' Drop pre-receive from the hook list and name HookExecOptions::timeout_ms.

### review-docs-016 · MEDIUM · STALE · owner: architecture

- **Requirement:** `crates/sharp/docs/engineering-plan.md:71-761`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/Cargo.toml:9-11 (Rust [lib] only)
  - docs/engineering-strategy.md:50 (TypeScript layer deleted)
  - apps/, packages/, deprecated/, tests/harness/, examples/ (absent)
  - crates/sf-db/seed/schema.sql:962-1452 (single seed, not apps/server/migrations)
  - crates/sharp/src/git_canonical.rs (Rust codec replacing apps/server/git/canonical.ts)
  - .github/workflows/ (no quality-gate, meta-pg-container-harness or test-differential)
- **Impact:** engineering-plan.md describes the retired TypeScript/Bun build (Bun migrator, Bun.serve router, @sharp/episodes, bun build --compile, oven/bun image, bun run test:differential) as the plan, and its Definition of Done names commands, paths and workflows that cannot run. A reader cannot tell history from target design from shipped code.
- **Recommendation:** Add a banner: 'Historical plan for the retired TypeScript/Bun implementation. The live implementation is the Rust library crates/sharp; there is no HTTP server, CLI, Bun runtime or npm package. The plan of record is forgectl (docs/engineering-strategy.md §3).' Mark §§4, 9, 11-14 and 18 '(target design, not implemented)' or delete them; rewrite §18 Definition of Done against Rust tests and forgectl ci.

### review-docs-018 · MEDIUM · UNRESOLVED_DECISION · owner: decision

- **Requirement:** `crates/sharp/docs/storage-substrate.md:51-55`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/docs/storage-substrate.md:51 ('a courtesy to potential extenders, not a contract Sharp maintains'), :162-165 ('One maintained substrate'; 'No backend-parity contract')
  - crates/sharp/docs/v1-plan.md:9,20 ('Postgres-only backend'; 'The v1 storage substrate is the PostgreSQL plugin')
  - crates/sharp/docs/engineering-plan.md:14
  - crates/sharp/docs/jj-adoption.md:166-174 ('Sharp ships and optimizes exactly one substrate, Postgres')
  - crates/sharp/docs/comparison-jujutsu.md:21
  - crates/sharp/docs/snapshots-vs-patches.md:3 ('Sharp stores everything in PostgreSQL')
  - crates/sharp/docs/server-operations.md:25-32
  - crates/sharp/docs/comparison-to-anthropic-scion.md:23,84 (claims storage-substrate.md states a substrate contract)
  - docs/architecture.md:127 (single-instance cross-schema joins are the primary motivation)
- **Impact:** The owner's recorded position (outside the canonical docs) is that Postgres is an implementation detail and the docs must state a substrate contract with Postgres as reference implementation only. storage-substrate.md, the doc that should hold it, explicitly refuses a contract, and five other docs make Postgres a product commitment. The new Scion comparison cites storage-substrate.md for a contract it does not contain. No canonical doc records the decision, so each storage doc is free to keep treating Postgres as architecture.
- **Recommendation:** Owner to confirm, then record in storage-substrate.md §4: replace 'No backend-parity contract' with a substrate contract (content-addressed put/get keyed by algorithm-tagged id; atomic CAS over refs; a queryable index over episodes, projections and commit paths; ref-advance notification for projection staleness) and name Postgres the reference implementation. Then align v1-plan.md §1-2, engineering-plan.md §1, jj-adoption.md 'not adopted' list, comparison-jujutsu.md:21, snapshots-vs-patches.md:3 and server-operations.md §1 (reframe as the Postgres deployment profile).

### review-docs-025 · MEDIUM · GAP_IMPL · owner: code

- **Requirement:** `crates/sharp/docs/branch-semantics.md:112-116`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/commit.rs:108 (branch advances with refs::set_ref)
  - crates/sharp/src/refs.rs:188-222 (set_ref is an unconditional upsert, 'This is _not_ a CAS')
  - crates/sharp/src/refs.rs:237-290 (CAS update_ref exists; commit does not use it)
  - crates/sharp/src/commit.rs:52-111 (no tree/parent existence check; caller-supplied commit_paths; no transaction)
  - crates/sharp/src/merge_flow.rs:122-191 (no commit, no ref move)
  - crates/sharp/docs/branch-semantics.md:373; crates/sharp/docs/write-time-mergeability.md:240-241
  - crates/sharp/docs/engineering-plan.md:111-120; crates/sharp/docs/v1-plan.md:84
- **Impact:** Docs say v1 has a gated landing operation and CAS ref updates so concurrent operations do not lose writes. In code the gate and ref advancement are disconnected: commit::commit advances a branch with no compile check and no CAS, outside a transaction. Two concurrent commits on one branch both succeed and the later silently overwrites the earlier tip; a crash can leave a commit with no ref or partial commit_paths. 'Squash-export' names a mechanism that does not exist.
- **Recommendation:** Code: route commit::commit through update_ref inside one transaction. Docs: branch-semantics.md:112-116 and :373 'v1 has no landing operation; merge_flow writes no commit and moves no ref; commit::commit advances heads with an unconditional set_ref.' write-time-mergeability.md:240-241 'as refs::update_ref already is (commit::commit uses the non-CAS set_ref)'. engineering-plan.md §3.4: add a status line with the same facts.

### review-docs-026 · MEDIUM · STALE · owner: architecture

- **Requirement:** `crates/sharp/docs/episodes.md:3-230`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/episode.rs:6 (names episodes.md as the module's canonical doc)
  - crates/sharp/src/episode.rs:72-742 (in-process Rust library over PgPool; no HTTP server, replay, inline-vs-CAS routing or 64 KB cap)
  - docs/engineering-strategy.md:50 (the retired TypeScript layer is deleted)
  - no @sharp/episodes, openEpisode or appendArtifact outside crates/sharp/docs
  - crates/sharp/docs/episodes.md:179 (POST /repos/:repo/query and sharp query do not exist)
  - crates/sharp/docs/agent-harness-integration.md:96-150 (where the Rust API is actually documented)
- **Impact:** The canonical episodes doc for the Rust module documents only a deleted TypeScript client and HTTP server. A harness author following it builds against an API that does not exist, and a maintainer following episode.rs:6 edits the wrong doc.
- **Recommendation:** Rewrite episodes.md around the Rust surface: keep the overview and the three analytics questions; replace Installation/API/Inline-vs-CAS/Complete Example with the Rust functions (open_with_provenance, add_artifact_inline, add_artifact, finish_with_status, link_episodes, list_artifacts, list_filtered, redact) or link agent-harness-integration.md §4; drop the query passthrough; move TS material to a short 'Retired TypeScript prototype' note. Change episode.rs:6 to cite agent-harness-integration.md §4 (API) and episodes.md (concepts).
- **Related (prior 20260701 review):** review-docs-010

### review-docs-027 · MEDIUM · GAP_IMPL · owner: code

- **Requirement:** `crates/sharp/docs/agent-harness-integration.md:82-90`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/episode.rs:19-27 (Episode carries id, repo_id, title, state, timestamps, metadata only)
  - crates/sharp/src/episode.rs:684-701 (list_filtered filters by model_id/status/parent_commit/promoted_commit but returns no provenance)
  - crates/sharp/src/episode.rs:397-466 (open_with_provenance and finish_with_status return the same provenance-free Episode)
  - no function reads sharp.episode_relations
  - crates/sharp/docs/episodes.md:185-191 (failed siblings, success rate by harness_version)
- **Impact:** The documented replay recipe cannot run through the library: no call returns parent_commit, agent_identity, tool_versions, model_id, harness_version, status or promoted_commit. The failed-siblings and success-rate analytics have no API path.
- **Recommendation:** Code: return provenance fields from find/list_filtered (or a ProvenancedEpisode) and add list_relations(episode_id). Docs until then: agent-harness-integration.md §3 'provenance is write-only through the library; read it with SQL against sharp.episodes'.

### review-docs-030 · MEDIUM · TEST_MISSING · owner: tests

- **Requirement:** `crates/sharp/docs/agent-harness-integration.md:66-80,135-157`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/episode.rs:744-780 (only string round-trip unit tests for the complete model)
  - crates/sharp/tests/integration.rs:355-430 (generic open/append/finish/list_open only; nothing calls open_with_provenance, add_artifact, link_episodes, redact or list_filtered)
- **Impact:** Every behaviour the doc specifies for the complete episode model (seq from 1, CAS/inline XOR, idempotent links, transactional redact, Started rejected) is unverified, even by an #[ignore]d test.
- **Recommendation:** Add a DB-backed test that opens with provenance, appends inline and CAS artifacts (seq 1,2; XOR), links twice (one row), redacts (audit row), finishes and filters. Note it will not run in forgectl CI until sharp's silent skips are removed.

### review-docs-032 · MEDIUM · INCONSISTENT · owner: architecture

- **Requirement:** `crates/sharp/docs/whitepaper.md:342-346`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/git_canonical.rs:8-14,153-156 (SHA-1 ids via sha1dc; collision payloads refused)
  - crates/sharp/Cargo.toml:30-37 (gix-hash with collision-detecting SHA-1; no sha1 crate)
  - crates/sharp/docs/git-interop.md:132-134 (SHA-1DC everywhere, no bypass)
- **Impact:** Whitepaper §4.4 says v1 uses the standard sha1 crate and defers SHA-1DC. git-interop.md and the code say SHA-1DC is shipped with no bypass. Two canonical docs disagree on a security property of import; the code matches git-interop.md.
- **Recommendation:** Replace the whitepaper sentence with: 'v1 computes every SHA-1 id with sha1dc through gix-hash and refuses colliding payloads (git-interop.md, SHA-1DC).'

### review-docs-033 · MEDIUM · STALE · owner: architecture

- **Requirement:** `crates/sharp/docs/git-interop.md:9-17,62-81,107`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/git_interop.rs:435-439 (import_git_repo takes a local git dir; no URL, no git clone --mirror, no git subprocess)
  - crates/sharp/src/git_interop.rs:768-858 (export_git_repo writes a local bare repo; no git push)
  - crates/sharp/src/git_interop.rs:672 (linear_history); GitObjectStore::open/objects; write_loose_object
  - crates/sharp/Cargo.toml:9-11 (no binary: no sharp git import/export, no export-flatten)
  - crates/sharp/docs/whitepaper.md:331-341 (already describes local-path behaviour correctly)
- **Impact:** git-interop.md is written as a reference for `sharp git import <url>`, `sharp git export <branch> <url>` and `sharp export-flatten`, which shell out to git clone --mirror and git push. None exists; the real surface is library functions over local directories. A reader tries a nonexistent CLI and expects URL input.
- **Recommendation:** Add an 'API' section listing import_git_repo(pool, repo_id, path), export_git_repo(pool, repo_id, branch_ref, dest), linear_history, GitObjectStore::open/objects and write_loose_object with their inputs. Move clone/push, URL forms and export-flatten under 'Target CLI (not built)'. Delete the git clone --mirror claim.

### review-docs-034 · MEDIUM · GAP_IMPL · owner: code

- **Requirement:** `crates/sharp/docs/git-interop.md:52-56`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/git_interop.rs:554-584 (mirror_refs_dir walks every file under refs/ with no namespace filter)
  - crates/sharp/src/git_interop.rs:587-608 (mirror_packed_refs imports every packed ref)
  - crates/sharp/src/git_interop.rs:88-89,580,606 (warnings are per-ref write errors only; no gitlink or LFS pointer detection)
- **Impact:** The doc promises refs/notes, refs/replace and forge PR refs are not imported, and that import warns on submodules and LFS. The code imports all of them and never warns. A mirror of a GitHub repo pulls in every refs/pull/* ref, and LFS pointer blobs land silently.
- **Recommendation:** Code: add a namespace allow-list (refs/heads/, refs/tags/, HEAD) and gitlink/LFS-pointer warnings to ImportResult.warnings. Or change the doc rows to: 'All refs under refs/ and packed-refs are mirrored. No submodule or LFS warning is emitted.'

### review-docs-035 · MEDIUM · STALE · owner: architecture

- **Requirement:** `crates/sharp/docs/whitepaper.md:337-340`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/git_interop.rs:768-812 (export resolves the branch in sharp.git_refs and reads only sharp.git_objects)
  - crates/sharp/src/commit.rs:71; crates/sharp/src/refs.rs:237 (native commits and refs live in sharp.objects/sharp.refs, which export never reads)
  - crates/sharp/docs/comparison-to-anthropic-scion.md:29,59,82 ('a repo can come in and, if linear, go back out')
  - crates/sharp/docs/snapshots-vs-patches.md:176-177 ('Git export is cheap by construction')
- **Impact:** Export can only re-emit objects that were imported from Git. Work authored natively in Sharp (commits, projections, merges) cannot be exported at all, linear or not. The docs present export as the path for Sharp-produced work to reach a Git remote, and the Scion comparison attributes the limit only to merge commits.
- **Recommendation:** whitepaper.md §4.4: add 'Export re-emits objects held in sharp.git_objects, that is, imported Git history. Native Sharp commits are JSON payloads in sharp.objects and are not exportable today [design target].' Scion comparison table, §5 item 5 and §7: 'export of imported Git objects only, linear branches only'. snapshots-vs-patches.md §5: mark 'cheap by construction' as a design property.

### review-docs-037 · MEDIUM · GAP_IMPL · owner: architecture

- **Requirement:** `crates/sharp/docs/hooks.md:3-153`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/hooks.rs:27-33 (five HookEvent variants, no PreReceive; only PreMerge has a call site)
  - crates/sf-db/seed/schema.sql (no repo_hooks table); no SHARP_HOOK_TIMEOUT_MS read in crates/ (timeout hardcoded at tier1.rs:418, hooks.rs:276)
  - crates/sharp (no examples/hooks/; tsc-noemit.ts and cargo-check.ts exist nowhere)
  - crates/sharp/src/tier1.rs:409-417 (stdin payload is {event, workspaceRoot} only)
  - no .sharp/MERGE_DILEMMA.json writer; no sharp commit/push/merge CLI; no lane runners
- **Impact:** hooks.md reads as a present-tense reference. A reader creates pre-commit or pre-push hooks that never run, sets SHARP_HOOK_TIMEOUT_MS to no effect, symlinks nonexistent examples and looks for a MERGE_DILEMMA.json that is never written. hooks-guide.md corrects most of this, but defers to hooks.md as the reference.
- **Recommendation:** Add a status banner to hooks.md: 'Design reference from the retired TypeScript prototype. Implemented today: pre-merge discovery and execution only (src/hooks.rs), fixed 60 s timeout, {event, workspaceRoot} payload. See hooks-guide.md §7.' Mark non-pre-merge rows [design target]; delete the examples/hooks symlink instructions or inline hooks-guide.md §5 examples; tag repo_hooks, SHARP_HOOK_TIMEOUT_MS, MERGE_DILEMMA.json and lane runners [design target].

### review-docs-038 · MEDIUM · GAP_IMPL · owner: code

- **Requirement:** `crates/sharp/docs/hooks.md:107`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/hooks.rs:151-157 (tokio::process::Command without kill_on_drop(true))
  - crates/sharp/src/hooks.rs:183-186,217-218 (on timeout the future owning the Child is dropped; comment says this kills it)
  - tokio 1.x process docs (a spawned process keeps running after its Child is dropped unless kill_on_drop is set)
  - crates/sharp/src/tier1.rs:407-420 (hook cwd tempdir is deleted while an orphaned hook may still run in it)
  - crates/sharp/docs/hooks-guide.md:91-92,248-249
- **Impact:** A timed-out hook keeps running after Sharp has reported a veto, holding CPU and locks (for example cargo's target-dir lock) and possibly writing side effects. Docs and the source comment promise it is killed.
- **Recommendation:** Code: add .kill_on_drop(true) at hooks.rs:151 or call start_kill() on timeout; add a test with a sleeping hook asserting the process is gone. Keep 'killed' in hooks.md:107 and hooks-guide.md:91-92 only after the fix; fix the comment at hooks.rs:218.

### review-docs-039 · MEDIUM · STALE · owner: architecture

- **Requirement:** `crates/sharp/docs/comparison-jujutsu.md:27-107`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/lib.rs:1-75 (no HTTP server or query passthrough)
  - crates/sharp/src/semantic_merge.rs:603 (markers are emitted; contradicts 'never emits conflict markers' at line 27)
  - crates/sharp/docs/whitepaper.md:292-296 (promotion CAS not implemented; contradicts 'landing is a no-op CAS promotion' at line 45)
  - crates/sharp/src/episode.rs:436-460 (promoted_commit optional, caller-set; line 72)
  - crates/sf-db/seed/schema.sql:966-1449 (no sharp_ancestors/sharp_dilemmas/sharp_siblings/sharp_touches functions, no operations or change_id tables)
  - crates/sharp/docs/jj-adoption.md:151-157,176 ('Sharp ships the revset primitives as named SQL functions'; 'library + HTTP API plus query passthrough')
- **Impact:** comparison-jujutsu.md and jj-adoption.md state unbuilt features as present fact: an HTTP API, a query passthrough, CAS promotion on landing, no conflict markers, and revset SQL functions. Readers treat these as Sharp's current capabilities when comparing tools.
- **Recommendation:** Mark HTTP API, query passthrough, landing-as-CAS, revset SQL functions and operation rows [design target]. comparison-jujutsu.md:27 scope 'no markers' to tier1_merge. jj-adoption.md §8: 'Sharp ships' -> 'Sharp will ship'; remove 'HTTP API' from the CLI bullet.

### review-docs-040 · MEDIUM · INCONSISTENT · owner: architecture

- **Requirement:** `crates/sharp/docs/whitepaper.md:223-276`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/merge_flow.rs:122-200 (run_merge_flow calls semantic_merge_rust only; no tier1_merge, oracle or hooks; no commit, no ref move)
  - crates/sharp/src/semantic_merge.rs:261-286,480,603 (falls back to three_way_merge, which emits <<<<<<< markers; a non-.rs file with markers passes cargo check)
  - crates/sharp/src/tier1.rs:128-294 (tier1_merge: classification, oracle, Tier-3, hooks; no cargo check; reached only from tests/scenarios.rs:287 and unit tests)
  - crates/sharp/src/tier1.rs:256-290 (oracle runs before the hook gate)
  - crates/sharp/src/tier1.rs:112-116 (oracle_branches is caller-supplied; nothing enumerates refs)
  - crates/sharp/src/semantic_merge_ts.rs:26 ('no cargo check compile gate here'); crates/sharp/ts-bridge/tsserver-bridge.ts:265 (single-file host, no diagnostics call)
  - crates/sharp/docs/engineering-plan.md:308-351 (§7a hooks before Tier 2; oracle enumerates refs/heads; pre-receive)
  - crates/sharp/docs/v1-plan.md:36 (TS verification via getSemanticDiagnostics)
- **Impact:** Whitepaper §4.1 and engineering-plan §7 describe one three-tier pipeline with oracle, hooks, compile gate and no markers, then name merge_flow as production. The production path (merge_flow, used by sf-loop) has the compile gate only and can return success with markers in non-Rust files; the full ladder is test-only and has no compile gate. Tier ordering, oracle discovery and TypeScript verification also differ. A harness author assumes guarantees the entry point does not give.
- **Recommendation:** whitepaper.md §4.1 and engineering-plan.md §7: describe two paths. 'tier1_merge (src/tier1.rs) runs classification, rename redirection, oracle over caller-supplied branches, Tier-3 modify/delete and then the hook veto, never emits markers, and does not run cargo check; only tests call it. semantic_merge_rust, used by merge_flow and sf-loop, runs the compile gate but falls back to a three-way text merge that can emit markers. semantic_merge_ts propagates renames with a single-file host and has no compile gate.' Fix the §7a ordering text, or file a code feature to unify the paths.
- **Related (prior 20260701 review):** review-docs-011

### review-docs-041 · MEDIUM · INCONSISTENT · owner: architecture

- **Requirement:** `crates/sharp/docs/storage-substrate.md:43-46,99-124`
- **Confidence:** medium (observed)
- **Evidence:**
  - crates/sharp/src/object.rs:59,148; crates/sharp/src/refs.rs:237; crates/sharp/src/repo.rs:32; crates/sharp/src/episode.rs:72 (every storage function takes &sqlx::PgPool; no store trait)
  - crates/sharp/src/projections.rs:389-416 (projection recompute writes commit_metadata and commit_paths directly, bypassing commit.rs)
  - crates/sf-db/seed/schema.sql:1437-1452 (projection staleness is a plpgsql trigger on sharp.refs)
- **Impact:** The doc says the store sits behind a module boundary and SQL is storage and selection only. In code the seam is Postgres-typed at every call, projections write commit tables directly, and staleness is logic inside Postgres. A second substrate would have to reimplement the trigger and every PgPool signature.
- **Recommendation:** State the current seam in storage-substrate.md §1: 'Today the seam is the modules object/refs/commit/episode/projections, each taking &PgPool; projection staleness is a Postgres trigger.' List the work a contract needs: a store trait, routing projections.rs writes through commit.rs, and a staleness hook outside SQL.

### review-docs-042 · MEDIUM · INCONSISTENT · owner: decision

- **Requirement:** `crates/sharp/docs/v1-plan.md:9`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/object.rs:59-99 (store = raw-bytes SHA-256; store_canonical = header-prefixed SHA-256; both in sharp.objects)
  - crates/sharp/src/workspace.rs:13-46 ('native sharp objects stay SHA-256')
  - crates/sharp/src/commit.rs:63-71 (native commits are JSON single-parent payloads, not Git commit bytes)
  - crates/sharp/src/episode.rs:516; crates/sharp/src/projections.rs:372,385 (raw-bytes ids)
  - crates/sharp/src/git_interop.rs:1-12,1048 (imported objects in sharp.git_objects keyed by SHA-1; SHA-256 repos refused)
  - crates/sf-db/seed/schema.sql:974-977,1713-1730 (column comment 'raw bytes'; objects.algo defaults to 'sha1' though no writer emits it)
  - crates/sharp/docs/engineering-plan.md:90-92,113-120
  - crates/sharp/docs/whitepaper.md:342-343 ('Sharp's object IDs are Git's object IDs'), :310-313 (episode payloads dedupe with blobs)
  - crates/sharp/docs/snapshots-vs-patches.md:200-202
  - crates/sharp/docs/comparison-jujutsu.md:15,98
  - crates/sharp/docs/comparison-to-anthropic-scion.md:24,60
- **Impact:** The plans, whitepaper and jj comparison say native object ids are Git's ids (SHA-1 default), so import/export is byte-identical by construction. The code keeps two SHA-256 id schemes in one table plus a separate SHA-1 Git store, and native commits are not Git objects. Identical bytes get two ids, so episode payloads do not dedupe against working-tree blobs. The Scion comparison names only one scheme. A reader planning interop or a security posture gets it wrong.
- **Recommendation:** Record the native hash and commit model as an owner decision (see Unresolved decisions). Then state in v1-plan.md §1, engineering-plan.md §3.2/§3.4, whitepaper.md §4.3-§4.4, snapshots-vs-patches.md §5, comparison-jujutsu.md and the Scion Hash row: 'Native objects are SHA-256 in two forms: working-tree blobs and trees use the header-prefixed digest (workspace.rs); commits, episode payloads and projection objects use the raw-bytes digest (object::store). Native commits are JSON single-parent records. Imported Git objects keep SHA-1 in sharp.git_objects.' Fix the objects.algo default or note it.
- **Related (prior 20260701 review):** review-docs-008

### review-docs-046 · MEDIUM · GAP_DOC · owner: architecture

- **Requirement:** `crates/sharp/src/runtime_signal.rs:1-266`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/runtime_signal.rs:44-56,132-216,219-291 (SignalKind, record, query_by_deployment, query_by_episode)
  - crates/sf-db/seed/schema.sql:1180-1205,1455-1508 (table and workspace_id scoping)
  - crates/nexum/src/runtime_signal_projection.rs:1-12; crates/sf-db/src/runtime_signal.rs:1-25 (two consumers)
  - crates/sharp/src/runtime_signal.rs:33 (header cites docs/architecture.md §Daemon Lifecycle, which never mentions runtime signals; architecture.md:438-547)
  - crates/sharp/docs/agent-harness-integration.md:231-234 (one sentence)
- **Impact:** Runtime signal capture is a public seam with two cross-crate consumers, but no Sharp doc states its contract: SignalKind values, workspace_id tenancy, record's episode check and best-effort mirror, query ordering, or the table shape other crates query. The source back-link points at an unrelated section.
- **Recommendation:** Add a 'Runtime signals' section to agent-harness-integration.md (after §5) covering SignalKind values, record/query signatures, tenancy, mirror semantics and the two consumers; add a runtime_signals subsection to postgres-storage-plugin.md §3; point runtime_signal.rs's header at both.

### review-docs-049 · MEDIUM · INCONSISTENT · owner: architecture

- **Requirement:** `crates/sharp/docs/hooks-guide.md:17-22`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/semantic_merge.rs:160,306 (spawns rust-analyzer; runs cargo check inside the merge)
  - crates/sharp/src/cargo_check.rs:3-5
  - crates/sharp/src/semantic_merge_ts.rs:1-9 (spawns the tsserver-bridge subprocess)
  - crates/sharp/docs/hooks.md:5 ('intrinsic-only ... does not shell out to language toolchains')
- **Impact:** hooks-guide.md says the merge engine never shells out to a toolchain and will happily produce a non-compiling tree. The Rust production path spawns rust-analyzer and refuses on cargo check. The statement holds only for tier1_merge. A reader concludes the compile gate does not exist.
- **Recommendation:** hooks-guide.md §1: 'tier1_merge is toolchain-free; the Rust path semantic_merge_rust consults rust-analyzer and gates on cargo check; the TypeScript path consults tsserver with no compile gate. Hooks add project-specific checks on top.' Same rewrite for hooks.md:5.

### review-docs-053 · MEDIUM · GAP_DOC · owner: architecture

- **Requirement:** `crates/sharp/src/semantic_merge_ts.rs:26-29`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/semantic_merge_ts.rs:205-216 (only test is #[ignore]d; no caller in tier1, merge_flow or any crate)
  - crates/sharp/src/tsserver_bridge_client.rs:136-160,415-416 (bun else node; script discovery; 30 s timeout)
  - crates/sharp/ts-bridge/package.json:5-8
  - crates/sharp/docs/whitepaper.md:236-239
  - docs/technical-requirements.md:124 ('TS/Rust semantic merge with compile gate')
- **Impact:** The TypeScript merge path and ts-bridge are documented only in code and the uncommitted Scion comparison. Nothing describes the runtime choice, script discovery, install step, timeout, protocol, or the absence of a compile gate. technical-requirements.md:124 claims a TS compile gate that does not exist, and the path has no caller.
- **Recommendation:** Add a 'TypeScript path (tsserver-bridge)' subsection to docs/architecture.md next to 'rust-analyzer subprocess protocol' covering runtime and script discovery, install, protocol, timeout and 'no compile gate; not wired into tier1 or merge_flow'. Add 'not wired' to whitepaper.md §4.1. Change technical-requirements.md:124 to 'Rust semantic merge with compile gate; TS rename propagation without a compile gate'.

### review-docs-054 · MEDIUM · INCONSISTENT · owner: architecture

- **Requirement:** `crates/sharp/docs/merge-conflict-taxonomy.md:729`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/tier1.rs:204-210,252-253 (both-sides-modified-incompatibly returns MergeOutcome::Unhandled)
  - crates/sharp/src/tier1.rs:666-673 (test both_modified_incompatibly_is_unhandled)
  - crates/sharp/src/tier1.rs:236,272,440-450 (Dilemma only for modify/delete, oracle tie, hook veto)
  - crates/sharp/tests/scenarios.rs:73-82,287-298,316-333 (Outcome::parse has no 'escalate'; scenario lane yields Conflict or CleanWrong for Unhandled)
  - crates/sharp/docs/merge-conflict-taxonomy.md:769,1088-1097,1102,1174-1185
- **Impact:** Section C says Sharp escalates legitimate conflicts as a structured dilemma, and its fixture recipe sets expected_sharp_outcome: dilemma. The engine emits Dilemma only for modify/delete, oracle ties and hook vetoes. D10's 'escalate' is not a value Outcome::parse accepts (it panics). A fixture author following the recipe writes scenarios that fail by design.
- **Recommendation:** Add 'What the engine emits today' under Section C: only C3-shaped (modify/delete) inputs reach dilemma; other same-region divergence is Unhandled in tier1 and conflict in the scenario lane. Mark C1, C2 and C4-C9 expected outcomes 'dilemma [design target]'. Replace D10 'escalate' with dilemma or conflict.

### review-docs-056 · MEDIUM · GAP_IMPL · owner: code

- **Requirement:** `crates/sharp/docs/hooks-guide.md:39-48`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/tier1.rs:287-292 (the hook gate lives only in tier1_merge)
  - crates/sharp/tests/scenarios.rs:287 (only non-unit caller of tier1_merge; Tier1Options::default() so workspace_root=None and the gate is skipped)
  - crates/sharp/src/merge_flow.rs:132; crates/sf-loop/src/steps/code_change_proposal.rs:213 (production path calls semantic_merge_rust, which never runs hooks)
  - crates/sharp/src/semantic_merge_ts.rs:26-29 (no gate and no hooks)
  - crates/sharp/docs/hooks.md:5,117
  - crates/sharp/docs/comparison-to-anthropic-scion.md:31,52,92 (lists hooks as part of the verification gate)
- **Impact:** A user who installs .sharp/hooks/pre-merge/* following hooks.md or hooks-guide.md gets no effect on any real merge path. TypeScript merges have neither a compile gate nor hooks, so nothing verifies them. The Scion comparison counts hooks as a live safety net.
- **Recommendation:** hooks-guide.md:39: 'Only PreMerge is implemented, and only inside tier1::tier1_merge when Tier1Options.workspace_root is Some. No production path calls tier1_merge: run_merge_flow and semantic_merge_ts never run hooks.' Add the same sentence to a hooks.md status banner and the Scion comparison. Then wire the hook gate into run_merge_flow, or record that hooks are dormant (see Unresolved decisions).

### review-docs-060 · MEDIUM · TEST_MISSING · owner: tests

- **Requirement:** `crates/sharp/docs/projections.md:27-39`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/tests/ (no test calls register_projection, get_projection, recompute_projection or exercises sharp.mark_projections_stale)
  - crates/sharp/src/projections.rs:569-626 (unit tests cover status round-trip, combine_text and has_conflict only)
  - scripts/rust-test-seam-filter.txt:23 (selected sharp DB tests touch no projection)
- **Impact:** Nothing verifies the documented projection lifecycle (trigger-driven staleness, lazy recompute, clean/dilemma/error). This is how the unreachable dilemma path and the commit-id collision went unnoticed.
- **Recommendation:** Add a DB test that registers a projection, advances the target with an edit to a shared path and to a new path, recomputes twice, and asserts the stale trigger, the status and the materialized content. Note in projections.md that the lifecycle has no integration test today.

### review-docs-061 · MEDIUM · STALE · owner: tests

- **Requirement:** `crates/sharp/docs/merge-conflict-taxonomy.md:88`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/tests/scenarios.rs:135-141 (loader reads only <category>/rust/)
  - crates/sharp/tests/scenarios.rs:385-391 (asserts exactly 12 Rust scenarios)
  - crates/sharp/tests/scenarios/ (no ts/ subdirectory)
  - crates/sharp/docs/merge-conflict-taxonomy.md:89,126,161-162,205,253,420-422,454,483,527,807,954,1050,1066,1113-1138
- **Impact:** Every TypeScript fixture citation (11 paths such as reorder/ts/parallel_export_additions) names a directory that does not exist. Coverage verdicts resting on them are false: A3b and B2a are COVERED with no scenario; A1 claims 4 scenarios (2 exist); B1 claims 4 (1 exists). The backlog asks for 14 new ts/ fixtures that the Rust harness would never load.
- **Recommendation:** Remove every _/ts/_ citation or mark it 'retired TS corpus, not present'. Recompute the Coverage Summary Table from crates/sharp/tests/scenarios (A1 COVERED with 2; A3b MISSING; B1 COVERED with 1; B2a MISSING). Drop the ts/ backlog items or state that a TS lane must be built first.

### review-docs-062 · MEDIUM · STALE · owner: tests

- **Requirement:** `crates/sharp/docs/test-plan.md:26-312`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/tests/scenarios.rs:276-333 (single in-process Sharp lane; no git lane, server, Postgres or differential report)
  - crates/sharp/tests/scenarios.rs:89-105 (validator read but dead_code; no fixture has expected/, validator.ts or branch_c/)
  - crates/sharp/tests/scenarios.rs:381-391 (asserts exactly 12 scenarios; doc targets >=40)
  - crates/sharp/tests/ (no harness/, run-tests.sh or _failures/)
  - crates/sharp/tests/scenarios.rs:329-330 (MergeRefused classified CleanWrong; test-plan.md:143 defines clean_wrong differently)
  - crates/sharp/docs/test-plan.md:17 (cites README §11.3; crates/sharp has no README), :215-217 (superfield/template, meta-pg-container-harness: absent)
- **Impact:** A contributor following test-plan.md looks for a Python harness, run-tests.sh and a git lane that do not exist, and misreads outcomes because the Rust runner maps 'compile gate refused' to clean_wrong.
- **Recommendation:** Add a status note: 'Implemented today: crates/sharp/tests/scenarios.rs, a single-lane Rust runner over 12 Rust fixtures; no git lane, no TypeScript fixtures, no expected/ or validator, no report.' Rewrite §12 Repository Layout to tests/scenarios.rs and tests/scenarios/<category>/rust/<name>/. In §6 document the MergeRefused -> clean_wrong mapping. Remove the README §11.3 and superfield/template references.
- **Related (prior 20260701 review):** review-docs-012

### review-docs-064 · MEDIUM · STALE · owner: tests

- **Requirement:** `crates/sharp/docs/merge-conflict-taxonomy.md:1150-1155`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/tests/scenarios.rs:316-333 (clean merge that passes cargo check is CleanOk regardless of content)
  - crates/sharp/tests/scenarios.rs:96-101 (validator unused)
  - crates/sharp/tests/scenarios.rs:385-391,400-418 (hard-coded count of 12; scenario_test! registration)
  - crates/sharp/docs/merge-conflict-taxonomy.md:1165-1170,1180-1181
- **Impact:** The fixture recipes tell authors to write expected/ and rely on a validator. The Rust harness reads neither, so a wrong-but-compiling merge passes. The recipes also omit the two steps every fixture needs: a scenario_test! entry and bumping the loader count.
- **Recommendation:** State in 'Designing Fixtures for Each Category' that the Rust lane checks only 'no conflict markers + cargo check passes', that expected/ and validator are unused, and add the two registration steps. Or file a feature to implement expected/ tree comparison.

### review-docs-002 · LOW · GAP_IMPL · owner: product

- **Requirement:** `crates/sharp/docs/agent-harness-integration.md:12-31`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sf-cli/src/agent.rs:47-91 (generic open/append/finish/list only)
  - crates/sharp/src/merge_flow.rs:127-182 (merge_result / merge_refused events on the generic model)
  - open_with_provenance, add_artifact*, finish_with_status, link_episodes, list_filtered, redact: zero callers outside crates/sharp/src
  - crates/sharp/tests/integration.rs:493-652 (only callers of runtime_signal::record)
  - crates/nexum/src/runtime_signal_projection.rs:4-6 (says signals are written by sharp::runtime_signal::record)
- **Impact:** No in-tree harness uses the complete episode model, and no producer writes runtime signals. Readers infer a working pipeline from prompts to promoted commits that does not exist.
- **Recommendation:** Add 'Consumers today' to agent-harness-integration.md §2: 'No in-tree harness uses the complete model. sf-cli and merge_flow use the generic model; runtime_signal::record has no production caller.' Fix the nexum comment to say no producer is wired yet.

### review-docs-003 · LOW · GAP_DOC · owner: operations

- **Requirement:** `crates/sharp/docs/server-operations.md:131-148`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sf-cli/src/lib.rs:186-240,356-370 (repo init|list, episode open|append|finish|list delegate to sharp)
  - crates/superfield/src/main.rs:36-40 (repo, episode, migrate subcommands)
  - crates/sf-serve/src (no Sharp route)
- **Impact:** The only operator surface Sharp has today is superfield repo, superfield episode and superfield migrate on DATABASE_URL. Neither server doc names them, so an operator has no documented way to create a repo or apply the schema.
- **Recommendation:** Add a 'Shipped operator surface' subsection to server-operations.md §4 listing those commands and DATABASE_URL, and state that sf-serve exposes no Sharp HTTP route.

### review-docs-005 · LOW · STALE · owner: architecture

- **Requirement:** `crates/sharp/docs/research.md:27,57,68`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sf-db/seed/schema.sql (no semantic-representation table; contradicts research.md:27 and snapshots-vs-patches.md:69)
  - crates/sf-db/seed/schema.sql:1005 (column is commit_sha; snapshots-vs-patches.md:70 says commit_id)
  - crates/sharp/src/episode.rs:321,331 (only a replay_of relation; no replay mechanism; research.md:57 says it is in v1)
  - crates/sharp/src/tier1.rs:69-100 (DilemmaPayload exists; research.md:68 says the shape is unspecified)
- **Impact:** research.md and snapshots-vs-patches.md say semantic representations are cached and replay is in v1, and call the dilemma shape unspecified when v1 ships one.
- **Recommendation:** research.md §3: 'Sharp will cache'. §6: 'v1 records replay_of links; the re-run mechanism is not built'. §7: 'v1 ships a path-and-candidate DilemmaPayload (tier1.rs); symbol-granular fields are open'. snapshots-vs-patches.md: mark semantic representations [design target]; commit_id -> commit_sha.

### review-docs-007 · LOW · GAP_DOC · owner: architecture

- **Requirement:** `crates/sharp/docs/monorepo-isolation.md:219-285,449-462`
- **Confidence:** medium (observed)
- **Evidence:**
  - crates/sf-db/seed/schema.sql:116-153 (forge.changes and forge.validation_runs exist)
  - crates/sf-db/src/change.rs:1-30 (Change lifecycle with a validation gate)
  - crates/sf-serve/src/routes/change.rs
- **Impact:** The proposal adds a Sharp 'change' with states and validation results while the monorepo already has a Change entity with a validation gate. It neither reuses nor distinguishes it, so two overlapping 'change' concepts are likely.
- **Recommendation:** Add a paragraph to §8.3 naming forge.changes / sf_db::change and stating whether a Sharp change is that entity, wraps it, or is separate, and why.

### review-docs-010 · LOW · INCONSISTENT · owner: data

- **Requirement:** `crates/sharp/docs/git-interop.md:34,136`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sf-db/seed/schema.sql:1129-1136 (git_objects has no algo column)
  - crates/sf-db/seed/schema.sql:1714-1724 (algo lives on sharp.objects only)
  - crates/sharp/src/git_interop.rs:525-540,1048 (import writes git_objects; SHA-256 loose objects refused)
- **Impact:** Line 136 says objectformat=sha256 repos use SHA-256 throughout and an algo column supports mixed repos. Line 34 says SHA-256 import is not built, and imported rows have no algo column. The doc contradicts itself and the schema.
- **Recommendation:** Replace line 136: 'SHA-256 Git repositories are refused on import. sharp.git_objects is SHA-1 only. The algo column exists only on sharp.objects, where native writes record sha256.'

### review-docs-012 · LOW · TEST_NOT_EXECUTED · owner: tests

- **Requirement:** `crates/sf-db/src/runtime_signal.rs:134-157`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sf-db/src/runtime_signal.rs:139-144 (#[ignore] and early return without DATABASE_URL)
  - crates/sf-loop/src/steps/intent_spec_inference.rs:251 (same seed insert)
  - crates/sf-db/seed/schema.sql:1052-1053,1317-1319 (repo_id and title NOT NULL; status CHECK excludes 'open')
- **Impact:** Both tests seed `INSERT INTO sharp.episodes (id, status) VALUES ($1, 'open')`, which fails on the live schema. They have never executed against it, so runtime-signal read paths have no working coverage.
- **Recommendation:** Seed episodes through sharp::episode::open (or include repo_id, title and a valid status), and make the sf-db test fail instead of returning when DATABASE_URL is absent.

### review-docs-017 · LOW · STALE · owner: architecture

- **Requirement:** `crates/sharp/docs/scale-limits.md:11-71`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/docs/engineering-plan.md (763 lines; 'line 783' does not exist; risk table :725-735; bench :685-693; observability §13 :657-662)
  - crates/sharp/docs/v1-plan.md:44 (thresholds live here, not engineering-plan §3)
  - crates/sharp/src/projections.rs:279,302,319,467; object.rs:59,148; episode.rs:684-688 (drifted code line cites)
  - crates/sf-db/seed/schema.sql:1334-1350 (inline cap concerns episode_typed_artifacts.inline JSONB, not migration 0002 'content TEXT')
- **Impact:** Line-number citations drifted. The conclusions hold but readers cannot follow the links.
- **Recommendation:** Replace line-number cites with section names (engineering-plan §14.3, §16, §13; v1-plan §3) and symbol names (projections::materialize_tree, object::load). Point the inline-cap row at sharp.episode_typed_artifacts.inline.

### review-docs-019 · LOW · STALE · owner: architecture

- **Requirement:** `crates/sharp/docs/write-time-mergeability.md:6-413`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/docs/whitepaper.md:121-555 (current headings: §2.1-2.2, §3.1-3.2, §4.1 merge, §4.2 projections, §4.3 episodes, §4.4 Git interop, §5, §6.1-6.8, §7; no §0, §2.3, §2.5, §2.6, §4.0, §5.1-5.5, §10.3; §6.3 'Read-set explosion', §6.5 'Complexity is relocated', §6.7 'Adoption path')
  - crates/sharp/docs/semantic-patches.md and branch-semantics.md (unnumbered headings; '§8 spikes', '§5 there' match nothing)
  - crates/sharp/docs/engineering-plan.md:398 (speculative merge is §7.6, not §7 or §6.7)
  - crates/sharp/docs/{v1-plan,engineering-plan,projections,comparison-jujutsu,comparison-merge-theories,snapshots-vs-patches,research,jj-adoption,postgres-storage-plugin,storage-substrate,git-interop,episodes,server-operations,comparison-to-anthropic-scion}.md (stale § references)
  - crates/sharp/src/hooks.rs:4; projections.rs:28; git_interop.rs:33,709; object.rs:34; tier1.rs:68; oracle.rs:7; workspace.rs:334 (source § references)
  - crates/sf-db/seed/schema.sql:1694,1729 (seed comments cite whitepaper §4.0/§4.1)
- **Impact:** The whitepaper was renumbered. Most § cross-references in 14 docs, eight source headers and the seed now land on unrelated sections or none (for example 'whitepaper §6.7' lands on Adoption path, not projections). postgres-storage-plugin.md rests its normative authority on whitepaper field tables that no longer exist.
- **Recommendation:** Replace every '§N' with the target heading name in quotes, the convention branch-semantics.md already uses. Map: speculative merge/projections -> whitepaper §4.2 and engineering-plan §7.6; three-tier merge, verification gate, dilemma, hooks -> §4.1; episodes -> §4.3; Git interop and object ids -> §4.4; storage boundary -> storage-substrate.md itself. Remove the 'whitepaper field tables are normative' clause in postgres-storage-plugin.md. Fix source and seed comments in the same change. Renumber research.md so §10 follows §9.

### review-docs-020 · LOW · STALE · owner: architecture

- **Requirement:** `crates/sharp/docs/comparison-merge-theories.md:225-241`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/docs/whitepaper.md:245-266 (Tier 2 is oracle scoring; verification is a gate, not a tier)
  - crates/sharp/tests, crates/sharp/src (no order-independence or associativity test)
- **Impact:** Tier numbering contradicts the whitepaper ('Tier 2 intrinsic verification'), and the patch-law test obligations have no tests and no label saying so.
- **Recommendation:** Rename 'Tier 2 intrinsic verification' to 'the verification gate'. Add '[design target: no such tests exist yet]' after the order-independence and associativity obligations.

### review-docs-021 · LOW · INCONSISTENT · owner: architecture

- **Requirement:** `crates/sharp/docs/comparison-to-anthropic-scion.md:56,99`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/docs/whitepaper.md:489 (§6.5 is 'Complexity is relocated'; no marker claim)
  - crates/sharp/docs/whitepaper.md:25-26,233 ('no markers' is scoped to the Tier-1 driver)
  - crates/sharp/src/tier1.rs:128-294 (tier1_merge never emits markers)
  - crates/sharp/src/semantic_merge.rs:603 (markers come from semantic_merge_rust)
- **Impact:** Wrong section reference, and the claim is attributed too broadly. The whitepaper's no-marker statement is about tier1_merge, which holds. The real gap is that the production path is not tier1.
- **Recommendation:** Change '(§6.5)' to '(Abstract and §4.1)'. Item 2: 'The whitepaper scopes "no markers" to the Tier-1 driver, which holds. merge_flow uses semantic_merge_rust, whose three_way_merge fallback emits markers.' Same fix for open question 4.

### review-docs-022 · LOW · STALE_HEADER · owner: code

- **Requirement:** `crates/sharp/src/tier1.rs:4`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/ast_equivalence.rs:4; file_rename.rs:4; hooks.rs:3-4; oracle.rs:5; projections.rs:3; refs.rs:3; semantic_merge_ts.rs:12-13; workspace.rs:20-21,31; episode.rs:235 ('Ports sharp/apps/...' TS sources)
  - crates/sharp/tests/scenarios.rs:3-4 ('Rust port of sharp/tests/harness/')
  - crates/sharp/src/lib.rs:9-12; repo.rs:1; object.rs:1; commit.rs:1; git_interop.rs:1 (modules described by sharp init/add/commit/branch/git import CLI verbs)
  - crates/sharp/Cargo.toml:9-11 (no [[bin]])
- **Impact:** Module headers cite deleted TypeScript files as their source of truth ('matches the TS source of truth') and describe modules by CLI verbs that do not exist. A maintainer cannot follow these to the contract.
- **Recommendation:** Rewrite each 'Ports X' line to 'Originally ported from the retired TS prototype (not in this repository)' and name the Rust module or doc section that is now the source of truth. Describe modules by Rust entry point (repo::init, import_git_repo) and add '(library only; no CLI)' once in lib.rs.

### review-docs-023 · LOW · GAP_IMPL · owner: product

- **Requirement:** `crates/sharp/docs/v1-plan.md:79-102`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/cargo_check.rs:81; crates/sharp/src/merge_flow.rs:122-200 (no toolchain version recorded)
  - crates/sharp/Cargo.toml:9-11 (no CLI to surface submodule/LFS punts)
  - crates/sharp/src/episode.rs (no read scopes, no auth, no training export)
- **Impact:** v1-plan §7-§8 reproducibility and security commitments (record toolchain per merge, CLI import warnings, episode read scopes, opt-in training export) are unbuilt and not flagged.
- **Recommendation:** Mark each line 'not implemented', or move them to a 'v1 open commitments' list owned by the forgectl plan.

### review-docs-024 · LOW · STALE · owner: data

- **Requirement:** `crates/sharp/docs/episodes.md:183`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/commit.rs:52-104 (inserts caller-supplied (path, blob_sha); nothing walks a parent diff)
  - crates/sharp/src/projections.rs:269-290 (reads commit_paths as a full tree)
  - crates/sf-db/seed/schema.sql:1028-1030 (single-column indexes; no (repo_id, path))
  - crates/sharp/src/git_interop.rs (never writes commit_paths)
- **Impact:** 'All episodes that touched file X' returns nothing for imported history and depends on callers passing changed paths.
- **Recommendation:** Change to 'commit_paths rows are supplied by the caller of commit::commit (projections pass the full tree); git import writes none. Indexed separately on repo_id and path.'

### review-docs-028 · LOW · STALE_COMMENT · owner: code

- **Requirement:** `crates/sharp/src/episode.rs:90-91`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/episode.rs:110-130 (seq is a SELECT MAX then INSERT; concurrent appends fail on the unique constraint)
  - crates/sharp/src/tier1.rs:29 (says the pipeline uses hooks::run_pre_merge_hooks; it uses run_hook_gate at :398-458)
  - crates/sharp/src/hooks.rs:262-263 (calls run_pre_merge_hooks 'the entry point the merge engine calls'; only its tests call it)
- **Impact:** Comments misdescribe the call graph and the concurrency guarantee of episode append.
- **Recommendation:** episode.rs:90-91 -> 'seq is MAX(seq)+1, not reserved; concurrent appends can fail on the unique constraint'. tier1.rs:29 -> 'run_hook_gate (discover_hooks + run_hooks)'. hooks.rs:262-263 -> 'not called by tier1_merge, which converts a veto to a dilemma instead'.

### review-docs-029 · LOW · INCONSISTENT · owner: architecture

- **Requirement:** `crates/sharp/docs/agent-harness-integration.md:36,144-152,233-235`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/episode.rs:447-455 (finish_with_status has no state guard; a second call overwrites status, promoted_commit, finished_at)
  - crates/sf-db/seed/schema.sql:1054 (state CHECK allows 'abandoned'; finish_with_status(Abandoned) sets state='finished'; nothing sets 'abandoned')
- **Impact:** The doc lists only add_artifact* as unguarded. A double finish that rewrites provenance is silent, and the 'abandoned' state is unreachable through the library.
- **Recommendation:** §4: 'finish_with_status does not check state; a second call overwrites status and promoted_commit.' §2: 'state never becomes abandoned through the library.'

### review-docs-031 · LOW · GAP_DOC · owner: architecture

- **Requirement:** `crates/sharp/src/error.rs:9-99`
- **Confidence:** medium (observed)
- **Evidence:**
  - crates/sharp/src/error.rs:9-99 (SharpError variants)
  - crates/sharp/docs/agent-harness-integration.md:140-150 (only a few episode variants documented)
- **Impact:** SharpError is the one error type every caller matches on, and no doc lists the variants or which operation returns which or whether retry is meaningful.
- **Recommendation:** Add an Errors table to the new crates/sharp/README.md mapping each variant to its functions and retry meaning (RefCasFailed yes, MergeRefused no).

### review-docs-036 · LOW · INCONSISTENT · owner: code

- **Requirement:** `crates/sharp/docs/git-interop.md:70,100-101`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/git_interop.rs:796-800 ('For v1 we export every object stored for this repo': SELECT sha1 FROM sharp.git_objects WHERE repo_id = $1)
- **Impact:** The doc says export writes the objects of the named branch. The code writes every Git object of the repo, including other branches and tag objects. Content not on the exported branch leaks into an artifact a user may hand off.
- **Recommendation:** Code: restrict export to objects reachable from the tip. Or document: 'v1 export writes every Git object stored for the repo; only the branch ref and HEAD are written.'

### review-docs-043 · LOW · STALE · owner: operations

- **Requirement:** `crates/sharp/docs/server-operations.md:121-158`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/object.rs:59,106,148 (object::store/store_canonical/load; no object::put)
  - crates/sharp/docs/engineering-plan.md:242-266,398 (§6 has 6.1-6.3; speculative merge is §7.6)
  - crates/sharp/src/projections.rs (no advisory lock; pg_advisory appears only in crates/sf-db/src/migrate.rs:78)
  - ci/nexum-db-tests.sh:9 (the seed creates the vector extension, so plain postgres:16 is not enough)
- **Impact:** Mechanical drift: a wrong function name, a wrong section number, a hedged advisory-lock claim that is unwired, and a deployment checklist that omits the pgvector requirement of the seed.
- **Recommendation:** Rename object::put to object::store. Change 'engineering plan §6.7' to '§7.6' and state 'projection recompute is not single-flighted'. Add 'pgvector must be installed: the seed creates the vector extension' to §5.1.

### review-docs-047 · LOW · STALE_COMMENT · owner: code

- **Requirement:** `crates/sharp/src/runtime_signal.rs:132-134`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/runtime_signal.rs:167-182,194-201 (insert and mirror append are separate statements; `let _ =` discards every append error)
  - crates/sharp/docs/agent-harness-integration.md:233-235 ('EpisodeNotOpen is ignored')
- **Impact:** record's doc says the signal 'is persisted atomically and also appended to the episode event log'. The two writes are not atomic, and any mirror failure, not only EpisodeNotOpen, is silently dropped while record returns Ok.
- **Recommendation:** Doc: 'Inserts the signal row, then best-effort mirrors a runtime_signal event into the episode log; mirror failures of any kind are ignored; the signal row is the source of truth.' Same in agent-harness-integration.md §5. Or match only EpisodeNotOpen and propagate others.

### review-docs-048 · LOW · STALE_COMMENT · owner: code

- **Requirement:** `crates/sharp/src/rust_analyzer_client.rs:16-19`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/rust_analyzer_client.rs:382 (only textDocument/references is sent)
  - docs/architecture.md:356-361
  - crates/sharp/docs/engineering-plan.md:250 ('planned Phase 19.x', rename/callHierarchy/diagnostic)
- **Impact:** The module header says the client sends textDocument/rename, and engineering-plan.md calls the shipped rust-analyzer client future work using requests it never sends.
- **Recommendation:** Delete 'textDocument/rename (preparatory) and' from rust_analyzer_client.rs:18. engineering-plan.md:250: 'Implemented in src/rust_analyzer_client.rs; uses textDocument/references; callHierarchy and diagnostics are not used.'

### review-docs-052 · LOW · INCONSISTENT · owner: architecture

- **Requirement:** `crates/sharp/docs/merge-conflict-taxonomy.md:95`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/semantic_merge_ts.rs:26-29 (no tsc gate; contradicts line 95)
  - crates/sharp/src/ast_equivalence.rs:14-21 (comments are semantic; contradicts A7 recommendation at line 334)
  - crates/sharp/src/tier1.rs:236-246 (C3 payload is two labelled options, not 'both candidate trees' at line 812)
  - crates/sharp/docs/merge-conflict-taxonomy.md:1016 (tree-sitter is used only for Rust whitespace equivalence)
- **Impact:** Four claims about what Sharp does disagree with code: a tsc gate, comment-insensitive equivalence, candidate trees in dilemmas, and a tree-sitter symbol layer.
- **Recommendation:** Line 95: 'cargo check (Rust only; the TS path has no compile gate)'. Line 334: state that ast_equivalence treats comments as semantic, so A7 needs an owner decision. Line 1016: 'tree-sitter (Rust whitespace equivalence) and language-server rename data'. Line 812: 'two labelled candidate resolutions (keep_b_edited, apply_a_deletion)'.

### review-docs-055 · LOW · GAP_IMPL · owner: architecture

- **Requirement:** `crates/sharp/docs/semantic-patches.md:20-21`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/tier1.rs:256-265 (always one candidate)
  - crates/sharp/src/oracle.rs:151-153 (select_candidate returns None for fewer than two)
  - no caller sets Tier1Options.oracle_branches
- **Impact:** Tier-2 is a tested scoring function that never fires on any merge. Listing it as shipped overstates v1.
- **Recommendation:** Change to 'a Tier-2 oracle scoring function (oracle.rs), not yet reachable: Tier 1 emits one candidate'.

### review-docs-057 · LOW · INCONSISTENT · owner: architecture

- **Requirement:** `crates/sharp/docs/hooks-guide.md:243-253`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/tier1.rs:420-457 (run_hook_gate drops HookResult and stdout; only trimmed stderr reaches the reason)
  - crates/sharp/src/tier1.rs:111-117 (no skip-hooks option other than workspace_root=None; no API consumes a candidate id)
- **Impact:** Debugging advice points at stdout and a result struct a tier1_merge caller cannot see, and at a skip_hooks branch with no implementation.
- **Recommendation:** Change to 'only stderr reaches the dilemma reason; stdout is discarded' and 'skip_hooks is a label only; to bypass, call tier1_merge with workspace_root = None'.

### review-docs-058 · LOW · TEST_MISSING · owner: tests

- **Requirement:** `crates/sharp/docs/hooks-guide.md:98-118,236-253`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/tier1.rs:563-705 (unit tests never set Tier1Options.workspace_root)
  - crates/sharp/tests/scenarios.rs:287-292 (Tier1Options::default(); gate skipped)
  - crates/sharp/src/hooks.rs:364-399 (tests only the unused run_pre_merge_hooks path)
- **Impact:** The documented hook-veto-to-dilemma behaviour and the quoted dilemma reason are untested.
- **Recommendation:** Add a tier1 unit test with a tempdir workspace holding .sharp/hooks/pre-merge/fail (exit 1, stderr 'boom') asserting a Dilemma whose reason contains 'pre-merge hook vetoed' and 'boom', with candidates fix_and_retry and skip_hooks.

### review-docs-059 · LOW · MISSING_HEADER · owner: code

- **Requirement:** `crates/sharp/src/workspace.rs:1-31`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/workspace.rs:1-31 (no doc back-link)
  - crates/sharp/src/repo.rs:7; object.rs:7; commit.rs:8; refs.rs:16; tier1.rs:1-36; oracle.rs:1-20; semantic_merge.rs:1-30; merge_flow.rs:58 (link only to architecture.md)
  - crates/sharp/docs/client-architecture.md:108-131; crates/sharp/docs/whitepaper.md:223-276
- **Impact:** workspace.rs has no doc back-link. Fifteen modules never link the crates/sharp/docs section that describes them. The prior review fixed this only for projections, hooks, git_interop and episode.
- **Recommendation:** Add one 'Canonical doc:' line per module header: repo, object, commit, refs, workspace -> client-architecture.md §4; tier1, oracle, file_rename, ast_equivalence, cargo_check, semantic_merge, merge_flow -> whitepaper.md §4.1; rust_analyzer_client, tsserver_bridge_client, semantic_merge_ts -> the new TypeScript path subsection once written.
- **Related (prior 20260701 review):** review-docs-010

### review-docs-063 · LOW · STALE_COMMENT · owner: tests

- **Requirement:** `crates/sharp/tests/scenarios.rs:26-35`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/tests/scenarios.rs:281-297,431-440 (Dilemma via tier1_merge; delete_then_edit runs un-ignored)
  - crates/sharp/tests/scenarios.rs:59-61 (repeats 'engine does not emit Dilemma')
  - crates/sharp/tests/scenarios.rs:316-330 (expected/ never read)
  - crates/sharp/tests/scenarios/refactor/rust/struct_field_rename_with_usage/meta.yaml; trait_method_rename/meta.yaml; delete_edit/rust/delete_then_edit/meta.yaml (cite TS-era extractor and 'TS version of this fixture')
- **Impact:** The harness header contradicts the code below it about dilemma support and expected/ comparison; fixture notes credit deleted TypeScript code.
- **Recommendation:** scenarios.rs:26-27 -> 'expected/ is not compared yet'. Rewrite 32-35 and 59-61 to 'Dilemma is reached for modify/delete via tier1_merge'. Replace the meta.yaml notes with 'rename propagated via rust-analyzer references in semantic_merge_rust'.

### review-docs-065 · LOW · STALE · owner: tests

- **Requirement:** `crates/sharp/docs/merge-conflict-taxonomy.md:207`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/tests/scenarios/reorder/rust/parallel_enum_variant_additions/meta.yaml
  - crates/sharp/tests/scenarios/whitespace_only/rust/whitespace_vs_edit/meta.yaml
  - crates/sharp/tests/scenarios/import_merge/rust/parallel_use_additions_sorted/meta.yaml
  - crates/sharp/tests/scenarios/refactor/rust/struct_field_rename_with_usage/meta.yaml; trait_method_rename/meta.yaml
  - crates/sharp/docs/merge-conflict-taxonomy.md:577,1056,1114; crates/sharp/docs/test-plan.md:252
- **Impact:** Five existing Rust scenarios are absent from the taxonomy. A4b lists Rust enum variants as MISSING and the backlog asks for a fixture that already exists. Authors may duplicate fixtures.
- **Recommendation:** A4b: COVERED via reorder/rust/parallel_enum_variant_additions; delete backlog item 2. A5: add whitespace_only/rust/whitespace_vs_edit. B1: add the two refactor/rust rename scenarios. A3a: add import_merge/rust/parallel_use_additions_sorted. Add whitespace_only to the category vocabulary.

### review-docs-066 · LOW · STALE_COMMENT · owner: code

- **Requirement:** `crates/sharp/ts-bridge/tsserver-bridge.ts:22-30`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/ts-bridge/tsserver-bridge.ts:45-50,136,255 (fixed virtual file; file_path never read)
  - crates/sharp/src/tsserver_bridge_client.rs:24-44,264-270,300-306 (client never sends file_path)
- **Impact:** The bridge header documents a required file_path param the client never sends and the bridge never reads. The two protocol descriptions disagree.
- **Recommendation:** Delete file_path from the bridge header's params to match tsserver_bridge_client.rs:24-44.

### review-docs-067 · LOW · STALE_HEADER · owner: code

- **Requirement:** `crates/sharp/src/semantic_merge.rs:30`
- **Confidence:** high (observed)
- **Evidence:**
  - docs/architecture.md:315-381 (sections: Components, Merge algorithm (Tier-1), rust-analyzer subprocess protocol, Self-hosting gate; no 'Sharp subsystem' heading)
  - crates/sharp/src/ast_equivalence.rs:23; cargo_check.rs:15; file_rename.rs:16; hooks.rs:16; merge_flow.rs:58; oracle.rs:20; rust_analyzer_client.rs:47; semantic_merge_ts.rs:31; tier1.rs:36; tsserver_bridge_client.rs:74
  - crates/sharp/ts-bridge/tsserver-bridge.ts:67; crates/sharp/tests/scenarios.rs:46
- **Impact:** Twelve source files and one test cite '§architecture.md — Sharp subsystem (<topic>)'. No such heading exists, so the back-links resolve to nothing.
- **Recommendation:** Point each at a real heading: semantic_merge, cargo_check -> 'Sharp — Tier-1 Rust Semantic Merge § Merge algorithm (Tier-1)'; rust_analyzer_client -> '§ rust-analyzer subprocess protocol'; merge_flow -> '§ Self-hosting gate'; tier1, oracle, file_rename, ast_equivalence, hooks -> whitepaper.md §4.1; TS modules -> the new TypeScript path subsection.
- **Related (prior 20260701 review):** review-docs-010

### review-docs-068 · LOW · STALE · owner: architecture

- **Requirement:** `crates/sharp/docs/client-architecture.md:3-10`
- **Confidence:** high (observed)
- **Evidence:**
  - docs/engineering-strategy.md:50 (retired TypeScript layer deleted; packages/, orchestrator/, apps/, deprecated/ absent)
  - crates/sharp/docs/client-architecture.md:27-28,135-144,202-204,213-214 (deprecated/sharp-ts/apps/client/src/*.ts; 'served by TS prototype')
  - crates/sharp/docs/agent-harness-integration.md:91-94,270-273 (packages/episodes, deprecated/sharp-ts), :275-277 (stray empty fence)
  - crates/sharp/docs/projections.md:53 (deprecated routes-projections.ts; '<branch>__<target>' vs engineering-plan.md:436-439 ':branch--:target')
  - crates/sharp/docs/research.md:47 (apps/client/src/semantic/symbols.ts; real host is ts-bridge/tsserver-bridge.ts:265)
  - crates/sharp/docs/server-operations.md:16-18,74-76,106 (deprecated/sharp-ts paths)
  - crates/sharp/docs/engineering-plan.md:5 (TASKS-v1.md never authored; forgectl is the tracker), :248 (symbols.ts 'Already implemented')
- **Impact:** Docs whose substance is otherwise accurate send readers to a TypeScript prototype that is gone and imply an HTTP surface is served somewhere. Small cost per citation, but repeated across six docs.
- **Recommendation:** Remove every apps/, packages/, deprecated/sharp-ts and 'TS prototype' citation, or replace with 'retired TypeScript prototype (deleted)'. client-architecture.md status note: 'crates/sharp is a Rust library. It implements objects, refs, commits and working-tree snapshot/build/materialize. The .sharp/ shadow, staging index, CLI, HTTP API and sync protocol are specified only.' research.md: cite ts-bridge/tsserver-bridge.ts. engineering-plan.md:5: 'Tasks live in the forgectl plan.' Delete the empty fence in agent-harness-integration.md.

### review-docs-069 · LOW · INCONSISTENT · owner: architecture

- **Requirement:** `crates/sharp/docs/comparison-to-anthropic-scion.md:15,23,27,31`
- **Confidence:** medium (observed (via summarising fetch))
- **Evidence:**
  - https://www.anthropic.com/engineering/redesigning-source-control (read via a summarising fetch tool, not byte-verified)
  - post: Spanner named for ref CAS and derived data; changeset store not named (doc line 23 says 'Spanner for refs and changesets')
  - post: 'A team of seven people built both Scion and Antique' (doc line 15 omits Antique)
  - post: 'Anthropic also makes extensive use of adversarial review' without saying by whom (doc line 31 says 'Claude adversarial review')
  - post: server 'performs merges and rebases' (doc line 27 says 'merge and rebase queries')
- **Impact:** Four small attributions labelled (post) are not supported by the post as fetched. The doc expects external citation, so unsupported labels weaken it.
- **Recommendation:** Line 23: 'Spanner for refs and derived data, blob storage for contents; the changeset log's store is not named (post)'. Line 15: 'A team of seven built Scion and the Antique review tool and migrated the monorepo in five months (post)'. Line 31: 'adversarial review (post does not say by whom)'. Line 27: 'server-side merges and rebases'. Re-read the original post before external citation.

### review-docs-070 · LOW · GAP_DOC · owner: architecture

- **Requirement:** `crates/sharp/docs/comparison-to-anthropic-scion.md:13-92`
- **Confidence:** medium (observed (via summarising fetch))
- **Evidence:**
  - post: 'A proper merge queue, for example, doesn't make much sense at agent scale.'
  - crates/sharp/docs/whitepaper.md:532-543 (positions Sharp as a merge queue whose admission test runs continuously)
  - post: Antique review surface with semantic approval constraints; automated bisect and revert; virtualized checkouts; API-only writes
  - post: 'Our team members still review every change request for the system.' vs comparison §8 last bullet
- **Impact:** The most decision-relevant point for Sharp, Anthropic's view that a merge queue does not fit agent scale, is absent although it challenges the whitepaper's positioning. §8's claim that both rely on automation over human review is weaker than the post supports.
- **Recommendation:** Add Antique, automated bisect and revert, virtualized checkouts and API-only writes to §2. Add an open question to §9: 'The post argues a proper merge queue does not make sense at agent scale; whitepaper §7 positions Sharp as a continuous merge queue. Reconcile.' Qualify §8: Scion's team still reviews every change to Scion itself.

### review-docs-050 · INFO · INCONSISTENT · owner: architecture

- **Requirement:** `crates/sharp/docs/semantic-patches.md:299-301`
- **Confidence:** high (observed)
- **Evidence:**
  - crates/sharp/src/semantic_merge.rs:160,319-327 (rust-analyzer start failure propagates and aborts the merge)
  - crates/sharp/src/semantic_merge.rs:211 (per-request errors fall through)
- **Impact:** Small overstatement: if rust-analyzer is missing, the merge fails rather than degrading to text.
- **Recommendation:** Add: 'a per-query error falls through; failure to start rust-analyzer aborts the merge'.

## 6. Clean or adequately covered areas

- agent-harness-integration.md section 4 Rust signatures, enum strings and seq conventions match crates/sharp/src/episode.rs:246-742 and the schema CHECK constraints
- redact is transactional and writes episode_redactions as documented (crates/sharp/src/episode.rs:628-662)
- hooks-guide.md discovery, execution, short-circuit, SHARP_HOOK=1, exit codes and the dilemma reason string match hooks.rs and tier1.rs:398-458; it correctly flags that only PreMerge runs
- write-time-mergeability.md, branch-semantics.md, semantic-patches.md and monorepo-isolation.md label design-target material as such
- projections.md schema description and its stated limitations (no sharp-merged ref, no promotion CAS, single-parent JSON commits, target as base, no single-flighting) match crates/sf-db/seed/schema.sql:1417-1452 and projections.rs
- client-architecture.md section 4 Rust API signatures and section 7 Known Limitations match workspace.rs, commit.rs and refs.rs
- scale-limits.md substantive claims hold: N+1 in projections::materialize_tree, MAX_RESOLVE_DEPTH = 8, list_filtered clamp, no load tests, inline cap unenforced
- server-operations.md index list, ref XOR discriminator, CAS UPDATE, sqlx feature list and its 'not built' labels for HTTP server, auth and metrics match code and seed
- git-interop.md import-reader claims (alternates refusal, fail-not-skip, OFS/REF delta, v1/v2/64-bit index, SHA-256 refusal, tree-name refusal, linear-only export) match git_interop.rs, git_canonical.rs and tests/git_codec.rs
- whitepaper.md section 4.1 oracle classes, cargo check invocation, hook veto and DilemmaPayload match code; sections 1-3, 5 and 6 label design targets
- comparison-to-anthropic-scion.md: refs CAS, symbolic refs without CAS, single-parent commits, episode provenance fields and seven artifact kinds, projection keying and trigger, '#[ignore]d tests' and the Scion scale numbers hold
- docs/architecture.md Components table lists all 22 public sharp modules; git_canonical.rs, git_interop.rs, hooks.rs and projections.rs back-links resolve

## 7. Recommended actions

1. **Stop claiming CI proof (review-docs-071).** Edit the CI sentences in whitepaper, `merge_flow.rs`, branch-semantics, v1-plan, test-plan, the Scion comparison, the taxonomy, git-interop and `docs/architecture.md:377`. Then file a plan feature that removes Sharp's silent skips and adds it to `ci-gates.sh ci`.
2. **Fix or disclose the projection defects (review-docs-044, review-docs-045).** In code, compute a real merge base, put `target_tip` and a content digest in the projection commit, and make `commit_paths` writes idempotent. Until then, `projections.md` must say dilemma is unreachable and recomputes are not idempotent. Add the lifecycle test (review-docs-060).
3. **Make merge refusal side-effect free (review-docs-051).** Run `cargo check` in a scratch copy, or restore the files on refusal. Until then, warn callers to pass a scratch workspace. The sf-loop step should do so now.
4. **Remove the 10-repo suite claim (review-docs-001).** Point at `git_codec.rs` and the ignored DB test, and say neither runs in CI.
5. **Record the substrate decision (review-docs-018)** in `storage-substrate.md`, then align the five docs that make Postgres architecture.
6. **Label or cut the retired-server docs**: server-config (review-docs-015), engineering-plan, v1-plan, test-plan, episodes and hooks. Add `crates/sharp/README.md` with a doc index that labels each doc as reference, design target, comparison or retired.
7. **Sweep the mechanical drift in one change**: migrations directory, TypeScript paths, `§N` references, and source back-links.

## 8. Documentation changes

Concrete edits per document. IDs point at the finding with the full replacement text.

### Top three to make first

1. **CI claims (review-docs-071)**: replace "CI-enforced … a green check means the refusal path actually ran" in `whitepaper.md` (lines 36, 249-254, 359) and `merge_flow.rs:23-33`. Use the observed state: the tests are `#[ignore]`d, forgectl `ci` does not run them, and a GitHub mirror job runs them outside the gate of record. Make the same edit in `branch-semantics.md:18-19`, `v1-plan.md:49`, `test-plan.md:11,275` and the Scion comparison row at line 31.
2. **Projection and refusal guarantees (review-docs-044, review-docs-045, review-docs-051)**:
   - In `projections.md` "Failure / conflict handling" and "Tradeoffs", state that dilemma is unreachable and that recomputes can append to one commit id. Delete "wasteful but not incorrect".
   - Correct the same claim in `whitepaper.md` §4.2, `branch-semantics.md` [v1] and the Scion comparison §4.
   - In `semantic-patches.md:22-23` and `branch-semantics.md:18-19`, add that refused files stay in `workspace_root`.
3. **`git-interop.md:128` (review-docs-001)**: replace the 10-repo suite sentence with the real tests and their CI status.

### Per document

| Document                           | Edits (finding IDs)                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| ---------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `whitepaper.md`                    | Drop 'enforced in CI' (Abstract, §4.1, §5) (review-docs-071). §4.2: dilemma unreachable, target edits dropped (review-docs-044). §4.1: describe two merge paths, TS path unwired (review-docs-040, review-docs-053). §4.4: SHA-1DC shipped (review-docs-032); native ids are SHA-256 in two forms, no cross-space dedup (review-docs-042); export covers imported Git objects only (review-docs-035). Episode schema path to the seed (review-docs-006).                                                                    |
| `projections.md`                   | Dilemma unreachable; add to Known Limitations (review-docs-044). Delete 'wasteful but not incorrect'; commit ids collide (review-docs-045). Note no lifecycle test (review-docs-060). Line 17 schema path (review-docs-006). Line 53 drop deprecated path; use ':branch--:target' (review-docs-068). Line 3 § refs (review-docs-019).                                                                                                                                                                                       |
| `semantic-patches.md`              | Lines 22-23 refused files stay in workspace_root (review-docs-051). Lines 20-21 Tier-2 unreachable (review-docs-055). Lines 299-301 rust-analyzer start failure aborts (review-docs-050).                                                                                                                                                                                                                                                                                                                                   |
| `branch-semantics.md`              | Lines 18-19 remove 'CI-enforced' (review-docs-071) and add refusal side effect (review-docs-051). Lines 112-116 and 373: no landing operation, commit uses non-CAS set_ref, no squash-export (review-docs-025). [v1] dilemma claim (review-docs-044).                                                                                                                                                                                                                                                                       |
| `hooks.md`                         | Add status banner: only pre-merge, only in tier1_merge, fixed 60 s, lean payload; tag repo_hooks, SHARP_HOOK_TIMEOUT_MS, MERGE_DILEMMA.json, examples, lane runners [design target] (review-docs-037, review-docs-056). Line 5 toolchain wording (review-docs-049). Line 107 'killed' only after kill_on_drop fix (review-docs-038).                                                                                                                                                                                        |
| `hooks-guide.md`                   | §1 tier1 vs semantic_merge_rust toolchain wording (review-docs-049). Line 39 no production path runs hooks (review-docs-056). Lines 243-253 stdout discarded, skip_hooks is a label (review-docs-057). Lines 91-92 timeout kill (review-docs-038). Lines 24-26 refusal side effect (review-docs-051).                                                                                                                                                                                                                       |
| `episodes.md`                      | Rewrite around the Rust API; retire the TS client/HTTP sections and query passthrough (review-docs-026). Fix table and relation names, append-after-finish and redact semantics (review-docs-009). Line 183 commit_paths (review-docs-024). Add Runtime signals pointer (review-docs-046). § refs (review-docs-019).                                                                                                                                                                                                        |
| `agent-harness-integration.md`     | §3 provenance is write-only through the library (review-docs-027). §2 'Consumers today' (review-docs-002). §4 finish_with_status unguarded, 'abandoned' unreachable (review-docs-029). §5 mirror ignores every error (review-docs-047). New 'Runtime signals' section (review-docs-046). Line 28 seed path (review-docs-006). Lines 91-94, 270-277 TS paths and empty fence (review-docs-068).                                                                                                                              |
| `write-time-mergeability.md`       | Replace every §N with heading names (review-docs-019). Lines 240-241 commit uses non-CAS set_ref (review-docs-025).                                                                                                                                                                                                                                                                                                                                                                                                         |
| `git-interop.md`                   | Line 128 replace 10-repo suite claim (review-docs-001). Add API section; move CLI, URL forms, export-flatten to 'Target CLI (not built)' (review-docs-033). Lines 52-56 ref filter and LFS/submodule warnings not implemented (review-docs-034). Line 136 SHA-256 and algo column (review-docs-010). Lines 70, 100-101 export writes every Git object (review-docs-036). Line 161 tests do not run in CI (review-docs-071).                                                                                                 |
| `server-config.md`                 | Banner as target design or delete and fold into server-operations §4 (review-docs-015, owner decision).                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `server-operations.md`             | §3.2 and §5.2 seed plus superfield migrate (review-docs-006). RLS bullet (review-docs-011). object::put, §7.6, no single-flight, pgvector (review-docs-043). Shipped operator surface (review-docs-003). Drop deprecated paths (review-docs-068). Reframe §1 as Postgres deployment profile once the substrate decision lands (review-docs-018).                                                                                                                                                                            |
| `postgres-storage-plugin.md`       | Regenerate §1-4 from the seed; add missing tables; mark target-only items (review-docs-008). Source of truth and conventions to the seed policy (review-docs-006). Remove the 'whitepaper field tables are normative' clause and fix § refs (review-docs-019). Add runtime_signals subsection (review-docs-046).                                                                                                                                                                                                            |
| `storage-substrate.md`             | §4 record the substrate contract with Postgres as reference implementation (review-docs-018). §1 state the current PgPool-typed seam and trigger-based staleness (review-docs-041).                                                                                                                                                                                                                                                                                                                                         |
| `monorepo-isolation.md`            | §8.3 relate a Sharp change to forge.changes / sf_db::change (review-docs-007).                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `engineering-plan.md`              | Historical banner; mark §§4, 9, 11-14, 18 target design (review-docs-016). §3 index and table list to the seed (review-docs-008). §3.4 commit not CAS, not transactional (review-docs-025). §3.2/§3.4 native id model (review-docs-042). §7 two merge paths, tier ordering, TS gate (review-docs-040). Line 250 rust-analyzer shipped (review-docs-048). Line 5 TASKS-v1.md, line 248 symbols.ts (review-docs-068). §14.4, §16, §18 10-repo suite not built (review-docs-001) and CI claims (review-docs-071).              |
| `v1-plan.md`                       | 'v1 ships' to 'v1 targets' and an implementation-status table (review-docs-014). Line 9/20 substrate wording (review-docs-018). Line 9 hash model (review-docs-042). Line 49 CI claim (review-docs-071). Lines 68, 81 10-repo suite (review-docs-001). Line 84 CAS not used by commit (review-docs-025). Lines 79-102 open commitments (review-docs-023).                                                                                                                                                                   |
| `test-plan.md`                     | Status note on the single-lane Rust runner; rewrite §12 layout; document MergeRefused to clean_wrong; drop README §11.3 and superfield/template (review-docs-062). Lines 11, 275 CI claim (review-docs-071).                                                                                                                                                                                                                                                                                                                |
| `scale-limits.md`                  | §3 representations and §7 monitoring signals (review-docs-004). Line-number cites to section and symbol names (review-docs-017).                                                                                                                                                                                                                                                                                                                                                                                            |
| `client-architecture.md`           | Rewrite status note; remove deprecated/sharp-ts and 'TS prototype' cites (review-docs-068). §2 two object id schemes (review-docs-042).                                                                                                                                                                                                                                                                                                                                                                                     |
| `merge-conflict-taxonomy.md`       | Remove ts/ fixture cites, recompute coverage table (review-docs-061). Section C 'what the engine emits today', D10 outcome (review-docs-054). Fixture recipe: expected/ unused, registration steps (review-docs-064). Add five missing Rust scenarios (review-docs-065). Lines 95, 334, 812, 1016 (review-docs-052). Coverage key means 'fixture present' (review-docs-071).                                                                                                                                                |
| `comparison-jujutsu.md`            | Mark HTTP API, passthrough, landing CAS, revset functions [design target]; scope 'no markers' (review-docs-039). Lines 15, 98 Git ids (review-docs-042). Line 21 substrate (review-docs-018). § refs (review-docs-019).                                                                                                                                                                                                                                                                                                     |
| `jj-adoption.md`                   | 'Pluggable storage backends' bullet to the substrate contract (review-docs-018). 'Sharp ships' to 'will ship'; drop HTTP API (review-docs-039). § refs (review-docs-019).                                                                                                                                                                                                                                                                                                                                                   |
| `comparison-merge-theories.md`     | 'Tier 2 intrinsic verification' to 'the verification gate'; label untested patch-law obligations (review-docs-020). § refs (review-docs-019).                                                                                                                                                                                                                                                                                                                                                                               |
| `snapshots-vs-patches.md`          | Line 3 substrate wording (review-docs-018). Lines 200-202 HashAlgo has no default; native SHA-256 (review-docs-042). Lines 176-177 export (review-docs-035). Lines 69-70 representations [design target], commit_sha (review-docs-005). § refs (review-docs-019).                                                                                                                                                                                                                                                           |
| `research.md`                      | §3 'will cache', §6 replay not built, §7 DilemmaPayload exists (review-docs-005). symbols.ts path to ts-bridge (review-docs-068). Renumber §10 after §9 and fix § refs (review-docs-019).                                                                                                                                                                                                                                                                                                                                   |
| `comparison-to-anthropic-scion.md` | Verification-gate row, §5 item 10, §10 bullet (review-docs-071). Hash row and §5 item 6 (review-docs-042). Export rows (review-docs-035). §4 projections dilemma (review-docs-044). §7 refusal side effect (review-docs-051). Hooks as safety net (review-docs-056). Storage row and §7 substrate citation (review-docs-018). §5 item 2 and Q4 (review-docs-021). §5 item 9 seed path (review-docs-006). Post attributions (review-docs-069). Add omitted post content and the merge-queue open question (review-docs-070). |

### Outside `crates/sharp/docs`

- `docs/architecture.md`: line 377, drop "runs in CI" (review-docs-071). Add a "TypeScript path (tsserver-bridge)" subsection (review-docs-053).
- `docs/technical-requirements.md:124`: say "Rust semantic merge with compile gate; TS rename propagation without a compile gate" (review-docs-053).
- New `crates/sharp/README.md` (review-docs-013, review-docs-031).
- Source comments and headers:
  - `merge_flow.rs:18-33` (review-docs-071, review-docs-051);
  - `lib.rs:9-12,32-41`, `projections.rs:8`, `runtime_signal.rs:33-34` (review-docs-006, review-docs-022);
  - the "Ports sharp/apps/…" headers (review-docs-022);
  - the architecture "Sharp subsystem" back-links (review-docs-067);
  - the missing canonical-doc lines (review-docs-059);
  - `episode.rs:6,90-91` (review-docs-026, review-docs-028);
  - `runtime_signal.rs:132` (review-docs-047);
  - `rust_analyzer_client.rs:16-19` (review-docs-048);
  - `tsserver-bridge.ts:22-30` (review-docs-066);
  - `tests/scenarios.rs` and fixture `meta.yaml` notes (review-docs-063);
  - seed comments at `schema.sql:1694,1729` (review-docs-019).

## 9. Review of the Scion comparison

`crates/sharp/docs/comparison-to-anthropic-scion.md` is uncommitted and new. It is the most self-aware of the Sharp docs: it labels sources, separates "(post)" from code, and its §5 already names several real gaps. Its weaknesses are a few Sharp claims copied from older docs, and Scion claims that rest on a summarising fetch.

**Sharp claims that hold (checked against code):**

- Ref CAS through `refs::update_ref` with `RefCasFailed`. Symbolic refs are updated without CAS.
- Commits have a single `parent_sha`, with JSON payloads plus `commit_metadata` and `commit_paths`.
- The episode provenance fields and seven typed artifact kinds exist. `promoted_commit` is optional and set by the caller.
- Runtime signals link to episodes.
- Projections are keyed by `(repo, branch_ref, target_ref)`, with a stale trigger on `sharp.refs`. The target serves as base, and each projection commit is a single-parent JSON commit.
- Most DB and merge tests are `#[ignore]`d. No property tests or fuzzing exist. Materialisation is N+1.
- §5 items 1, 3, 4, 7 and 8 (two merge paths, approximate base, no merge commits, no landing, manual `promoted_commit`) are accurate.

**Sharp claims that do not hold:**

- The verification-gate row and §5 item 10 present the CI job as evidence. Forgectl CI never runs it (review-docs-071).
- §4 says "Status `dilemma` is recorded when the text merge conflicts". It cannot be (review-docs-044).
- §7 says Sharp "refuses a non-compiling merge before it reaches storage". The files stay in the workspace (review-docs-051).
- The verification-gate row, §4 and §8 count pre-merge hooks as a live safety net. No production path runs them (review-docs-056).
- The Hash row names one SHA-256 scheme. There are two, plus a separate SHA-1 store (review-docs-042).
- The Git interop row and §§5 and 7 limit export only for merges. Native commits cannot be exported at all (review-docs-035).
- The Storage row and §7 say `storage-substrate.md` states a substrate contract. It explicitly refuses one (review-docs-018).
- §5 item 2 cites whitepaper §6.5 for "never emits markers". That claim is scoped to `tier1_merge` in the Abstract and §4.1 (review-docs-021).
- §5 item 9 says the SQL lives under `crates/sf-db/tests/legacy_chain/sharp/`. Those are fixtures; the live schema is the seed (review-docs-006).

**Scion claims:**

- **Verified (via the summarising fetch):**
  - 2,500 to over 30,000 merges per day, May to September 2026;
  - almost 100 GB of main history and about 25 million CI checkouts per day;
  - changesets relative to the first parent, and content-addressed blobs;
  - one recursive derived-data mechanism;
  - single-row Spanner CAS;
  - daemon, cache and server tiers;
  - 200x smaller footprint and over 99% cache hit per tier;
  - no hash named and no packfiles;
  - not a general git replacement.
- **Not supported as written (review-docs-069):**
  - "Spanner for refs and changesets": the post names Spanner for ref CAS and derived data only.
  - "seven people built Scion in five months": the team also built Antique.
  - "Claude adversarial review": the post does not say who reviews.
  - "merge and rebase queries": the post says server-side merges and rebases.
- **Omitted but decision-relevant (review-docs-070):**
  - The post says a proper merge queue does not make sense at agent scale. That challenges whitepaper §7.
  - Also omitted: the Antique review surface, automated bisect and revert, virtualized checkouts, and API-only writes.
  - The post says Scion's team still reviews every change to Scion. That weakens §8's "automation, not human review" bullet.
- **Unverified:** every "(post)" statement was read through a fetch tool that answers via a summarising model. Quotes were not checked against the raw HTML. The doc's own §10 already says to re-read the original before external citation. That caveat should stay until someone does it.

## 10. Unresolved decisions

1. Substrate contract: storage-substrate.md rejects a substrate contract, while the owner's recorded position is that docs must state a substrate contract with Postgres only as reference implementation. That position is not yet in any canonical doc. The owner should confirm it so it can be written into storage-substrate.md section 4 (review-docs-018).
2. server-config.md and server-operations.md: keep them as clearly labelled target-design specs for a future Sharp service, or cut them and keep only a short Postgres deployment profile plus the shipped superfield repo/episode/migrate surface (review-docs-015).
3. Native object model: Git SHA-1 ids by default (plans, whitepaper) or SHA-256 native ids with JSON single-parent commits (code, workspace.rs decision). Also whether the two SHA-256 id schemes converge (review-docs-042).
4. Whether the GitHub mirror job sharp-merge-guarantee counts as CI evidence, or a plan feature must bring sharp into scripts/ci-gates.sh ci (review-docs-071).
5. Are v1-plan.md and engineering-plan.md live plans or historical records of the retired TypeScript design, given the forgectl plan is the only tracker.
6. Which episode model is canonical: the generic event log (the only one with consumers) or the complete provenance model (zero callers).
7. Pre-merge hooks: wire them into run_merge_flow and semantic_merge_ts, or declare them dormant; keep or drop the four unfired HookEvent variants.
8. Whether the TypeScript merge path is in v1 scope, and whether it needs a verification gate before any production caller merges TypeScript.
9. Whether FORCE RLS on sharp.repos is intended; if so repo::init and the global repos.name UNIQUE need workspace scoping.
10. Taxonomy A7: whether comment-only edits are whitespace-equivalent (ast_equivalence.rs says no; the taxonomy says yes).
11. Whether the scenario lane implements expected/ tree comparison and validators, or fixtures drop them.
12. Scion's post says a proper merge queue does not fit agent scale; whitepaper section 7 positions Sharp as a continuous merge queue.

## 11. Limitations and unreviewed surfaces

**Limitations**

- No tests or cargo commands were run. Every behavioural conclusion, including the five highs, comes from reading code at the pinned commit.
- Whether the GitHub sharp-merge-guarantee job runs green on current pushes, and whether branch protection still lists it, was not checked.
- The Scion post was read through a fetch tool that answers via a summarising model; quoted sentences were not checked against the raw HTML.
- The tokio kill-on-drop default was confirmed from tokio 1.53.3 source in the local registry; the lockfile pins 1.52.3, which documents the same default.
- crates/sharp/src/git_interop.rs contains non-UTF-8 bytes; plain grep skips it, so searches used grep -a.
- Reverse-map coverage (code capabilities absent from docs) used keyword grep over 27 docs plus targeted reads; prose without those keywords could be missed.
- Whitepaper, engineering-plan and taxonomy body text was reviewed for Sharp capability claims and cross-references, not for the correctness of the Git or merge-theory background they argue.
- Five concurrent workers produced the evidence; the synthesizer re-read the cited lines for every high finding only.

**Unreviewed surfaces**

- Tier-2 oracle scoring correctness (crates/sharp/src/oracle.rs) beyond signatures and reachability
- GitHub Actions run history and branch-protection settings
- cargo tree confirmation that gix-pack pulls no network, async or TLS crate
- Execution of crates/sharp/tests/git_codec.rs to confirm the documented delta-failure counts
- Whether .github/workflows/doc-conformance.yml (check-sharp-doc-framing.sh) runs anywhere
