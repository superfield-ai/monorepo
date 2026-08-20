# Plan: forgectl v2 — Local Forge

## Premise

forgectl is the local coordination layer for AI agents working on
software projects. It replaces Superfield's GitHub-dependent shell scripts and
TypeScript CLI with a single Rust binary. There is no GitHub API interaction —
all state lives in the local database and local git. PRs are local branches
tracked in the DB.

---

## 1. Data model changes

### 1a. Rename PR fields → local branch fields

The current `Feature` has GitHub-centric PR fields. Rename them to reflect
local-only semantics:

| Current | New | Notes |
|---------|-----|-------|
| `pr_number: Option<u32>` | **remove** | No PR number — branch is the unit |
| `pr_head_sha: Option<String>` | `branch_sha: Option<String>` | HEAD SHA of the feature branch |
| `pr_is_draft: bool` | `draft: bool` | Local draft flag (default: true) |
| `pr_mergeable: bool` | `mergeable: bool` | From `git merge-tree` dry-run |

This affects:
- `forge-core/src/types.rs` — Feature struct
- `forge-core/src/dag.rs` — check_merge_ready reason codes
- `forge-core/src/db.rs` — test helpers
- `forge-workflow/src/lib.rs` — sync_branch
- `src/main.rs` — Commands enum (SetPr →SetBranch), execute_command, tests
- `architecture.md` — data model section
- `deterministic-checks-catalog.md` — P1-P4 become local checks

### 1b. Add auto-loop state fields to Database

| Field | Type | Purpose |
|-------|------|---------|
| `select_history: Vec<SelectRecord>` | Vec | Last N selections for spin detection |
| `remediation_attempts: HashMap<String, u32>` | Map | Per-feature remediation counter |

`SelectRecord`:
```rust
pub struct SelectRecord {
    pub feature_id: String,
    pub branch_sha: String,
    pub timestamp: u64,
}
```

### 1c. Add feature intake fields

No new fields needed — existing `Feature` covers it. The intake flow is:
validate input → insert into DB → assign to phase.

---

## 2. New features — Tier 1 (auto loop essentials)

### 2a. Real merge-ready gates

**File**: `forge-core/src/dag.rs` — `check_merge_ready()`

Current implementation checks DB fields. Needs additional checks:

| Reason code | Current | New |
|-------------|---------|-----|
| `already-done` | yes | unchanged |
| `pr-is-draft` | yes | rename to `branch-is-draft` |
| `checks-not-green` | yes | unchanged |
| `tests-did-not-execute` | yes | unchanged |
| `compliance-fail` | yes | unchanged |
| `compliance-stale` | yes | rename sha check to `branch_sha` |
| `review-fail` | yes | unchanged |
| `review-stale` | yes | rename sha check to `branch_sha` |
| `no-pr` | yes | rename to `no-branch` |
| `pr-not-mergeable` | yes | rename to `branch-not-mergeable` |
| **new** `acceptance-criteria-empty` | — | `acceptance_criteria.is_empty()` |
| **new** `branch-behind` | — | feature branch is behind main |

New CLI: `check-merge-ready <id>` returns all reason codes.

### 2b. Worktree lifecycle

Currently `forge-git` has worktree primitives (create/remove/list). Need
orchestration layer in `forge-workflow`:

| Command | What it does |
|---------|-------------|
| `ensure-worktree <feature>` | Create worktree + branch from main if not exists. Set `branch_sha`. |
| `find-worktree <feature>` | Show worktree path for a feature (read-only). |
| `cleanup-worktrees` | Remove worktrees whose feature is `merged` or `wontfix`. |
| `worktree-status` | Show dirty/detached/existence for all feature worktrees. |

### 2c. Selection with phase-walk + speculative

**File**: `forge-core/src/dag.rs` — `select_next()`

Current: scores by phase position + risk. Missing:
- Speculative selection: features with `parallel_safe = true` in any phase
  whose deps are closed (not phase-gated)
- Primary selection: first feature in plan order (phase topo → feature order)
  with deps closed and phase unblocked
- Seats: 1 primary + N speculative (configurable, default 2)
- Spin detection: skip if `branch_sha` unchanged for >= 3 consecutive selects

New function: `select_batch(db) -> Vec<String>` returns primary + speculative.

---

## 3. New features — Tier 2 (useful automation)

### 3a. Auto loop phases

Current `Tick`: sync-all → select-next → report.
Target (from `run.sh`):

```
Phase 1: Cleanup
  - cleanup-worktrees (merged features)
  - invalidate-speculative (rebase branches behind main)

Phase 2: Select
  - select_batch() → primary + speculative list

Phase 3: Prep
  - ensure-worktree for each selected feature
  - rebase if behind main

Phase 4: Dispatch
  - Report what to work on (agent picks up from here)

Phase 5: Compact
  - (agent commits, then this phase would commit/push — deferred for now)

Phase 6: Idle
  - idle-work: suggest what to unblock
```

New command: `tick-v2` (replaces `tick` when ready).

### 3b. Feature intake (local)

| Command | What it does |
|---------|-------------|
| `validate-feature <json>` | Validate required fields, check no duplicates in DB |
| `intake-feature <json>` | validate → insert into DB → return feature ID |

No GitHub issue creation. The DB is the issue tracker.

### 3c. Remediation ladder

| Command | What it does |
|---------|-------------|
| `remediate <feature>` | Check merge-ready reasons, attempt fixes |
| `remediation-status <feature>` | Show attempt count, last attempt time |

Fix attempts per reason code:
- `branch-not-mergeable` → rebase + force-push (max 3 attempts)
- `checks-not-green` → re-run CI command
- `compliance-fail` / `compliance-stale` → re-run compliance command
- `review-fail` / `review-stale` → re-run review

After 3 failed attempts: mark as "needs human intervention", skip in selection.

---

## 4. New features — Tier 3 (quality of life)

### 4a. Spin detection

Track in `Database.select_history`:
- After each `select_batch`, record feature ID + branch SHA
- Before selecting, check if feature's SHA is unchanged for >= 3 consecutive
  selections
- If spinning: skip feature, log warning, suggest remediation

### 4b. Idle work suggestions

| Command | What it does |
|---------|-------------|
| `idle-work` | If nothing ready: show blocked features + what's blocking them |
| `unblock-suggestions` | For each blocked feature, show the specific dependency to close |

### 4c. State summary / dry-run

| Command | What it does |
|---------|-------------|
| `status-summary` | Counts by status, phase completion, release readiness (exists) |
| `dry-run <feature>` | Show what would happen if we merged (all merge-ready checks) |
| `waterfall` | Show phases in topological order with feature readiness (exists) |

---

## 5. Commands to remove

These reference GitHub and should be deleted:

| Command | Reason |
|---------|--------|
| `SetPr` | Replaced by `SetBranch` (sync-branch does this automatically) |
| `SetCi` | Replaced by `RunCi` (runs user-defined script) |
| `SetCompliance` | Replaced by `SyncCompliance` |
| `SetReview` | Replaced by `SyncReview` |

---

## 6. Commands to rename

| Current | New |
|---------|-----|
| `SetPr` | `SetBranch` (auto-detects from git) |
| `SyncBranch` | `sync-branch` (already local, keep) |
| `MergeFeature` | `merge-feature` (already local, keep) |

---

## 7. Files to modify

### forge-core
- `types.rs` — rename PR fields on Feature
- `model.rs` — no changes
- `db.rs` — add `select_history`, `remediation_attempts` to Database; update
  tests
- `dag.rs` — expand `check_merge_ready`, add `select_batch`, add `acceptance
  criteria` check

### forge-git
- `lib.rs` — no changes needed (primitives are sufficient)

### forge-ci
- `lib.rs` — no changes needed (script-based)

### forge-workflow
- `lib.rs` — add worktree lifecycle functions, expand `run_ci`/`sync_all`

### src/main.rs
- Commands enum — add new commands, rename SetPr/SetCi/SetCompliance/SetReview
- execute_command — implement new commands
- tests — update for renamed fields, add new test cases

### Docs
- `architecture.md` — update data model, command tables, CI section
- `deterministic-checks-catalog.md` — update reason codes, add new checks

---

## 8. What we are NOT building

From the superfield/prompts analysis, these are explicitly out of scope:

- GitHub API integration (no `gh` CLI calls)
- Issue creation/editing/commenting
- PR creation/editing/merging on GitHub
- Plan tasklists (GitHub Issues as Release→Phase→Feature hierarchy)
- CI taxonomy (GitHub Actions workflow grading)
- SHA-pinned compliance/review markers in GitHub comments
- Decision/blocker filing (GitHub Issues)
- Scout/seam-report system
- Vendor adapter system
- Worker prompt dispatch (agent does its own thing)
- Loop grading / session transcript analysis

---

## 9. Implementation order

### Phase 1: Data model cleanup (no new features)
1. Rename PR fields → local branch fields
2. Update all references across crates
3. Run tests, fix breaks
4. Update docs

### Phase 2: Tier 1 essentials
1. Expand `check_merge_ready` with acceptance criteria + branch-behind checks
2. Add worktree lifecycle commands (ensure/find/cleanup/status)
3. Implement `select_batch` with primary + speculative + spin detection

### Phase 3: Tier 2 automation
1. Implement tick-v2 with full phase loop
2. Add feature intake (validate + insert)
3. Add remediation ladder with attempt tracking

### Phase 4: Tier 3 polish
1. Add idle work / unblock suggestions
2. Add dry-run command
3. Polish status-summary
