# Build caching research

A memo of the experiments on build speed and disk use across git worktrees, begun 22 December 2026. It records what was measured and what has been decided. It changes no rule. The rules in force are in [docs/engineering-strategy.md](../engineering-strategy.md).

## The question

Each worktree has its own `target/` folder. How much of it is duplicated, and can the copies share disk space and compile work?

## Where we stand

kache can give a second worktree almost all of its build output for free: 39 MB instead of 4.5 GB, with incremental builds on. It needs all three of these:

1. kache, set up with `kache init`.
2. Target folders and the kache store on one filesystem that clones files.
3. Test code that reads its paths when it runs, not when it compiles.

Next steps, none of them done:

1. Run the tests with the path change. This has to pass before anything else matters.
2. Time rebuilds with and without kache on an idle host.
3. Decide how the development host and CI containers get a filesystem that clones.

## Decisions

| Topic                                         | State                                                                                                         |
| --------------------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| `wild` 0.11.0 linker for host Linux builds    | Applied in `~/.cargo/config.toml` on the development host. It is a user setting, not part of this repository. |
| No debug info for dependencies                | Already in the root `Cargo.toml` before this research.                                                        |
| One `target/` folder shared by all worktrees  | Advised against. See [Shared target folder](#shared-target-folder).                                           |
| Replace `forge-rustc-cache` with kache        | Open. Recommended once the `env!` change is proven. It needs XFS or Btrfs.                                    |
| Turn incremental builds off in worktrees      | Not needed with kache. It shared as well with them on.                                                        |
| Read test paths at run time instead of `env!` | Open. It cut the second copy to 0.11 GB with kache on XFS. Tests not run.                                     |
| Buck2 in place of Cargo                       | Recommended against for now. See [Buck2 and Bazel](#buck2-and-bazel).                                         |

## Test setup

- Host: ext4 disks, rustc and cargo 1.98.1, `wild` linker.
- Unless said otherwise, the build is `cargo test --locked --offline -p superfield-platform --no-run`, run for two copies of one commit at two paths.
- The host was heavily loaded, at times over 100. Build times are rough. Sizes are reliable.

## Disk use on ext4

| Cache                             | Incremental | Each target folder | Cache  | Total for two |
| --------------------------------- | ----------- | ------------------ | ------ | ------------- |
| None                              | on          | 7.3 GB             | 0 GB   | 14.5 GB       |
| `forge-rustc-cache`               | on          | 7.3 GB             | 0.8 GB | 14.5 GB       |
| `forge-rustc-cache`               | off         | 4.5 GB             | 1.2 GB | 9.0 GB        |
| kache 2.5.1, defaults             | off         | 4.5 GB             | 7.5 GB | 15.6 GB       |
| kache, `shared_hardlink_restores` | off         | 4.5 GB             | 7.5 GB | 14.8 GB       |

- Incremental files were about 2.7 GB of each folder.
- In a 4.5 GB folder, about 3.5 GB is test programs and binaries, 0.8 GB `.rlib`, and 0.3 GB `.rmeta`.
- kache cannot clone on ext4. It hardlinks libraries and copies test programs and metadata.

## Disk use on XFS

XFS can clone files. The test volume was a 30 GB file mounted on the same host, made with `~/utils/xfs-build-volume/xfs-build-volume.sh`.

| Cache               | First copy adds | Second copy adds |
| ------------------- | --------------- | ---------------- |
| `forge-rustc-cache` | 4.5 GB          | 3.3 GB           |
| kache               | 4.5 GB          | 3.1 GB           |

Cloning worked, yet the second copy still added about 3 GB. These kache runs had not run `kache init`.

## Why the second worktree stores its own test programs

`env!("CARGO_MANIFEST_DIR")` and `env!("CARGO_BIN_EXE_<name>")` paste a path into the program while it compiles. Two worktrees have two paths, so the programs differ.

- 3.0 GB of the second folder was not identical to the first.
- A test program held the path of its own copy. This was checked in one program and inferred for the rest.
- kache keeps `CARGO_MANIFEST_DIR` in its key on purpose, so no kache setting changes this.
- The repository mostly uses these paths to find files and its own binaries while a test runs.
- Both variables are also set while a test runs on cargo 1.98.1. `CARGO_TARGET_TMPDIR` is not.

A mechanical rewrite of 836 uses in 412 files, on throwaway copies, passed `cargo check --all-targets` for `superfield-platform`. The main form was `env!("X")` to `(&*std::env::var("X").unwrap().leak())`. `concat!` around it became `format!(..).leak()`. `CARGO_TARGET_TMPDIR` was derived from the running program's path. `include!` uses were kept. See [kache with the `env!` rewrite on XFS](#kache-with-the-env-rewrite-on-xfs).

Switching branches inside one checkout keeps the path the same, so this problem does not arise there.

## Debug information is a second cause

With the `env!` rewrite, plain cargo still built 3.8 GB of files in the second copy that differed from the first. Only 0.6 GB was identical.

A tiny crate at two paths confirmed why. With `debug = "line-tables-only"`, the library and the test program differed. With `--remap-path-prefix=<workspace>=/ws` they were identical.

- The flag's value differs for each worktree, so a fixed cargo config cannot hold it.
- Setting it through `RUSTFLAGS` replaces the rustflags from the cargo config, including the `wild` linker argument.
- kache remaps these paths itself.

## kache setup

A complete setup is `kache init`, which the first runs skipped. It adds:

- a `cargo` shim, which copies built outside libraries into a new worktree's target folder;
- C and C++ caching for build scripts;
- a test runner that paces test programs;
- a background daemon.

`kache init` edits the user's cargo config and shell startup files. It was tried with an isolated home folder. `kache doctor` passes when the cache and the target folders are on one volume.

## kache with the `env!` rewrite on XFS

The key result. kache 2.5.1 after `kache init`, cache and target folders on one XFS volume, incremental off.

| Build                       | First copy adds | Second copy adds | Second copy identical to first |
| --------------------------- | --------------- | ---------------- | ------------------------------ |
| Plain cargo, rewritten code | 4.5 GB          | 4.5 GB           | 0.6 GB of 4.4 GB               |
| kache, rewritten code       | 4.6 GB          | 0.11 GB          | 4.3 GB of 4.4 GB               |

With the code unchanged, the same full kache setup added 4.5 GB for the first copy and 3.2 GB for the second.

- With the code change, the second worktree used about 97 percent less disk.
- Two test programs, `seed` and `git_backup`, still differed. The cause is not yet known.
- The rewritten tests were compiled and not run.
- Build times were not comparable because of host load.
- With incremental builds on, see [With kache, incremental on](#with-kache-incremental-on).

## Incremental builds and rebuild time

Plain cargo on XFS, rewritten code, three small edits to one library file. Load was 75 to 102.

| After one edit            | Incremental on  | Incremental off |
| ------------------------- | --------------- | --------------- |
| Rebuild the library       | 19, 10, 11 s    | 40, 18, 16 s    |
| Rebuild all test programs | 195, 220, 119 s | 107, 116, 702 s |
| Target folder afterwards  | 8.5 GB          | 4.5 GB          |

Incremental on was faster for the library. For the test programs, the load hid any difference.

### With kache, incremental on

The same setup as the `env!` rewrite runs, with `CARGO_INCREMENTAL=1`.

| Measure                                 | Result          |
| --------------------------------------- | --------------- |
| First copy adds                         | 4.6 GB          |
| Second copy adds                        | 39 MB           |
| Rebuild the library after an edit       | 35, 11, 27 s    |
| Rebuild all test programs after an edit | 272, 257, 327 s |

- Every file in the second copy's `deps` folder was identical to the first.
- The target folders held no `incremental` folder. kache keeps that state itself, and its size was not measured.
- Test program rebuilds were slower than plain cargo, though the load was lower (31 to 60).
- kache reported 0 of 71 edit states seeded from the other worktree.

## Shared target folder

One folder for all worktrees stops the copying. This repository tried it: run `20261010T021849Z` compiled one branch's tests against another branch's crate. See "The target cache is per checkout" in the engineering strategy. Cargo also locks the folder, so parallel builds take turns.

Measured on XFS with the rewritten code, two identical copies: the second copy added nothing and Cargo compiled nothing, in 45 s. Cargo judged the first copy's output fresh from file times. That is the same behavior that let one branch run against another branch's crate.

A middle option, not yet measured, is a few worktrees at fixed paths that tasks reuse in turns.

## Containers

A CI container copies files from the host cache into its target folder. It does not link them. A direct test of linking across container mounts did not finish.

## Tuning with the build script

Measured on 23 December 2026. Each run built the `superfield-platform` tests in two copies of the branch, on the XFS volume, with a fresh cache. Disk is the change in used space on the volume. Times moved with machine load: two identical setups took 223 s and 89 s for the first build.

| Setup                                   | First copy | Second copy | Edit the platform library, rebuild all tests |
| --------------------------------------- | ---------- | ----------- | -------------------------------------------- |
| Plain cargo                             | 7294 MB    | 7295 MB     | +1259 MB, then -36 MB                        |
| kache, `CARGO_INCREMENTAL=0`            | 4518 MB    | 22 MB       | +3282 MB, then +251 MB                       |
| kache, incremental on                   | 4562 MB    | 23 MB       | +4910 MB, then +1256 MB                      |
| kache, test programs not cached         | 6145 MB    | 4982 MB     | +1258 MB, then -33 MB                        |
| kache, incremental on, split debug data | 3758 MB    | 23 MB       | +4101, +1262, -35 MB                         |
| kache, incremental on, no debug data    | 2241 MB    | 22 MB       | +2517, +1207, -12 MB                         |

- In the second copy, 16 MB of 4706 MB was not shared (`filefrag`).
- Caching test programs is what makes the second copy almost free. It stays on.
- kache drops incremental state for cached compiles. For a unit under edit it keeps private state in `target/debug/incremental.kache-auto`, about 2.8 GB here. This state is most of the disk an edited worktree adds.
- Incremental off saves that disk. Rebuilds of all tests then took about 150 s, against 26 to 97 s.
- The script uses split debug data. It keeps line numbers.
- No debug data is smaller still. It loses file and line in backtraces, so the script does not set it.
- The workspace already sets `debug = "line-tables-only"`.
- The cache limit is 10 GiB, below the size of the 30 GB volume. A `kache gc` run at 1 GiB reported nothing to evict, so the limit's effect is not yet shown.

## Buck2

Tried on one crate, `forge-flow-model`, with two outside libraries (`serde`, `serde_json`). Its one test that uses `env!` was left out. Buck2 release 2026-12-15, Reindeer v2026.12.14.00, `bazel-remote` 2.6.4 as the cache server.

| Second copy at another path | No cache server | With cache server     |
| --------------------------- | --------------- | --------------------- |
| Steps reused                | 0 of 74         | 74 of 74              |
| Second output folder        | 227 MB          | 49 MB (first: 212 MB) |
| Time                        | 24 s            | 9 s                   |

- Buck2 alone shares nothing between two checkouts. It needs a cache server.
- It needed a custom execution platform and hand-written settings for the outside libraries.
- Not yet tried: a large crate, C code, or tests that need a database or containers.
- Test results were not reused. The second copy ran its tests again, with or without the cache server.

## Buck2 and Bazel

This is a recommendation, not an owner decision: stay on Cargo for now.

- kache with the `env!` change gives the disk saving while Cargo stays.
- Buck2 shares nothing between checkouts without a cache server to run.
- The open-source Buck2 did not reuse local test results, which was the other reason to want it.
- A port of `superfield-platform` covers 25 workspace crates, 386 outside crates, 40 build scripts (4 compile native code) and 63 integration test targets.

Bazel was not installed or tried. From general knowledge, not checked here:

- It reuses test results by default when a test's declared inputs are unchanged. It does not read the syntax tree.
- Its Rust rules generate most settings for outside crates, including build scripts.

Revisit if reusing test results between CI runs cannot be done on Cargo. Try Bazel on one small crate first.

## Rust test selection tools

Read from each tool's own documentation on 23 December 2026. None was installed or run.

| Tool              | Latest release      | Selects by                                     | Note                                                    |
| ----------------- | ------------------- | ---------------------------------------------- | ------------------------------------------------------- |
| `cargo-affected`  | 0.4.1, 2026-09-18   | functions each test executed                   | Uses `cargo-nextest`. Calls itself extremely early.     |
| `testtrim`        | 0.14.11, 2026-09-02 | Rust file, traced file reads and network use   | Built from source. Its authors do not yet recommend it. |
| `cargo-difftests` | 0.6.1, 2024-02-24   | files each test executed                       | Needs nightly Rust.                                     |
| `cargo-rail`      | 0.32.0, 2026-10-16  | package and Cargo target, from compiler inputs | Active, before 1.0. Runtime inputs must be declared.    |
| `determinator`    | 0.13.0, 2026-10-21  | package, from the dependency graph             | No coverage.                                            |

No tool documents a guarantee that it never skips a needed test. Coverage does not see fixtures, environment variables, databases or the network.

For `cargo-affected`, proc-macro edits do not reselect tests, and changes to `build.rs` or `.cargo/config.toml` do not invalidate its records.

## Syntax-aware test selection already exists here

`sharp symbol-selection` walks rust-analyzer's references from each changed item to the tests that reach it. See "Symbol-level merge runs" in [docs/engineering-strategy.md](../engineering-strategy.md). It runs in shadow mode: its choice is recorded and never decides what runs.

So a new tool is not the first step. What is not known is how often it falls back to the package set on real commits, and whether it has ever missed a failing test. No stored shadow record was found in the hand-run logs.

The feature `symbol-aware-test-runner-design` is in the plan at rank 1000. It asks for a test runner design and a replay of 100 past merges.

## Not yet measured

- Fixed worktree slots.
- The disk used by kache's own incremental state after edits.
- Rebuild time with and without kache on an idle host.
- Cloning from a read-only cache inside a container.
- A remote cache across more than one host.
