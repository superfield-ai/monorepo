# CI strategy

This is the CI plan of 21 December 2026 on one page. The owner's words and the decisions are in "CI plan, decided 21 December 2026" in section 4 of [docs/engineering-strategy.md](../engineering-strategy.md). Where this page and that section differ, the section wins.

Each rule below says whether it is in force today. A rule that is not in force names the feature that puts it in force. [What is in force](#what-is-in-force) is the summary. `scripts/check-ci-strategy.sh` holds this page, the strategy and the agent instructions together. It runs in the `fast` gate.

## Goals

- No software CI runs for a docs change.
- An ordinary code change lands on the fast gate alone.
- The tests that do run are the smallest set the dependency tree of the change reaches.
- A prior result on the same tree is reused.
- A rerun runs only the checks that failed.

The model is the CI of the Carbonext monorepo: paths pick the lanes, documents never widen a lane, document statements that tests read are checked with no build, and minutes spent on an already green tree are measured.

## The lanes

A change takes one of two lanes.

- **docs.** Every changed path is a document: it matches the `docs` profile globs in `.forgectl.yaml`, and no shipped code embeds it.
- **code.** Everything else. A document that shipped code embeds is code. An empty change list and an unreadable trunk are code.

Documents never widen a lane. A change with one Rust file and ten documents is a code change that tests what the Rust file reaches.

In force. `bash scripts/ci-scope.sh` prints `lane=docs` or `lane=code` as its first line, then one line per path that made the change code. `bash scripts/ci-scope.sh --changed FILE` answers for the path list in `FILE`. It reads the document globs from trunk, so a branch cannot lighten its own lane. It reads the embeds from trunk and from the working tree. Every doubt is code. Feature: `ci-docs-lane-without-cargo-and-docs-only-refusals`.

An embed is tests-only when one of these holds. Every other embed is shipped.

- Its `.rs` file is under a `tests/` or `benches/` directory.
- Its `.rs` file is named `tests.rs` or `*_tests.rs`.
- The embed is inside an item marked `#[cfg(test)]`.

`bash scripts/ci-scope.sh --embeds` lists every embed of a document with its kind.

`bash scripts/ci-gates.sh lane` runs the lane of the change. The docs lane is `bash scripts/ci-gates.sh docs`: the checks of `fast` that call no cargo. A cargo call fails it. The code lane is `fast`.

Two refusals hold a docs change to its lane. `CI_DOCS_GUARD=off` turns both off.

- `bash scripts/gate-packages.sh <package>...` prints `gate-packages: refused: docs-only change` and exits 2 before any run starts.
- A Claude Code hook of the forgectl plugin refuses `cargo test`, `scripts/gate-packages.sh`, and the `ci`, `ctl`, `platform`, `full` and `wham` modes of `scripts/ci-gates.sh`. It takes force on a host once the plugin version that carries it is installed (0.33.40).

## The doc-facts check

Some Rust tests read a document and compare a statement in it with code. A docs lane with no cargo skips them. The doc-facts check, `scripts/check-doc-facts.sh`, checks such statements with no build. It keeps one row for each reader. `mirrored` means the check compares the same statements without a build. `code-lane` means the Rust test is the only check. That test runs when a code change next reaches its package, and at the release gate. So a document edit can break a `code-lane` reader unseen until then. `bash scripts/check-doc-facts.sh --list` prints the rows. The check fails when a reader has no row, or a row has no reader. Every mode of `scripts/ci-gates.sh` runs it. In force. Feature: `ci-docs-lane-without-cargo-and-docs-only-refusals`.

## Tree proofs

A passing check records a proof of the exact tree and toolchain it ran on. A later run on the same tree ends that check `reused`.

- In force today, for gate steps run through `scripts/ci-image-hand-run.sh` only ("Result reuse on an identical tree is on" in [the strategy](../engineering-strategy.md)).
- Planned: proofs for host runs, keyed by tree, host toolchain and step, and one proof per passing test binary of a package job. A proof from the CI image is never reused on the host, or the other way round. Feature: `ci-tree-proofs-failed-only-reruns-and-closure-selection`.

forgectl's own reuse across different trees stays in shadow mode ("Per-check evidence carry-forward" in [the strategy](../engineering-strategy.md)).

## Failed-only reruns

A rerun after a failure starts only the checks that have no pass. A package job where one test binary of many failed reruns that binary, not the whole selection. Feature: `ci-tree-proofs-failed-only-reruns-and-closure-selection`. Not in force today: a rerun of `scripts/gate-packages.sh` covers the whole selection.

## The smallest test set

A code change tests the packages it changes and the packages that depend on them.

- In force today: `ci/select-packages.sh` picks by the package graph ("Package-scoped merge runs" in [the strategy](../engineering-strategy.md)).
- Planned: a package job starts only the test binaries whose inputs changed since a recorded pass. Feature: `ci-tree-proofs-failed-only-reruns-and-closure-selection`.
- In force today: a document outside every package selects only the packages that embed that exact file or declare it. A document no package embeds or declares selects no package. Feature: `ci-select-packages-doc-edit-scope`.

## Measuring waste

An append-only ledger records every gate run made by hand. `bash scripts/ci-waste.sh report` reads it. In force. Feature: `ci-run-ledger-and-waste-report`.

The ledger is `~/tmp/monorepo-ci-ledger/ledger.tsv` on each host. `CI_LEDGER_FILE` names another file. Each line is one check of one run: a step of `scripts/ci-gates.sh`, or a package run of `scripts/gate-packages.sh`. `scripts/ci-waste.sh` lists the nine fields. Three rules make the numbers honest:

- Only a line that reads `ok` is a pass. A check that was refused, was killed, ran no test, or whose tree changed under it reads `refused`, `killed`, `empty` or `void`.
- The job of every run that `scripts/gate-packages.sh` starts is `packages`, its fast gate included.
- The lane is `unknown` on a tree with no lane picker.

The report prints minutes, with one decimal:

- By lane, and by job.
- On a tree that already had a pass. A `ran` line counts when an earlier line holds the same tree, job and check with `ok`. A `reused` line never counts.
- Of package jobs on docs-only changes.
- With lane `unknown`, so a number is not read as complete when it is not.

`--since YYYY-MM-DD` leaves out older lines. `--ledger FILE` reads another file. The report counts and names each line it cannot parse.

The ledger measures only. No gate reads it. A failed append prints one warning and changes no exit code. `CI_LEDGER=off` appends nothing. A run of `forgectl run-ci` appends nothing, because its container has no host store.

## Landing evidence

A landing on a lane proof reads one line:

```text
gate-lane <pass|fail> lane=<docs|code> sha=<sha> tree=<tree> time=<time>
```

`sha` is the HEAD commit. `tree` is the tree id of HEAD. `time` is UTC, as `scripts/gate-packages.sh` writes it. The line has no other key. `bash scripts/ci-gates.sh lane --evidence FILE` writes it to stdout and appends it to `FILE`.

A `lane=code` pass satisfies any change. A `lane=docs` pass satisfies only a change the lane picker calls docs.

forgectl decides the needed lane itself. It takes every path that differs between the trunk commit the batch was composed on and the batch tip. The change needs `docs` only when both of these hold:

- Every path matches the globs of the profile named `docs` in trunk's `.forgectl.yaml`.
- Trunk's `scripts/ci-scope.sh` exits 0 and prints `lane=docs` first.

Anything else needs `code`. forgectl writes trunk's copy of the picker to a scratch file outside the repository. It runs `bash <copy> --changed FILE` in the checkout at the batch tip, with `CI_TRUNK` set to that trunk commit. So the picker must find the repository from its working directory, not from its own path. It must need no other file beside it.

These lines are refused, and nothing is recorded:

| Refusal               | Cause                                                                        |
| --------------------- | ---------------------------------------------------------------------------- |
| `batch-lane-mismatch` | A `lane=docs` pass on a change that needs `code`. It names up to five paths. |
| `batch-lane-no-scope` | A `lane=docs` pass on a trunk with no `scripts/ci-scope.sh`.                 |
| `batch-lane-unknown`  | A lane other than `docs` or `code`.                                          |
| `sha mismatch`        | The line names another commit than the batch tip.                            |
| `tree mismatch`       | The line names another tree than the batch tip's.                            |
| `malformed`           | A key is missing, repeated or unknown, or the verdict is another word.       |

A `gate-lane fail` line for the tip is recorded, and the batch reads red.

`bash scripts/integration-batch.sh accepts-lane` is the landing probe. It exits 0 when the forgectl on `PATH` accepts a `gate-lane` line, and 2 with a named message when it does not.

The landing on a lane proof is built (`forgectl-landing-accepts-lane-proof`). It takes force on a host once a ctl build that carries it is on `PATH`. The command that writes the line is built (`ci-docs-lane-without-cargo-and-docs-only-refusals`). It refuses a tree with uncommitted or untracked files with exit 2. It writes no line and exits 3 when `HEAD` or a tracked file changed during the run. The forgectl on `PATH` today (0.25.0) accepts only a `gate-packages` line. So a code change keeps today's landing: one package job on the batch tip, then `bash scripts/integration-batch.sh land --evidence <file>`.

### Landing a docs-only change today

A docs-only change lands by the owner's override of 21 December 2026. No package job runs.

1. Merge `main` into the branch, so trunk can fast-forward to it.
2. Run the document checks on the branch. All four exit 0.
   - `bash scripts/check-doc-prettier.sh`
   - `bash scripts/check-doc-conformance.sh`
   - `bash scripts/check-landing-instructions.sh`
   - `bash scripts/check-ci-strategy.sh`
3. Fast-forward trunk: `~/.agents/scripts/_shared/principal-guard.sh advance --to <sha>`.

The fast-forward moves trunk only. It records nothing in the plan. A plan feature landed this way is closed by the agent under the `force-close` rule in "Rules that keep the loop honest" in [the strategy](../engineering-strategy.md), and reported to the owner.

## What is in force

A state is `planned` or `in force`. A feature that lands a rule changes its row to `in force` in the same change.

| Rule                                                           | Feature                                                   | Script or tool                                       | Rollback switches                                                                                                                                  | State    |
| -------------------------------------------------------------- | --------------------------------------------------------- | ---------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- | -------- |
| A code change lands on a lane proof (with a ctl that has it)   | `forgectl-landing-accepts-lane-proof`                     | forgectl, `scripts/integration-batch.sh`             | none                                                                                                                                               | in force |
| Lane picker, docs lane with no cargo, refusals on docs changes | `ci-docs-lane-without-cargo-and-docs-only-refusals`       | `scripts/ci-scope.sh`, `scripts/check-doc-facts.sh`  | `CI_LANES` in `scripts/ci-scope.sh`, `CI_DOCS_READER_TESTS` in `scripts/ci-gates.sh`, `CI_DOCS_GUARD` in `scripts/gate-packages.sh`                | in force |
| Tree proofs, failed-only reruns, closure selection             | `ci-tree-proofs-failed-only-reruns-and-closure-selection` | `scripts/gate-packages.sh`, `scripts/gate-proofs.py` | `CI_HOST_PROOFS` in `scripts/ci-gates.sh`, `CI_RERUN_FAILED_ONLY` in `scripts/gate-packages.sh`, `CI_CLOSURE_SELECT` in `scripts/gate-packages.sh` | in force |
| Run ledger and waste report                                    | `ci-run-ledger-and-waste-report`                          | `scripts/ci-waste.sh`                                | `CI_LEDGER` in `scripts/ci-gates.sh`                                                                                                               | in force |
| A document edit selects only its readers                       | `ci-select-packages-doc-edit-scope`                       | `ci/affected-packages.py`                            | none                                                                                                                                               | in force |

## Rollback switches

Each new rule has an environment switch that restores the old behaviour. The table above names each switch and the script that reads it. A switch of a `planned` rule does nothing yet. When a rule reads `in force`, the check fails unless the named script reads the switch.

`CI_FULL=1` already runs everything again, with no reused result.

## No nightly run

No nightly or scheduled full run backs up the scoped runs. This is the owner decision of 25 October 2026, "No backstop" under "Package-scoped merge runs" in [the strategy](../engineering-strategy.md), and it stands. A test that a scoped run skipped can break unseen until a change reaches its package.

## Guarantees kept

- The release gate is unchanged. The full gates run on a release commit.
- The fast gate still runs before every commit.
- A run that did not run is not a pass. A lost outcome is `Unknown`.
- A branch cannot lighten its own gate: the selector and the globs come from trunk.
- A reused result comes from the identical tree and toolchain, or it is not reused.
