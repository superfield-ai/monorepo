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
| F5 | Group assignment exists | pass/fail | feature found in some Group's `children` as a `Feature` entry |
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

## 2. Group-Level Checks

All checks operate on `Group` and its relationship to `Feature` — recursively, since a `Group`'s children can be `Feature`s or nested `Group`s. What used to be separate "Phase-Level" and "Release-Level" sections is one section now: a "release" is just a `Group` of `Group`s, a "phase" is just a `Group` of `Feature`s, and the same checks apply at either depth (see `architecture.md`'s [Generic grouping](../architecture.md#generic-grouping)).

### 2a. Group Completion

| # | Check | Verdict | Group field(s) |
|---|-------|---------|----------------|
| PH1 | All children satisfy the group's `CompletionRule` (`AllChildrenDone`/`AnyChildDone`/`NOfM`), recursing into nested `Group` children via their own rule | pass/fail | `children` → `Feature.status.is_done()` or nested `Group`'s own rule |
| PH2 | Group is complete (`group_complete()`) | computed | recursive per `completion` |

### 2b. Group Dependencies

| # | Check | Verdict | Group field(s) |
|---|-------|---------|----------------|
| PH3 | All `depends_on` groups are complete before this group starts | pass/fail | `depends_on` → `group_complete()` |
| PH4 | Group is blocked (`group_blocked()`) returns deps | computed | `depends_on` |
| PH5 | No group dependency cycles (`has_group_depends_cycle`) | pass/fail | `depends_on` across all groups |
| PH9 | No group containment cycles — a group cannot (transitively) contain itself (`has_group_containment_cycle`) | pass/fail | `children`'s `Group` entries across all groups |

### 2c. Group Parallelizability

| # | Check | Verdict | Group field(s) |
|---|-------|---------|----------------|
| PH6 | `parallelizable` flag is set appropriately | advisory | `parallelizable` |
| PH7 | If not parallelizable, `serialization_reason` is present | advisory | `serialization_reason` |
| PH8 | `parallel_groups` features are all `Feature` children of this group | pass/fail | `parallel_groups[].feature_ids` ⊆ `children`'s `Feature` entries |

---

## 3. Waterfall / Execution Order

The waterfall is not an entity — it's the computed result of the dependency DAG.

| # | Check | Verdict | Source |
|---|-------|---------|--------|
| W1 | `show-waterfall` shows root groups in topological order, recursing depth-first into each group's children | computed | group `depends_on` DAG + `children` |
| W2 | `show-ready` shows features with deps closed, direct-parent group unblocked | computed | feature `dependencies` + `group_blocked()` |
| W3 | Feature readiness respects both inter-group and intra-group deps | computed | `feature_deps_closed()` + `group_blocked()` |

### Loop selection rules

| Rule | Description |
|------|-------------|
| Primary | First feature (plan order) with deps closed and its group unblocked |
| Speculative | Any feature (any group) with deps closed, group unblocked, and `parallel_safe = true` |
| Seats | 1 primary + N speculative (default N=2) |
| Spin detection | Skip if unchanged SHA for >= 3 consecutive selections |
| Exclusion | Speculative features must be in a different group than primary |
| Scoring scope | Only groups eligible to directly hold a `Feature` (no `Group` children) participate in plan-order scoring — a group of groups never did either |

---

## 4. CI Taxonomy (workflow-level, not yet in model)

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

## 5. Review Findings (deterministic subset)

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

## 6. Agent / Loop Behavior (not yet in model)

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

Group (recursive — a "phase" and a "release" are both just Groups now,
       at conventional depths, not separate entities)
  ├── PH1-PH2  Completion
  ├── PH3-PH5, PH9  Dependencies + containment cycles
  └── PH6-PH8  Parallelizability

Waterfall (computed, not entity)
  ├── W1-W3    Topological ordering + readiness

[Future] Workflow   → T1-T6 (CI taxonomy)
[Future] Review     → Section 5 findings
[Future] Agent      → A1-A5 (loop behavior)
```
