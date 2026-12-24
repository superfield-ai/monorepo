# A symbol-aware test runner

## Status

This is a proposal of 23 December 2026. It changes no rule in [the strategy](../engineering-strategy.md). Nothing in it is built. No selection, proof or gate behaves differently because of this page. The owner promotes each slice of the [build plan](#build-plan) or leaves it.

It covers two things:

- One local command that runs the tests reaching the items an agent changed. Its result is advisory. It is never evidence.
- How CI on a change reuses results that are already recorded.

The replay speaks against starting with the local command. Sharp narrowed 2 of the last 100 merges ([Replay result](#replay-result)). So the build plan starts with CI reuse, and the local command waits for a better rate.

Each number on this page carries its date and how it was measured. "Read in the code" means that nobody ran it. `scripts/check-test-runner-design.py` holds this page and [the replay table](symbol-replay.md) together. It runs in the `fast` gate.

## What exists and who owns it

The design adds to these parts. It specifies none of them again.

| Feature or request                                        | State on 23 December 2026                                              | What the design takes from it                                                                                                |
| --------------------------------------------------------- | ---------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------- |
| `ci-merge-runs-select-by-package-graph`                   | Merged                                                                 | The package set of a change, from `ci/select-packages.sh`. It is the answer whenever the symbol graph has none.              |
| `ci-merge-runs-select-by-symbol-graph`                    | Merged, in shadow mode                                                 | `sharp symbol-selection`: the tests that reach a changed item, or the reason it cannot say.                                  |
| `ci-tree-proofs-failed-only-reruns-and-closure-selection` | Merged. Its reuse is shown by its self-test, not yet on two real runs. | The snapshot tree id, the proof of each test binary, and the input fingerprint that lets a pass count on another tree.       |
| `ci-run-ledger-and-waste-report`                          | Merged                                                                 | The measure of a gain: minutes spent on a tree that already had a pass.                                                      |
| `gate-packages-runs-nextest`                              | Merged, opt-in                                                         | One `cargo nextest` run that starts named tests of many binaries, and the `one-at-a-time` group for tests that share a lock. |
| `build-output-owned-by-worktree`                          | Merged                                                                 | The rule that a build dir belongs to a worktree. The local command makes no other build dir.                                 |
| `host-builds-use-kache`                                   | A request, not in the plan                                             | The compile store is a part that can be replaced. The design names no store by its format.                                   |

## Local command

This part waits. [Replay result](#replay-result) says why.

`bash scripts/test-changed.sh` answers one question for an agent that is still editing: do the tests that reach my change pass? The name is proposed.

What it does:

1. It takes a snapshot of the worktree, uncommitted and untracked files included. `python3 scripts/gate-proofs.py tree-id` already gives that tree id through a temporary index.
2. It asks level two for the package set, from the merge base with `main` to the worktree.
3. It asks `sharp symbol-selection` for the tests, with the merge base as `--base` and the snapshot tree id as `--head`.
4. It runs those tests in one build. When sharp falls back it prints the reason and runs the package set.
5. Its last line says `advisory`, the number of tests that ran, and what it left out.

### Uncommitted edits

Today `sharp symbol-selection` compares two commits, and it falls back when a changed file on disk differs from `--head`. An agent that has not committed gets no answer. The snapshot removes that limit with no change to sharp. The tree id names exactly the files on disk, and `gitlib::resolve_tree` in `crates/sharp/src/gitlib.rs` accepts any object that leads to a tree. One call on 23 December 2026 on a fixture of one crate, with an uncommitted change to a private function, named the one test that reaches it. The slice for the local command turns that into a test. A file that is edited during the call still ends in a fallback, which is right.

A new `.rs` file is a fallback today, because it can change what a name resolves to. A new item in an old file is one too. On the same fixture a new test in `mod tests`, a new test at the top level and a new private function each fell back with "change outside any item". Agents add tests and functions all the time, so this is the limit that matters most. The snapshot does not change it.

### One build

Sharp prints one `cargo test` argument list for each test target. The command does not use them. The strategy forbids one cargo run for each package, because every run resolves features for its own package and shared crates then build again. The command starts one `cargo nextest run` over the reached packages, with a filter that names each test and its binary. Doctests follow in one `cargo test --doc`, because nextest runs none.

### Cost

One call took 12 to 30 seconds, and rust-analyzer used about 2 GB, for a private body change in `melt-queue` (recorded 27 October 2026 in "Symbol-level merge runs" of the strategy). In the replay the 34 calls that got as far as single items took 1.7 to 15.6 seconds, with a median of 2.7. Most of those stopped at a refusal. The two that narrowed took 3.2 and 15.6 seconds. The rules for that cost:

- The checks that need no analyzer come first. Sharp already refuses an added file, a non-Rust file and a `build.rs` before it starts rust-analyzer.
- One analyzer runs at a time on a host, behind a lock. A second caller waits. This host has 62 GB of memory, and several agents share it.
- No analyzer stays resident in the first version. A resident one saves the start time and holds about 2 GB for each worktree. The last slice records how often the command runs. That record decides.

### What it never does

It writes no proof, no evidence line and no ledger line. It never prints a bare `OK`. An agent still runs the lane before each commit.

## CI result reuse

A run narrowed by test name writes no proof and counts as no evidence. A proof says that a whole test binary passed. A run of three tests out of forty does not show that.

What is built already covers most of this section. A package job keeps one proof for each test binary that passed. On the same tree a rerun starts only the binaries with no pass. On another tree a binary is reused when its input fingerprint matches ("Tree proofs" and "The smallest test set" in [the CI strategy](ci-strategy.md)). The design keeps the test binary as the unit. It does not add a unit for one test.

### What holds reuse back

Reuse on another tree needs a known fingerprint. On 23 December 2026 at `e962da847` that holds for 8 of the 62 packages CI tests. It was measured by calling `fingerprint_packages` of `scripts/gate-proofs.py` for every package `list_ci_packages` prints. The other 54 have one of these in their closure: a source line that builds a path with `..`, walks up from the package directory or embeds a file by an expression, or a build script of the workspace.

The 8 packages have 26 test binaries, doctests counted. Seven of those are listed as `uncached`, so a pass of 19 can carry to another tree.

The same scan over every Rust file found 818 such lines in 366 files. Three facts, from the same run:

- One package can block many. A line in `ccsd-protocol` blocks 28 packages, one in `anomaly` 27, and lines in 41 files of `fastenv` 26.
- Fixing one of these alone frees almost nothing, because most packages have several. With `ccsd-protocol` fixed 9 packages are known. With `anomaly` fixed too it is 10.
- Taking the best next package each time, 14 packages must be fixed, build scripts included, before 26 are known. The other 36 need more.

So the first gain in CI is not a finer graph. It is a way to say what these lines read. The slice on reviewed lines does that. A line that only builds a string for a test, such as a path traversal case, reads nothing, and a person can say so once.

### Inputs no file shows

The fingerprint covers files, the CI image, the runner and the skip args. It does not see a container, the network or an environment variable. The rule for those is built (`package-run-reuse-skips-tests-with-unseen-inputs`, "The smallest test set" in [the CI strategy](ci-strategy.md)). A package lists such a test target under `[package.metadata.ci] uncached`, and the binary then starts on every new tree. A workspace build script in the closure has the same effect with no listing.

The design adds nothing to that rule. One limit matters here: nothing finds an unlisted test. Today it does little harm, because few packages are known. On 23 December 2026 four packages list a target. A change that makes more packages known has to list their tests in the same step. The first slice says so.

### No real reuse is on record yet

On 23 December 2026 the proof store on this host held no proof of a test binary (counted with `ls` over `~/tmp/monorepo-gate-proofs`). The self-tests show the reuse. No pair of real package jobs has. The minutes it saves are not known.

## Artifact sharing

There is no dedicated CI host, and none is needed (owner decision). Every run shares one host and one user account. Two kinds of output are shared there.

| Output             | Where                        | Key                                                       | Who writes it                                                 |
| ------------------ | ---------------------------- | --------------------------------------------------------- | ------------------------------------------------------------- |
| Compiled libraries | `~/.cache/forge-rustc-cache` | The compiler, its arguments and the content of the inputs | Host builds in a worktree, and the warm-up from merged `main` |
| Recorded results   | `~/tmp/monorepo-gate-proofs` | The tree, or the input fingerprint, with the toolchain    | The host script, after a run ends                             |

On 23 December 2026 the compile store held 9,392 entries and 34.3 GB, against a budget of 34.4 GB. It counted 98,392 hits and 6,431 misses (`forgectl cache status`). It is at its budget, so old entries leave as new ones come. The proof store held 11 MB (`du -sh`).

### Test binaries are not shared

The compile store keeps no linked program. Every worktree links its own test binaries, and a copied one would be wrong:

- `env!("CARGO_MANIFEST_DIR")` puts the absolute path of the package into the binary. 225 Rust files use it, on 303 lines. A binary taken from another worktree reads that other worktree's fixtures. It can pass on files the change does not have.
- `CARGO_BIN_EXE_<name>` puts the absolute path of a built program into the binary. 224 Rust files use it, on 483 lines. A copied test starts the other worktree's program.

Both are from `git grep -c` on 23 December 2026 at `e962da847`, which counts lines. The CI image does not change this. It mounts a worktree at its own path.

The cost is disk and link time. On 22 December 2026 one integration build dir held 1,102 linked programs, 40.9 GB (measured for the wild linker request).

### Share the result, not the binary

A fingerprint is made of git object ids and repository paths. It holds no path of a worktree. So a pass recorded in one worktree already counts in another, and nothing has to be copied. The design therefore proposes no store for test binaries. It proposes no second store for results either. A remote store is out of scope.

## Unknown inputs

Unsure means run. The decision says whether a recorded pass may stand on another tree when this input is in play. `reuse` holds only while the declared input is unchanged. On an identical tree the rules of [the CI strategy](ci-strategy.md) stand as they are.

"Local command" says what the symbol graph can do with a change to that input. "Today" says what the code does on 23 December 2026, as read in `scripts/gate-proofs.py` and `crates/sharp/src/symbol_graph.rs`.

| Input                    | Decision | Declared input                                                                                                  | Local command                                                                                                                            | Today                                                                                                                                                                           |
| ------------------------ | -------- | --------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Database                 | run      | none                                                                                                            | A schema file is not Rust, so it falls back                                                                                              | The server runs in a container, so the package lists the test as `uncached`. The schema and seed files are in the closure.                                                      |
| Container                | run      | none                                                                                                            | Falls back on a changed spec file. What runs in the container is not followed.                                                           | The package lists the test as `uncached`. An unlisted one is reused when its files are known.                                                                                   |
| Spawned binary           | reuse    | `[package.metadata.ci] builds` for a program of this repository, and the CI image id for a program of the image | Not followed. A change to the program names only the tests that reach it in code. The command prints the declaring packages as left out. | The declared packages are in the closure. `fast` fails on a `cargo build -p` that is not declared.                                                                              |
| Fixture or embedded file | reuse    | The literal path of `include_str!`, or `[package.metadata.ci] reads` and `scans`                                | Falls back                                                                                                                               | In the fingerprint. A path that is not one literal makes the package unknown.                                                                                                   |
| Non-Rust file            | reuse    | The file's git object id, when a package of the closure owns it or declares it                                  | Falls back, except a Markdown file no Rust file embeds                                                                                   | In the fingerprint. A file no package owns is a global input, and a change to it reruns everything.                                                                             |
| Environment variable     | run      | none                                                                                                            | Not followed                                                                                                                             | The package lists the test as `uncached`. The skip args are in the fingerprint. An unlisted read is not seen.                                                                   |
| Network                  | run      | none                                                                                                            | Not followed                                                                                                                             | The package lists the test as `uncached`. A package job in the CI image has no network, so such a test fails there or is declared as not run.                                   |
| Proc macro               | run      | none                                                                                                            | Falls back on a change to a proc-macro crate                                                                                             | The workspace has no proc-macro crate. A bought one is fixed by `Cargo.lock`, a global input.                                                                                   |
| build.rs                 | run      | none                                                                                                            | Falls back                                                                                                                               | A package with a workspace build script in its closure has no fingerprint, so its binaries start on every new tree.                                                             |
| cfg or feature change    | run      | none                                                                                                            | Falls back on a changed `cfg` line. A manifest is not Rust, so it falls back too.                                                        | A changed manifest changes the fingerprint. Features joined by another package set in the same run are not seen. The CI strategy names that risk, and no slice here removes it. |
| Uncommitted edit         | run      | none                                                                                                            | The snapshot tree covers it                                                                                                              | `scripts/gate-packages.sh` refuses a tree with uncommitted files.                                                                                                               |
| New test                 | run      | none                                                                                                            | Falls back. Sharp refuses an added item, in an old file as in a new one.                                                                 | The file changes the fingerprint, so the binary starts.                                                                                                                         |
| Doctest                  | reuse    | The closure fingerprint of its package. The doctests of a package are one check of their own.                   | All doctests of the package set run when a reached item is `pub` or a doc comment changed                                                | One proof for the doctests of a package.                                                                                                                                        |
| rust-analyzer failure    | run      | none                                                                                                            | Falls back to the package set, with the error as the reason                                                                              | Recorded as a fallback. CI reuse asks no analyzer.                                                                                                                              |

## Options

Each option is weighed by "Buy versus build" in section 3 of [the strategy](../engineering-strategy.md). The verdict is for CI on a change. The reason names the local command where it differs.

| Option                     | Verdict | Reason                                                                                                                                                                                                                                                                                                          |
| -------------------------- | ------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Package closure            | adopt   | It is built, and trunk's copy decides. `cargo metadata` is the bought part (step 5), and the walk over it is ours. It is the answer whenever a finer one is unsure.                                                                                                                                             |
| Symbol graph               | later   | rust-analyzer is the bought part (step 5). It fell back on 98 of 100 merges, so it would save almost nothing today. It sees code and not what a test reads at run time. It gates nothing until the owner approves a shadow report with no miss. The local command waits for a better rate too.                  |
| Coverage-based selection   | reject  | A trace shows what one run touched. It cannot show that a test is unaffected. It knows no new test, no file that was read and no program in a container. It needs a second, instrumented build and a stored map that ages with each merge. The hosted services for it keep their own store of results (step 1). |
| Input-keyed result caching | adopt   | It is built, with the test binary as the unit. The key is made from git objects and holds no path of a worktree. A build system with its own cache, such as Bazel, would bring a second build graph and a second store (step 1). The work left is to make more inputs known.                                    |

## Replay result

The fallback rate is **98.0%**. Of the last 100 merges that change a `.rs` file, 2 narrowed, 98 fell back and none ended in an error. [The table](symbol-replay.md) has every row.

It was measured on 23 December 2026 with `scripts/replay-symbol-selection.sh`, up to `e962da847`. The sharp program was a dev build of a tree with the same `crates/sharp`. The 100 calls took 150 seconds in all. Five merges ran again, both narrowed ones among them, and gave the same outcome and reason.

Seven of the merges are catch-up merges, which hold more than one feature. Without them the rate is 98.9%, 92 of 93.

What the two narrowed merges were:

- `098f33387`, a catch-up merge, changed one test file. One test was named.
- `47a86bc61` changed two files, 15 lines. Three tests and the doctests were named.

Where the other 98 stopped:

- 66 stopped before any item was compared: 34 at a file that is not Rust, 23 at an added, removed or renamed file, and 9 at an embedded document.
- 32 stopped at an item: 24 at a change outside any item, 4 at a type definition, 3 at a generic or trait signature, and 1 at a public API.

What this means:

- Better handling of single items has a ceiling. `git diff --name-status` shows that 38 of the 100 merges only modify `.rs` and Markdown files. Four of those stop at an embedded document. So at most 34 can narrow, whatever sharp can do with an item.
- The largest cause at the item level is a change outside any item. It holds changed `use` lines and added items. The reason does not say which, so their shares are not known.
- Level two did narrow. It gave a part of the packages for 67 merges, with a median of 23 packages, and all of them for 33.

What it does not say:

- It holds no miss rate, because no test ran.
- Each merge counts under its first reason only. A merge freed from that reason may stop at the next one.
- A merge is a whole feature. A local edit is smaller, so its rate may be lower. That is not measured.

## Build plan

The order is the order of value and safety. The first slice needs nothing from the symbol graph. Each slice is a feature for the owner to promote. None needs a Cargo feature flag, a second host or a nightly toolchain.

### 1. A reviewed line stops making a package's inputs unknown

A table, `ci/closure-reads.tsv`, holds one row for a source line the scan cannot place: the file, the exact text of the line, and what it reads. That is a repository path, or `nothing` for a line that only builds a string.

Acceptance criteria:

- A package whose unplaced lines all have a row gets a fingerprint. The named paths are part of it.
- A line whose text differs from its row by one character is unknown again.
- The table is read from trunk, so a branch cannot make its own line known.
- Each package that gets a fingerprint for the first time lists its tests with an unseen input as `uncached`, in the same change.
- `fast` fails on a row whose line is gone, or whose path does not exist.
- The feature records how many packages are known before and after, by the measurement in [What holds reuse back](#what-holds-reuse-back).

Defeat run: match a row by its file alone, and the self-test case with a second, unlisted line in that file fails.

### 2. Sharp places an added item

Sharp treats a new function or test in an existing file as a changed item. It falls back when the new name can change what other code resolves to.

Acceptance criteria:

- A new `#[test]` function in an existing file is named, and the rest of the package set is not.
- A new private function that a changed function calls names the tests that reach the caller.
- A new item falls back when its name was already in scope in its module, by a glob import too, or when it is a trait, an implementation, a macro or `pub`.
- The replay runs again on the same 100 merges, and on the last 100 single commits that change a `.rs` file. A commit is nearer to a local edit than a merge. The handoff states both rates.

Defeat run: drop the check for a name already in scope, and the case where the new function shadows a glob import fails.

The owner reads both rates before the next slice starts. If they stay near today's, the next two slices are not worth building.

### 3. The local command

`scripts/test-changed.sh`, as [Local command](#local-command) describes it. It needs slice 2 and its two rates.

Acceptance criteria:

- With an uncommitted change to one private function of a fixture workspace, it runs exactly the tests that reach the function, in one cargo build.
- When sharp falls back, it prints the reason and runs the package set.
- When sharp or `cargo metadata` fails, it does the same.
- A second call on the same host waits for the first one's analyzer.
- It writes nothing to the proof store, the ledger or an evidence file, and its last line holds the word `advisory`.
- `forgectl batch-record` refuses its output as evidence.

Defeat run: pass `HEAD` in place of the snapshot tree id, and the case with an uncommitted change fails.

### 4. A record of how often the local command narrows

The replay measures merges. A merge is a whole feature, and a local edit is smaller, so the replay does not say how often the command will narrow. The command appends one line for each call to a file of its own on the host.

Acceptance criteria:

- Each call leaves one line: the time, the number of changed files, narrowed or fallback, the first reason, the number of tests and the seconds spent in sharp.
- A report prints the fallback rate and the count for each reason.
- A line that cannot be written prints one warning and changes no exit code.
- The feature's handoff states the rate over at least 100 calls by agents. That number decides on a resident analyzer and on further work in sharp.

Defeat run: leave out the line of a call that fell back, and the self-test's count fails.
