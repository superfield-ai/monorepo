# Sharp Projections — Continuous Speculative Merge

Reference for `crates/sharp/src/projection_git.rs`. The design of record is [`git-backed-design.md`](./git-backed-design.md) §6, §6.1 and §6.2; this document explains the lifecycle and points at the tests that prove it. Where the two differ, `git-backed-design.md` wins. The Postgres `projections.rs` this file once described is deleted (§14), with its `sharp.projections` table, stale trigger and `stale` status.

---

## Problem Statement

The Git pain Sharp targets is the **rebase on `main`**. As a target advances, a feature branch falls behind; eventually someone must rebase, resolve conflicts, and force-push. History is rewritten, signatures break, reviews are invalidated — and for an autonomous-agent harness there is no human in the loop to drive the resolution.

Sharp eliminates the rebase: the merged view is kept as a _projection_, not as a state of the feature branch. The feature's commits, ids and signatures stay stable; merge churn lives elsewhere.

---

## Core Concepts

A **projection** is the merge of a branch over a target, kept as a commit under `refs/sharp/projections/<target>/<branch>` (a `/` in either name is encoded as `%2F`). Its parent is the branch tip. Its message names the target tip and the merge base. A conflict note under `refs/notes/sharp/conflict` records the status and the terms.

There are two statuses (§6.2 item 1):

- **`clean`**: every path merged, and the honesty rule (§6.2 item 8) found nothing the gate would refuse. The tree holds both sides' edits.
- **`dilemma`**: at least one path is still a **term** (§6.1): the base, ours and theirs blob ids, a classification, and a term id hashed from the three ids. The commit and ref are still written, so the dilemma tree is addressable.

There is no `stale` status and no `error` status. A ref that does not resolve fails the call with `ref_not_found` (exit 1) and writes nothing.

---

## Lifecycle

**Compute** ([`compute`]):

1. Find the **true merge base** of the branch tip and the target tip (`gitlib::merge_base`). Never the target tip: a target-as-base merge sees no target change and silently drops the target's edits to shared paths.
2. Run the library's three-way tree merge over that base.
3. Run the Tier-1 ladder on each conflicted path, then apply memoized resolutions (`refs/notes/sharp/resolutions`) by term id.
4. Run the whole-tree rungs: symbol-rename propagation, resource interference, and the honesty rule.
5. Write the commit (stamped with the later tip's time, so the same inputs give the same id), move the ref by compare-and-swap, write the note, and log the move only if the ref changed.

**Staleness.** Sharp owns every ref move, so the verb that moves a ref deletes the projections that name it ([`invalidate`]). `land`, `undo` and `push` call it. No trigger and no background job runs.

**Lazy recompute.** [`ensure`] reuses the stored projection when its note's branch and target tips equal the current tips, and recomputes otherwise. A tip moved by a verb that does not invalidate, such as `write-changeset`, is caught here. `dilemma` and `land` read through `ensure`; the `projection` verb always recomputes.

**Resolution.** `sharp dilemma <branch>` prints the terms with the three sides. `sharp resolve <term> <file>` writes a resolution changeset on the branch, memoizes the term, and recomputes. Every later projection that meets the same three blobs applies the memo without asking.

---

## API / Interface

- CLI: `sharp projection <branch> [--target <ref>]` prints `{status, commit, tree, target, branch, base, ref, terms}`; exit 0 on `clean`, 2 on `dilemma` (§10).
- Rust: `compute`, `ensure`, `invalidate`, `list`, `load_note`, `merge_with_ladder` (used by `land --fission`), `memo_get` / `memo_set`.

```rust
let p = projection_git::ensure(&repo, "feat/x", "main")?;
if p.is_clean() {
    // p.tree holds both sides' edits; p.commit is the projection commit
} else {
    // p.note.terms lists the unresolved paths
}
```

---

## Tests

`crates/sharp/tests/projection_lifecycle.rs` runs in the `ci` gate and covers each lifecycle step:

- both sides edit one file on different lines: `clean`, and the tree holds both edits, over the fork-point base;
- both sides rewrite the same line: `dilemma` with one term, the ref and note written, and exit 2 from `finish`;
- the target edits a shared file after the fork: the edit is kept;
- unchanged tips reuse the stored projection; a target move plus `invalidate` deletes it; the next `ensure` recomputes against the new tip; a moved tip with no invalidation is recomputed too;
- a missing branch or target is `ref_not_found` and writes no projection.

Replacing the merge base with the target tip fails four of the five. `tests/projection_id.rs` covers the commit id, and the unit tests in `projection_git.rs` cover the ladder, memos and invalidation.

---

## Tradeoffs

A recompute is one tree merge plus the ladder on conflicted paths only, so it is cheap enough to run on demand (§6). Invalidation is a ref delete per dependent projection. Concurrent recomputes of the same inputs write one commit and log one move.

---

## Known Limitations

- `sharp watch`, which would recompute on every ref move, exits 64 (§16.2).
- A branch and target with no common ancestor merge with no base; the honesty rule's gate check is skipped then.
