# Which format for which kind of state

**Status:** decision, taken 2026-08-24. Supersedes the open question in
[`unix-data-store.md`](unix-data-store.md) about whether the machine-written
halves of the store should be JSONL. Every number below is reproducible with
`scripts/store-format-measure.py`; re-run it before arguing with one.

## The question

The store holds these kinds of state, and two of them are machine-written facts:

| Kind | Today | Committed? | Written by |
|---|---|---|---|
| Plan files — `features/<id>.yaml`, `groups/<id>.yaml`, `plan.yaml` | YAML, one entity per file | yes, in `<repo>.plan.git` | humans and `forgectl` |
| Derived cache — `<P>.git/forgectl/derived.json` | JSON, whole file | no | `forgectl` only |
| Node-local runtime — `<P>.git/forgectl/local.json` | JSON, whole file | no | `forgectl` only |
| CI logs — `<state>/<repo>/logs/ci/<Y>/<M>/<D>/<run>.jsonl` | JSONL, one event per line | no | `forgectl` only |
| Flow execution log — `events.jsonl` (decision 6) | JSONL, one record per line | no | the flow driver |
| flowd gate attempt log — `attempts/<execution_id>.events.jsonl` in flowd's durable store | JSONL, the same record format | no | flowd, through the flow driver |

The proposal on the table was JSONL for the machine-written halves, on two
arguments: that CI result records keyed by `(sha, workflow, image)` could merge
across nodes under `gitattributes merge=union` and never reach the semantic
merge driver, and that the derived cache could append last-wins lines instead of
rewriting whole, closing a lost-update window that whole-file rewrites leave
open.

Neither survives as a change order. The second is answered outright: the window
it describes was closed a different way and is gone (M3). The first describes a
real property of JSONL (M2) that this store has no use for, because the adopted
CI result layout already avoids the conflict by giving each result its own file.

## What was measured

Live plan (34 active feature records) and a 1000-record corpus grown from it.
`scripts/store-format-measure.py`, this host, 2026-08-24.

### M1 — Diff granularity of a one-field edit

`risk` changed on `ci-runs-unconfined`, a 6,632-byte record, rendered three ways:

| Format | +lines | -lines | Bytes a reviewer must read to see the change |
|---|---|---|---|
| YAML, one file per entity | 1 | 1 | **14** |
| Pretty JSON, one file per entity | 1 | 1 | 24 |
| JSONL, one line per entity | 1 | 1 | **13,170** |

All three report "one line changed". Only the byte count says what actually
happened: JSONL rewrites the whole entity as one line, so a one-field edit
presents as 13KB of churn with the change somewhere inside it. **Line counts are
the wrong metric for this question**, which is why the original spec's appeal to
per-field granularity was right for the wrong reason: pretty JSON matches YAML
here almost exactly (24 bytes vs 14), and block scalars — YAML's stated
justification — are exercised by nothing, since no prose field in the live plan
contains a newline.

### M2 — Two nodes appending CI result records concurrently

Two branches each append one result record to a base of one, then merge:

| Format | Merge | Records surviving |
|---|---|---|
| JSONL with `merge=union` | clean | **3/3** |
| JSONL without `merge=union` | CONFLICT | 0/3 |
| Pretty JSON, whole file | CONFLICT | 0/3 |
| YAML, whole file | CONFLICT | 0/3 |

Union merge is not a property of JSONL — it is a property of *append-only lines
under a gitattribute* — and no whole-file format can have it. Concurrent appends
from two nodes merge with no driver, no conflict and no loss.

What this does **not** establish is that forgectl needs it. The adopted design
already avoids that conflict by path rather than by content:
[`multimaster-forge.md`](multimaster-forge.md) stores each result at
`ci/<sha>/<workflow>/<step>.yaml`, keyed by `(sha, workflow definition hash,
image digest)`, so two nodes recording different results write different files
and never meet. One entity per file is the same rule doing the same job. M2
therefore describes the fallback if results are ever *consolidated* into one
file — see decision 5.

### M3 — Concurrent whole-file writers, against the real binary

The lost-update premise, tested directly: N concurrent `forgectl set-branch`
processes against one store, counting how many branch SHAs survive in
`derived.json`.

| Concurrency | Non-zero exits | SHAs that survived |
|---|---|---|
| 10 | 0 | **10/10** |
| 24 | 0 | **24/24** |

Zero lost updates. The window is not open. `sidecar::write` merges each file
entry-by-entry against what is on disk and publishes it with a compare-and-swap
that re-reads immediately before the `rename` and recomputes when the bytes
moved (`MERGE_ATTEMPTS = 32`). The doc comment on that function records what the
same probe did before it existed: *"Ten concurrent `forgectl set-branch` processes
lost nine of the ten branch shas, every round."* That is now 0 of 24.

**So the second argument for JSONL is answered, and the answer is not a
format.** `concurrent-save-fanout-flake` closed the window with a merge protocol,
and switching to append-only lines today would buy nothing while adding a
compaction problem — an append-only cache grows without bound and has to be
rewritten whole eventually, which is the operation being avoided.

### M4 — Parse cost per format

Each format parsed by its standard C parser. This measures the *formats*, not
the shipped Rust path (M5 does that):

| Records | YAML | Pretty JSON | JSONL |
|---|---|---|---|
| 34 | 82.3 KiB, 9.62 ms | 90.2 KiB, 0.31 ms | 82.9 KiB, 0.45 ms |
| 1000 | 2,421 KiB, 259.60 ms | 2,653 KiB, 10.94 ms | 2,440 KiB, 15.60 ms |

YAML costs 24-30x what JSON costs to parse, at both sizes. Size on disk is
within 10% across all three, so the greppability argument costs nothing in bytes
and something real in CPU.

### M5 — The shipped path, end to end

`forgectl show-plan` against a real YAML store, wall time including process start:

| Feature files | show-plan |
|---|---|
| 35 | 12.0 ms |
| 1001 | 185.2 ms |

The Rust reader (`serde-saphyr`) parses 1000 records, folds the DAG and renders
the plan in less time than PyYAML takes to parse the same records — so M4's YAML
column is a pessimistic bound on the shipped cost, not a measurement of it.

## The decision

**Per kind of state, because [`unix-data-store.md`](unix-data-store.md)'s rule is
"split state by lifetime and authority, not by struct" — format follows the kind
of state, and the answer is allowed to differ per kind.**

1. **Plan files stay YAML, one entity per file. No change.** M1 settles it: a
   one-field edit must stay a one-field diff, and JSONL costs 13,170 bytes of
   churn to YAML's 14. Pretty JSON would serve nearly as well (24 bytes), but
   "nearly as well" does not justify rewriting the store, the emitter and
   `plan-file-format`'s accepted criteria. Note for the record that the reason
   given for YAML at the time — block scalars for prose — is exercised by
   nothing in the live plan; the reason it is *right* is per-field diff
   granularity, which pretty JSON also has. If that emitter is ever rewritten
   for another reason, this stops being a tie-break worth defending.

2. **`derived.json` stays whole-file JSON. No change.** M3 shows the
   lost-update window that motivated appending is closed, at 24 concurrent
   writers, by merge + compare-and-swap rather than by format.

3. **`local.json` stays whole-file JSON. No change.** Same protocol, same
   result, and it is the only copy of every flow transcript — a format change
   here trades a solved problem for an unsolved compaction one.

4. **CI logs stay JSONL under one root. No change.** Already the shape
   implementer rule 3 requires. Cost accounting follows the same decision:
   each completed run adds one `kind: ci_cost`, `format_version: 1` line to its
   existing run file. That line is self-contained — verdict; workflow,
   workflow hash, step and image key; nullable wall/CPU/memory/worktree-layer/
   container-layer/total-disk measurements — so `forgectl ci cost` never has
   to join it to a `run_start` line that may be missing. It inherits the same
   compression and whole-day retention automatically. Cost does not enter a
   plan file or the shared per-step result store: it is a machine-written fact
   about the node that executed the container.

5. **Cross-node CI result records stay one file per `(sha, workflow, step)`.
   No change, and no JSONL.** This is where the proposal aimed, and measuring
   it changed the answer rather than confirming it. Nothing is shared today —
   CI verdicts live in node-local `derived.json`, which
   [`multimaster-forge.md`](multimaster-forge.md) marks *never synced* — and
   when they do become shared, the adopted layout gives them a file each at
   `ci/<sha>/<workflow>/<step>.yaml`. Two nodes then write different paths, so
   there is no conflict for `merge=union` to resolve: the one-entity-per-file
   rule already bought what JSONL would have bought, without giving up per-record
   diffs.

   **The contingency, and it is the only live one.** If those per-step files are
   ever consolidated — one file per SHA or per feature, for read cost or
   directory size — that file is JSONL with `*.jsonl merge=union` in the plan
   repo's `.gitattributes`, on M2's evidence, and never whole-file YAML or JSON.
   Recorded as an acceptance criterion on `ci-results-keyed-by-config` (E6),
   the feature that first makes results shared state, rather than as a feature
   of its own: it is a constraint on how that work stores its records, not work
   that stands alone.

6. **A flow execution's event log is JSONL: `events.jsonl`, one record per
   line.** The pure format lives in `forge-flow-model`'s `event_log` module
   (`encode_line`, `decode_line`, `fold`). The first host to write the file is
   `workctl flow run --once`, through `forge-flow`'s `FileLog`. forgectl CI
   writes one too, in a job run directory: one log for the run, in sections, one
   section per job attempt, each opened by a `started` event whose execution id
   is `<commit>:<workflow hash>:<job>#<attempt>` (`forge_flow_model::fan_out`). It appends each
   record whole with a newline, and replay ignores a last line with no newline
   and cuts it off. Other hosts keep the `flow_executions` rows as the snapshot
   until they move onto the driver. The format is fixed now
   so that the log is stable when the first host writes it.

   **Decision (10 November 2026, `workctl-loops-on-the-flow-driver`): workctl's
   record stays the row, and the driver is seeded from it.** This settles open
   question 2 of the control flow design, running executions at the cut-over.
   `workctl flow auto`, `work`, `loop`, `loop --parallel` and `run` advance on
   the driver through `RowLog`, a `LogStore` whose log is the execution's
   `flow_executions` row. An execution that was in flight when the new build
   started is not copied into an `events.jsonl`, and it does not finish on the
   old loop, because the old loop is deleted. The driver asks the store for a
   seed when the log is empty. `RowLog` answers with `ExecState::adopt`: the row's
   current step in flight under the next attempt number, the row's budget, spend
   and halt carried over. No `started` event is appended, and the driver writes
   every step back to the same row. Reasons, from canon: (1) the row is the only
   record `status`, the execution map, resumable workers and the round judge
   read, and a second record that could disagree with it is the way a step is
   advanced twice or stranded; (2) a replay of the row into events cannot be
   exact, because the row keeps each reply cut to 4000 characters and a replay
   that reduced a cut `expect: json` reply could route differently; (3)
   `flow_advance` already projects `reduce` onto the row through the same
   `adopt` call, and parity tests hold both to one result; (4) the file log is
   still the host of `workctl flow run --once`, which has no row, so nothing in
   step 7 changes. The cost is that workctl has no log to replay after a
   SIGKILL. That is the behaviour step 7 documents for the vendor and run
   ports: neither honours the attempt key, the vendor policy walk recovers a
   reply it already recorded, and `tool_step` reuses a run outcome it already
   recorded. Moving workctl's record from the row to the log is a later step, and
   it would add one event that carries a row (an `adopted` event) rather than
   replay one. `one_driver` covers the cut-over: an execution recorded two steps
   in by the old loop finishes exactly once, and
   `ctl/scripts/defeat-one-driver.sh` makes the driver start it over to show the
   test fails.

   One line is one JSON object with no newline inside it. Every line has `seq`,
   its position from 0, and exactly one of `event` or `command`, which names the
   record's kind.

   | `event` | Other keys |
   |---|---|
   | `started` | `exec_id`; `budget` (`max_tokens`, `max_usd`, each nullable); `strategies` (step id to `{"strategy": "once" \| "retry" \| "fan_out" \| "wait_until"}`, `retry` also has `max_attempts`); `now` |
   | `step_finished` | `key`; `verdict` (`finished`, `failed`, `refused`); `reply`; `spend` (`tokens`, `usd`); `node`; `now` |
   | `timer` | `key`; `now` |
   | `child_finished` | `key`; `outcome` |
   | `feedback` | `note` |
| `judged` | `reason` (a judge outside the engine, the spin check, found the execution stuck: it halts with `JudgedStalled`) |
| `step_pending` | `key`; `handle` (a port started outside work for the in-flight command and has no answer yet; the step stays in flight, and a reissue carries the handle) |

   | `command` | Other keys |
   |---|---|
   | `run_step` | `key` |
   | `kill` | `key` |
   | `start_child` | `key`; `flow_id` |
   | `set_timer` | `key`; `minutes` |
   | `halt` | `reason` (`"BudgetExhausted"` or `{"JudgedStalled": {"reason": …}}`) |
   | `done` | `outcome` (nullable) |

   `key` is the attempt key: `{"exec_id", "step_id", "attempt"}`. The attempt
   number starts at 1 and only rises, so replay reissues a command under the key
   it first carried. State is a fold of the `event` lines through `reduce`. A
   fold ignores `command` lines, because `reduce` derives them again from the
   events, so a log cut between an event and its commands still replays. A line
   that names an event or a command this build does not know is refused by that
   name, and the log is not half-read. A reader ignores keys it does not know,
   per implementer rule 4. Floats decode to the exact value they encoded.

## Checked against the five implementer rules

[`unix-data-store.md`](unix-data-store.md) ends with five rules. This decision
is checked against each rather than assumed compatible:

1. *Human-authored and machine-churned state go in different files.* Unchanged
   and reinforced — the decision keeps derived state out of plan files, which is
   why it can answer the two halves differently at all.
2. *Derived state is never written to plan files, and deleting a cache is always
   safe.* Unchanged. Keeping `derived.json` whole-file does not make it less
   deletable; M3 is about not losing writes, not about durability.
3. *The hot range of logs stays plain, uncompressed JSONL under one root.*
   Unchanged, and decision 4 is this rule restated.
4. *Every file carries a format version and readers ignore what they don't
   know.* Unaffected — no format changes, so no version moves.
5. *No format that requires our binary to read it.* Satisfied by all four
   formats involved; JSONL under `merge=union` (decision 5) is `cat`-able and
   `git diff`-able like the rest.

No rule is contradicted, and none is silently relied on.

## What would reopen each of these

- **Plan files → another format.** `show-plan` stops being perceptibly instant
  and profiling blames YAML parsing rather than process start. M5 is the
  baseline to compare against: 12.0 ms at 35 features, 185.2 ms at 1001. This
  is the trigger [`unix-data-store.md`](unix-data-store.md) already names, now
  with numbers attached.
- **`derived.json` → append-only.** M3 loses a single update at any
  concurrency, or `MERGE_ATTEMPTS` is observed to run out. Re-run M3 with
  higher N before believing either.
- **`local.json` → append-only.** Flow transcripts grow large enough that
  rewriting the file per agent step is measurable on the write path.
- **CI results → JSONL.** Per-step result files are consolidated into one file
  per SHA or per feature. That is the moment M2 applies: the consolidated file
  is append-only lines under `merge=union`, never whole-file YAML or JSON.
- **CI logs → anything else.** `grep -r` over the log root stops being how a
  flake is looked up.

## Reproducing

```bash
scripts/store-format-measure.py            # resolves the plan and binary itself
scripts/store-format-measure.py --keep     # leaves the temp corpora in place
```

It samples real records from the plan store when one is present and synthesises
them when not, so it reproduces on a fresh clone, and it resolves through the
git common dir so it works from a linked worktree as well as the main checkout.

## See also

- [`unix-data-store.md`](unix-data-store.md) — why the store is files at all,
  and the five rules this decision is checked against.
- [`multimaster-forge.md`](multimaster-forge.md) — the plan repo layout and the
  merge driver these formats determine the work of.
