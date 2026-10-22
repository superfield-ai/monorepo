# Engineering Implementation Review — Codex

**Reviewed:** 2026-08-21 03:10:24 UTC
**Reviewed base:** principal `master` commit `c8fe70f160b843a897b48b66924845f1953da77b`
**Scope:** `forgectl`, `workctl`, shared Rust crates, persistence, agent execution, Docker isolation, Git integration, and verification infrastructure

## Executive assessment

The product has a strong architectural idea: keep deterministic planning and merge policy in `forgectl`, keep model execution in `workctl`, and join them through a small persisted model and explicit process calls. The implementation also shows more defensive thought than a typical early-stage agent harness: schema-version refusal, worktree-aware CI, direct process invocation, sandbox-by-default behavior, regression tests for prior failures, and bounded persisted CI output.

The current implementation is nevertheless **not ready to be trusted for unattended production merges**. The principal concern is not ordinary code cleanliness; it is that several implementation details can invalidate the system's core guarantees:

- cached gate state can be stamped or become stale without a SHA binding, while merge trusts it;
- a successful CI command with no executed tests is considered merge-ready;
- compound flow conditions advertised by the product route incorrectly;
- the Docker boundary exposes the repository's shared Git control directory read-write;
- persistence conflict detection is racy and several save failures are discarded;
- the CLI-to-CLI protocol frequently reports operational refusal with process exit code 0.

These are fixable, and the crate decomposition provides reasonable seams for doing so. Leadership should treat autonomous merge as a gated beta until the Critical and High findings below are closed and exercised in required CI.

## Scope and method

This was a read-only implementation review of the dedicated worktree at the commit above. The review traced the following paths:

1. feature selection, group ordering, gate evaluation, and merge execution;
2. flow parsing, condition evaluation, nested-flow execution, and persistence;
3. vendor process invocation, output capture, Docker wrapping, credential forwarding, and supervision;
4. database load/save, concurrency checks, schema handling, and crash behavior;
5. unit, integration, live E2E, formatting, lint, dependency-audit, and repository CI controls.

“Observed” below means directly established from code, command output, or repository/remote configuration. “Risk” is the engineering consequence inferred from those observations.

## Prioritized findings

### 1. Critical — merge authorization is based on mutable, incompletely SHA-bound cached state

**Observed:** With `FORGECTL_CAPS=""`, the capability mapping leaves `SetCi`, `SetCompliance`, `SetReview`, `MergeFeature`, `SetCiCommand`, `SetComplianceCommand`, and `SetDefaultBranch` outside the guarded capability classes (`src/lib.rs:390-444`). The gate setters can write green verdicts and attach the current cached branch SHA (`src/lib.rs:551-587`). `Feature` has compliance and review SHAs but no `ci_head_sha` (`crates/core/src/types.rs:24-38`); CI writes a boolean and output only (`crates/workflow/src/lib.rs:49-99`). Merge checks cached state and then merges the branch's current tip (`src/lib.rs:1250-1267`). Compliance is worktree-aware when one is found but can fall back to the caller's current directory, whereas CI temporarily checks out the feature when no worktree exists (`crates/workflow/src/lib.rs:66-80`, `115-136`). Configured CI and compliance strings ultimately execute through `sh -c` (`crates/ci/src/lib.rs:14-22`, `35-40`).

**Risk:** A local caller that can invoke the CLI can stamp or configure favorable gate state, and a branch can move after CI without invalidating `ci_checks_green`. The merge gate therefore does not prove that the exact commit being merged ran the configured tests. Capability controls currently communicate stronger protection than they enforce.

**Recommendation:** Bind every gate result to an immutable commit SHA and gate-configuration digest; reject merge unless every required result matches the branch tip and current configuration. Put gate setters, command configuration, default-branch mutation, and merge behind explicit capabilities. Prefer a structured internal result API over manually stamping production gate fields.

### 2. Critical — “green” can mean that zero tests executed, and no required CI enforces otherwise

**Observed:** Normal CI execution records command success and truncated output but does not populate collected/executed counts (`crates/workflow/src/lib.rs:83-99`). Zero collected tests returns `Pass` from review (`crates/ci/src/lib.rs:43-59`), and merge readiness blocks only when `collected > 0 && executed == 0` (`crates/core/src/dag.rs:175-191`). A unit test explicitly preserves the behavior that absent counts do not block (`crates/core/src/db.rs:1646-1655`). The Rust workspace is defined at `Cargo.toml:1-27`, but the repository contains no `.github/workflows`, and reviewer inspection found no branch protection on GitHub's default `master` branch. The only live agent/container/forge tests are ignored (`workctl/tests/e2e_opencode.rs:217-218`, `246-247`, `280-281`, `314-315`) and invoked manually by `scripts/e2e.sh:17-53`.

**Risk:** `ci_command = "true"`, a misconfigured test runner, or a no-tests-collected exit 0 can satisfy merge readiness. GitHub also has no required test-executing context to catch regressions before changes reach the default branch. This violates the product's stated deterministic-gate premise and the repository's loud-skip/test-execution policy.

**Recommendation:** Make missing execution evidence a hard failure. Define a machine-readable CI result contract that reports suites, collected tests, executed tests, and language/surface coverage. Add required GitHub workflows for every language present, with no-tests-collected configured red. Run the live E2E suite in a required or explicitly scheduled environment where a missing prerequisite fails loudly.

### 3. Critical — compound flow conditions are evaluated in the wrong order

**Observed:** Both condition evaluators process `==` and `=` before splitting `&&` or `||` (`crates/core/src/conditions.rs:3-38`, `crates/flow/src/conditions.rs:3-33`). Runtime flow advancement uses the core evaluator (`crates/core/src/db.rs:837-873`). The architecture advertises compound expressions and gives `.novel == true && .existing_feature == null` as an example (`architecture.md:527`, `549-550`). In addition, `crates/flow`'s splitter walks Unicode scalar positions and uses them as byte offsets (`crates/flow/src/conditions.rs:53-68`), which can panic for non-ASCII content before an operator.

**Risk:** The documented compound condition is treated as one equality whose expected value contains the rest of the expression, so it routes false/default. Production flows can silently take the wrong branch; some Unicode conditions can panic.

**Recommendation:** Replace ad hoc string matching with a small tokenizer/parser with explicit precedence and byte-safe spans. Keep one evaluator implementation, add truth-table tests for equality, inequality, parentheses, `&&`, `||`, negation, missing/null fields, numbers, and Unicode, and execute those tests through the persisted `Database::flow_advance` path.

### 4. Critical — the Docker sandbox can modify shared Git control state

**Observed:** The wrapper bind-mounts both the feature worktree and the repository's entire shared Git common directory read-write (`workctl/src/main.rs:1040-1051`), then runs the container as the host worktree owner (`workctl/src/main.rs:1054-1064`). It forwards configured credentials and retains Docker's default network access unless callers add restrictions (`workctl/src/main.rs:1078-1084`; `architecture.md:927-937`). The confinement E2E test checks that one ordinary principal-checkout file is not visible or changed, but does not assert integrity of refs, objects, config, or hooks (`workctl/tests/e2e_opencode.rs:312-346`). Docker adds no default CPU, memory, PID, or network caps (`workctl/src/main.rs:1045-1086`).

**Risk:** A confined agent cannot directly edit principal working-tree files, but it can write shared refs, objects, repository configuration, and hooks. It may move or delete trunk refs, corrupt the object database, alter remotes, or plant a hook that a later host Git command executes. Forwarded credentials plus open network access also allow exfiltration by an untrusted model/tool process.

**Recommendation:** Do not mount the shared Git directory wholesale. Provide a branch-scoped Git mediation layer or isolated clone/object store and import only validated commits. At minimum, mount only necessary paths, protect config/hooks/trunk refs, verify refs before and after invocation, default to no network, scope credentials per vendor/task, and apply CPU/memory/PID limits.

### 5. High — database concurrency and temporary-file handling do not provide the documented guarantee

**Observed:** `save` checks the loaded `(mtime,length)` before writing but holds no lock and performs no atomic compare-and-swap (`crates/core/src/db.rs:245-261`). Two writers can pass the check concurrently. Every database saved in the same directory uses the predictable `.forgectl.db.tmp` path (`crates/core/src/db.rs:263-279`), opened with create/truncate semantics, before rename. The path is also exposed to same-user symlink interference. The architecture claims the stamp check turns concurrent lost updates into an error (`architecture.md:107-111`).

**Risk:** Concurrent `forgectl`/`workctl` writers can race, overwrite or interleave the shared temp file, lose an update, target another database's temp write, or fail unpredictably at rename. This is especially relevant because `workctl loop` keeps an in-memory database active for long periods.

**Recommendation:** Use an advisory/exclusive lock across validation and replace, a unique securely-created temp file in the destination directory, and an atomic generation/revision compare under that lock. Fsync the containing directory after rename. Add deterministic concurrent-writer and same-directory/multiple-database tests.

### 6. High — persistence and subprocess failures are often reported as success

**Observed:** Flow execution discards save results after budget halts, failed advances, successful advances, and spin halts (`workctl/src/flow_engine.rs:134-188`, `369-375`). Top-level CLIs print save errors but still return process success (`src/lib.rs:1960-1964`, `workctl/src/main.rs:2145-2148`). `merge-feature` returns `false` internally for a blocked or failed merge (`src/lib.rs:1250-1271`), but `forgectl::run` does not translate that result into a nonzero exit. `workctl` interprets a zero-status forge subprocess as merge success and ignores stdout semantics (`workctl/src/main.rs:1387-1402`).

**Risk:** Persisted spend, halt, and flow progress can lag in-memory behavior; a caller may continue after a lost save. A refused or failed merge can travel through `workctl`'s success branch, trigger cleanup, and produce misleading operational logs.

**Recommendation:** Introduce typed command outcomes and map operational failure to stable nonzero exit codes plus structured JSON on the integration boundary. Propagate every required save error. Treat inability to persist a state transition as failure before another agent call or merge attempt.

### 7. High — feature scheduling is nondeterministic when membership is ambiguous

**Observed:** Assignment allows a feature to be added to multiple groups (`crates/core/src/db.rs:132-145`). `direct_parent` then chooses the first match from randomized `HashMap` iteration (`crates/core/src/dag.rs:32-37`). The audit checks only that a feature belongs to at least one group (`crates/core/src/dag.rs:434-455`). The repository's own design note documents the resulting run-to-run variation in readiness, speculative filtering, bumping, and plan position (`docs/technical/grouping-vs-scheduling.md:53-64`). Separately, bumped selection checks feature dependencies and spin state but bypasses group blockers (`crates/core/src/dag.rs:246-259` versus `138-151`).

**Risk:** The same persisted plan can select different work in different processes, and `bump-now` can schedule a feature whose group-level dependencies remain blocked. This undermines reproducibility and can create conflicting parallel work.

**Recommendation:** Until the proposed many-to-many redesign lands, enforce exactly one scheduling parent and audit duplicates. Make readiness one shared predicate used by normal, batch, and bumped selection. Longer term, separate semantic membership from execution/merge ordering as proposed in the technical design note.

### 8. High — process/output resource controls are insufficient for unattended execution

**Observed:** Vendor stdout and stderr are drained fully into unbounded strings before any truncation (`crates/agent/src/lib.rs:187-221`); Git wrappers also capture complete output (`crates/git/src/lib.rs:18-31`). CI output is truncated only after the subprocess finishes and its full output has been captured (`crates/workflow/src/lib.rs:83-99`). Full model responses and execution histories are retained, and the entire database is serialized and fsynced after steps (`workctl/src/flow_engine.rs:177-188`; `crates/flow/src/types.rs:56-68`; `crates/core/src/db.rs:263-288`). The supervisor records but does not enforce its memory limit (`crates/supervisor/src/lib.rs:27-33`) and kills only its direct child, with an acknowledged orphan risk (`crates/supervisor/src/lib.rs:112-120`, `157-180`).

**Risk:** A noisy or hostile child can exhaust harness memory or grow persistence cost quadratically over a long run. Timeouts may leave grandchildren alive. Docker processes have no default resource ceiling.

**Recommendation:** Stream into bounded ring buffers, cap persisted response/history sizes, checkpoint deltas rather than rewriting an ever-growing whole database, supervise process groups, and enforce cgroup/container limits.

### 9. Medium — public architecture boundaries are contradicted by duplicate and stale implementations

**Observed:** Architecture describes `forge-core` as zero-I/O and assigns synchronization to `forge-workflow` (`architecture.md:87-103`), while `Database` retains public Git/CI sync methods (`crates/core/src/db.rs:1017-1151`). Those methods hardcode `main`, retain the former incorrect draft rule, switch branches in place, and omit CI from their `sync_all_feature`. The CLI correctly calls `forge-workflow`, but the README explicitly offers the crates as library APIs (`README.md:3`). Flow types, executors, and condition logic are also duplicated between `forge-core` and `forge-flow` (`crates/core/src/lib.rs:1-11`; `crates/flow/src/lib.rs:1-22`), and the standalone `forge-flow` executor has no direct tests.

**Risk:** Library consumers can select a plausible but incorrect API, and fixes can land in one duplicate implementation while the runtime uses another—as the condition evaluator defect already demonstrates.

**Recommendation:** Remove the obsolete core I/O surface, make persisted flow types canonical in one crate, and delete or fully adopt the second executor/evaluator. Add architectural dependency tests or lint rules that make the intended boundaries executable.

### 10. Medium — release-quality and supply-chain controls are below the product's risk profile

**Observed:** `cargo test --workspace` and `cargo test --workspace --locked` passed 281 tests with four ignored, but `forge-ci` and `forge-flow` each reported zero direct tests. `cargo fmt --all -- --check` failed with widespread diffs. Strict Clippy failed at `crates/core/src/db.rs:596-598`. `cargo audit` found no known vulnerable package, but warned that pinned `bincode 1.3.3` is unmaintained (RUSTSEC-2025-0141; `crates/core/Cargo.toml:6-9`, `Cargo.lock:55-62`); `serde_yaml 0.9.34+deprecated` is also deprecated (`crates/flow/Cargo.toml:6-9`, `Cargo.lock:303-314`). Reference images use mutable base tags, and the OpenCode image performs an unversioned `curl | bash` install (`docker/agent.Dockerfile:22`; `docker/opencode.Dockerfile:18`, `32-40`). Prompts delivered in argv can be exposed through process listings (`crates/agent/src/presets.rs:76-109`; `crates/agent/src/lib.rs:68-75`). The PID sidecar trusts same-user numeric PIDs when stopping processes (`workctl/src/main.rs:1880-1906`, `2086-2105`).

**Risk:** Formatting/lint drift and missing required CI reduce confidence in a fast-moving, privileged automation tool. Mutable build inputs weaken reproducibility, argv can disclose task/context data, and stale/reused PIDs can target unrelated same-user processes.

**Recommendation:** Establish required fmt, Clippy, locked tests, audit, and E2E contexts; pin images/installers by digest/version and verify checksums; plan migration from unmaintained serialization dependencies; prefer stdin for sensitive prompts; and bind PID records to process start time plus executable identity.

## Engineering strengths

- **Clear intended responsibility split.** The workspace decomposition and dependency direction are understandable and mostly enforced (`architecture.md:87-103`; `Cargo.toml:1-27`).
- **Fail-closed default for agent confinement.** Missing sandbox configuration refuses agent execution unless the caller explicitly opts out (`workctl/src/main.rs:1160-1185`).
- **Safer process argument handling.** Vendor commands use direct `Command` invocation rather than interpolating prompts through a shell (`crates/agent/src/lib.rs:1-11`, `137-166`), and tests cover prompt metacharacters, timeouts, large output deadlocks, working directories, and sandbox argument placement.
- **Thoughtful persistence compatibility checks.** Database files carry magic and a monotonic schema version; incompatible, legacy, and truncated data are refused rather than decoded optimistically (`crates/core/src/db.rs:17-25`, `193-243`). The write path serializes to a temp file, fsyncs it, and renames (`crates/core/src/db.rs:263-289`), providing a sound basis once locking/temp-name issues are corrected.
- **Worktree-aware gate execution.** CI and compliance locate the feature worktree rather than trying to check out an already-active branch (`crates/workflow/src/lib.rs:66-80`, `115-136`). Regression tests cover the prior worktree failure, draft semantics, stored CI diagnostics, Unicode-safe truncation, and surfaced gate errors (`crates/workflow/src/lib.rs:263-372`).
- **Broad deterministic unit coverage.** The 281 passing tests exercise DAG ordering, persistence versioning, stale-write refusal, agent invocation, sandbox construction, secret redaction, flow budgets, nested flows, worktree operations, supervision, and CLI behavior.
- **Good separation of claims from observed state in the harness.** `workctl` generally asks the forge to re-observe Git/CI rather than trusting the model's “done” claim (`workctl/src/main.rs:1441-1551`).

## Verification results

| Check | Result |
|---|---|
| Reviewed source base | `c8fe70f160b843a897b48b66924845f1953da77b` |
| `cargo test --workspace` | Pass: 281 passed, 4 ignored |
| `cargo test --workspace --locked` | Pass: 281 passed, 4 ignored |
| Live agent/container E2E | Not executed by normal suite; 4 tests ignored |
| `cargo fmt --all -- --check` | Failed; widespread formatting diffs |
| `cargo clippy --workspace --all-targets -- -D warnings` | Failed at `crates/core/src/db.rs:596-598` |
| `cargo audit` | No known vulnerabilities; unmaintained `bincode` advisory |
| GitHub Actions workflows | None present |
| Default-branch protection | None on GitHub `master` at review time |
| `forge-ci` / `forge-flow` direct tests | 0 / 0 |

The green unit suite is meaningful evidence for many local algorithms and regressions, but it is not currently evidence that the end-to-end autonomous execution and merge path ran.

## Phased remediation plan

### Phase 0 — contain release risk (0–2 days)

1. Disable unattended `--merge` in production usage and require a human-confirmed merge until gate provenance is fixed.
2. Add required GitHub workflows for locked workspace tests, fmt, strict Clippy, audit, and a test-executing E2E/integration context; configure missing resources and zero tests as failures.
3. Make zero/unknown test execution block merge immediately.
4. Put merge, gate setters, command configuration, and default-branch mutation behind explicit capabilities.
5. Fix compound condition routing and add runtime-path regression tests before registering flows that use `&&`/`||`.

### Phase 1 — restore trust boundaries (1–2 weeks)

1. Bind CI, compliance, and review results to commit SHA plus gate configuration; re-resolve the branch tip immediately before merge.
2. Replace the read-write shared Git-directory mount with an isolated Git execution/import design; default-deny network and scope credentials.
3. Introduce a locked, generation-checked database transaction with unique secure temp files and directory fsync.
4. Propagate persistence failures and define structured CLI outcomes/nonzero operational exits.
5. Add bounded output streaming, response/history retention limits, process-group termination, and container resource ceilings.

### Phase 2 — make scheduling and APIs deterministic (2–4 weeks)

1. Enforce a single scheduling parent or complete the semantic-group/task-group/merge-order separation.
2. Unify selection eligibility for normal, batch, and bumped work.
3. Remove stale Git/CI methods from `forge-core` and consolidate flow types, evaluator, and executor into one canonical implementation.
4. Add property tests for DAG/group invariants, concurrent persistence tests, and adversarial integration tests for branch movement and gate staleness.

### Phase 3 — harden operations and supply chain (ongoing)

1. Pin container bases and downloaded tools by digest/version with checksum verification.
2. Migrate away from unmaintained/deprecated persistence and YAML dependencies with an explicit database migration/export path.
3. Prefer stdin over argv for prompts that may contain sensitive context.
4. Strengthen supervisor identity/process tracking and expose bounded operational metrics for spend, DB size, output truncation, restarts, and orphan cleanup.

The implementation has a credible foundation, but production autonomy should remain gated until exact-commit test evidence, sandboxed Git isolation, durable state transitions, and truthful subprocess outcomes are enforced end to end.
