# Deterministic Checks Catalog

Every deterministic check the Superfield agentic skills perform, mapped to the
forgectl data model. Checks operate on local branch state — PRs are
local branches tracked in the DB, no GitHub API involved.

---

## 1. Feature-Level Checks

All checks operate on `Feature`. Branch, CI, compliance, and review fields are
merged into Feature because 1 feature = 1 branch.

### 1a. Issue Body Compliance

| # | Check | Verdict | Feature field(s) |
|---|-------|---------|-------------------|
| F1 | Expected headings present | pass/fail | `acceptance_criteria` non-empty, `test_plan` non-empty, `problem` non-empty |
| F2 | Acceptance criteria contains actionable items | pass/fail | `acceptance_criteria` |
| F3 | Test plan contains actionable items | pass/fail | `test_plan` |
| F4 | Feature kind is set | pass/fail | `kind` != default |
| F5 | Phase assignment exists | pass/fail | feature found in a Phase's `feature_ids` |
| F6 | No plan-order metadata in id | pass/fail | id parsing |

### 1b. Feature Status Lifecycle

| # | Check | Verdict | Feature field(s) |
|---|-------|---------|-------------------|
| F7 | Status transitions are valid (no backward jumps) | pass/fail | `status` |
| F8 | Status matches PR state | pass/fail | `status` vs `pr_number` presence |
| F9 | `is_done()` = `merged` or `wontfix` | computed | `status` |

### 1c. Dependency Graph

| # | Check | Verdict | Feature field(s) |
|---|-------|---------|-------------------|
| F10 | All declared dependencies exist | pass/fail | `dependencies` IDs in `db.features` |
| F11 | No dependency cycles (topological sort succeeds) | pass/fail | `dependencies` across all features |
| F12 | Dependencies are closed before feature is "ready" | pass/fail | `dependencies` vs feature `status.is_done()` |

### 1d. Branch State (on Feature)

| # | Check | Verdict | Feature field(s) |
|---|-------|---------|-------------------|
| P1 | Branch is linked (`branch_sha` is Some) | pass/fail | `branch_sha` |
| P2 | Branch is not a draft | pass/fail | `draft` |
| P3 | Branch is mergeable | pass/fail | `mergeable` |
| P4 | Branch is not behind main | pass/fail | `branch_behind` |
| P5 | Branch SHA matches compliance/review markers | pass/fail | `branch_sha` vs `compliance_head_sha` / `review_head_sha` |

### 1e. CI State (on Feature)

| # | Check | Verdict | Feature field(s) |
|---|-------|---------|-------------------|
| C1 | CI checks are green | pass/fail | `ci_checks_green` |
| C2 | Tests collected > 0 | pass/fail | `ci_tests_collected` |
| C3 | Tests executed > 0 (exit 0 != tested) | pass/fail | `ci_tests_executed` |
| C4 | Tests executed == tests collected (no silent skips) | pass/fail | `ci_tests_executed` vs `ci_tests_collected` |

### 1f. Gate State (on Feature)

| # | Check | Verdict | Feature field(s) |
|---|-------|---------|-------------------|
| G1 | Compliance verdict is pass or advisory (not none, fail, or blocker) | pass/fail | `compliance_verdict` |
| G2 | Compliance marker SHA is fresh (matches `branch_sha`) | pass/fail | `compliance_head_sha` vs `branch_sha` |
| G3 | Review verdict is pass or advisory (not none, fail, or blocker) | pass/fail | `review_verdict` |
| G4 | Review marker SHA is fresh (matches `branch_sha`) | pass/fail | `review_head_sha` vs `branch_sha` |

### 1g. Merge Readiness (composite check on Feature)

`check-merge-ready` evaluates all of the above as a single verdict.
Short-circuits with `already-done` if status is terminal. Only `pass` or
`advisory` are acceptable gate verdicts (including `none` = not yet assessed).

| Reason code | Meaning |
|-------------|---------|
| `already-done` | Status is `merged` or `wontfix` (short-circuits, no other reasons) |
| `branch-is-draft` | `draft == true` |
| `acceptance-criteria-empty` | `acceptance_criteria` is empty |
| `branch-behind` | `branch_behind == true` |
| `checks-not-green` | `ci_checks_green == false` |
| `tests-did-not-execute` | `ci_tests_executed == 0` (skipped for `proposed` status) |
| `compliance-fail` | `compliance_verdict` is not `pass` or `advisory` (includes `none`, `fail`, `blocker`) |
| `compliance-stale` | `compliance_head_sha != branch_sha` |
| `review-fail` | `review_verdict` is not `pass` or `advisory` (includes `none`, `fail`, `blocker`) |
| `review-stale` | `review_head_sha != branch_sha` |
| `no-branch` | `branch_sha` is None |
| `branch-not-mergeable` | `mergeable == false` (only checked when branch is linked) |

A feature is merge-ready when the reason list is empty.

---

## 2. Phase-Level Checks

All checks operate on `Phase` and its relationship to `Feature`.

### 2a. Phase Completion

| # | Check | Verdict | Phase field(s) |
|---|-------|---------|----------------|
| PH1 | All features in phase have `status.is_done()` | pass/fail | `feature_ids` → feature `status` |
| PH2 | Phase is complete (`phase_complete()`) | computed | all features done |

### 2b. Phase Dependencies

| # | Check | Verdict | Phase field(s) |
|---|-------|---------|----------------|
| PH3 | All `depends_on` phases are complete before phase starts | pass/fail | `depends_on` → `phase_complete()` |
| PH4 | Phase is blocked (`phase_blocked()`) returns deps | computed | `depends_on` |
| PH5 | No phase dependency cycles (topological sort succeeds) | pass/fail | `depends_on` across all phases |

### 2c. Phase Parallelizability

| # | Check | Verdict | Phase field(s) |
|---|-------|---------|----------------|
| PH6 | `parallelizable` flag is set appropriately | advisory | `parallelizable` |
| PH7 | If not parallelizable, `serialization_reason` is present | advisory | `serialization_reason` |
| PH8 | `parallel_groups` features are all in this phase | pass/fail | `parallel_groups[].feature_ids` ⊆ `feature_ids` |

---

## 3. Release-Level Checks

All checks operate on `Release` and its relationship to `Phase`.

| # | Check | Verdict | Release field(s) |
|---|-------|---------|------------------|
| R1 | All phases in release are complete | pass/fail | `phase_ids` → `phase_complete()` |
| R2 | Release is ready (`check-release-ready`) | computed | all phases done |
| R3 | All features in release are in terminal status | pass/fail | phases → features → `status.is_done()` |

---

## 4. Waterfall / Execution Order

The waterfall is not an entity — it's the computed result of the dependency DAG.

| # | Check | Verdict | Source |
|---|-------|---------|--------|
| W1 | `show-waterfall` shows phases in topological order | computed | phase `depends_on` DAG |
| W2 | `show-ready` shows features with deps closed, phase unblocked | computed | feature `dependencies` + phase `depends_on` |
| W3 | Feature readiness respects both inter-phase and intra-phase deps | computed | `feature_deps_closed()` + `phase_blocked()` |

### Loop selection rules

| Rule | Description |
|------|-------------|
| Primary | First feature (plan order) with deps closed and phase unblocked |
| Speculative | Any feature (any phase) with deps closed, phase unblocked, and `parallel_safe = true` |
| Seats | 1 primary + N speculative (default N=2) |
| Spin detection | Skip if unchanged SHA for >= 3 consecutive selections |
| Exclusion | Speculative features must be in a different phase than primary |

---

## 5. CI Taxonomy (workflow-level, not yet in model)

These require a `Workflow` entity we don't have yet. Listed for completeness.

| # | Check | Verdict |
|---|-------|---------|
| T1 | Every job has a declared `CI_CLASS` | pass/fail |
| T2 | Job class matches what it actually does | pass/fail |
| T3 | Trigger/guard wiring matches the class matrix | pass/fail |
| T4 | Docs-only exception applied correctly | pass/fail |
| T5 | Code classes exclude `.md`/`.txt` via `paths-ignore` | pass/fail |
| T6 | Every language has a test-executing required job | pass/fail |

---

## 6. Review Findings (deterministic subset)

These are classification labels from review skills. Not yet modeled as entities.

| Skill | Finding Classes |
|-------|----------------|
| review-tests | `TEST_COVERAGE_MISSING`, `TEST_TRIVIAL`, `TEST_SUBJECT_MOCKED`, `TEST_COVERAGE_SKIPPED`, `TEST_FILTERED_OUT`, `TEST_ZERO_EXECUTION`, `TEST_FAILURE_SWALLOWED`, `TEST_CI_SURFACE_MISSING`, `TEST_SCENARIO_GAP`, `TEST_EXECUTION_UNVERIFIED`, `TEST_CLAIM_MISMATCH` |
| review-security | `SECURITY_<FAILURE_CLASS>` |
| review-maintainability | `MAINTAINABILITY_<FAILURE_CLASS>` |
| review-data-integrity | `DATA_INTEGRITY_<FAILURE_CLASS>` |
| review-reliability | `RELIABILITY_<FAILURE_CLASS>` |
| review-ux-safety | `UX_SAFETY_<FAILURE_CLASS>` |
| review-product | `MATCH`, `IMPLEMENTATION_GAP`, `ARCHITECTURE_DRIFT`, `DOCUMENTATION_GAP`, `PRODUCT_EVOLUTION`, `DOC_CONTRADICTION`, `UNRESOLVED_DECISION` |
| review-docs | `GAP_DOC`, `GAP_IMPL`, `STALE`, `INCONSISTENT`, `MISSING_HEADER`, `STALE_HEADER`, `MISSING_COMMENT`, `STALE_COMMENT`, `UNRESOLVED_DECISION` |
| review-economics | `ECONOMICS_<FAILURE_CLASS>` |
| review-operations | `OPERATIONS_<FAILURE_CLASS>` |
| audit-guardrails | `HOLDS`, `VIOLATED`, `UNVERIFIABLE` |

---

## 7. Agent / Loop Behavior (not yet in model)

| # | Check | Verdict | Source |
|---|-------|---------|--------|
| A1 | Worker stays in assigned worktree | pass/fail | git state |
| A2 | Default checkout is clean and on default branch | pass/fail | git state |
| A3 | No `git add .` or `--no-verify` | pass/fail | session transcript |
| A4 | Spin detected (unchanged SHA >= 3 selects) | advisory | `.agents/cache/issue-progress.json` |
| A5 | Remediation attempts within bounds | pass/fail | `.agents/cache/remediation-attempts.json` |

---

## Summary: What Maps to What

```
Feature
  ├── F1-F6    Issue compliance (headings, criteria, kind)
  ├── F7-F9    Status lifecycle
  ├── F10-F12  Dependency graph
  ├── P1-P5    Branch state
  ├── C1-C4    CI state
  ├── G1-G4    Gate state
  └── merge-ready (composite: all of the above)

Phase
  ├── PH1-PH2  Completion
  ├── PH3-PH5  Dependencies
  └── PH6-PH8  Parallelizability

Release
  ├── R1-R3    Completion

Waterfall (computed, not entity)
  ├── W1-W3    Topological ordering + readiness

[Future] Workflow   → T1-T6 (CI taxonomy)
[Future] Review     → Section 6 findings
[Future] Agent      → A1-A5 (loop behavior)
```
