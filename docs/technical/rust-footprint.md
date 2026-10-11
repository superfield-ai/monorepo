# What building Rust costs a machine

Many people who use superfield tools have never used a compiled language. A
Rust program's `target/` directory can be hundreds of megabytes for a program
that is a few dozen lines, and a person who has not met that before will
reasonably think something has gone wrong. This page is the measurement of
what a build costs, how we keep it small, and what to do about it.

## The short version for someone new to compiled languages

- Rust builds your program from source on your machine. Every library it
  depends on is built too, and the results are saved in a folder called
  `target/` so the next build is fast. That folder is working storage, not
  your program: it is always safe to delete, and the next build rebuilds it.
- It is large mostly because it holds debugging information (so a crash can
  point at a line of code), copies of every library, and the compiler's notes
  for rebuilding quickly. None of it is needed to run the finished program.
- Downloaded libraries live in `~/.cargo/registry/`. It is also safe to
  delete; the next build downloads what it needs again.
- To clean up: `cargo clean` in a project removes its `target/`. The tools
  superfield runs for you keep their build folders small by default and tell
  you how much they hold.

## What it costs: the measurement

`scripts/rust-footprint.sh --table <scratch-dir>` builds and tests four small
fixture programs (`fixtures/rust-footprint/`) under plain cargo defaults and
under the superfield defaults (`ci/rust-defaults.config.toml`),
each in its own empty cargo home and target directory. Measured 2026-10-11 on
rustc 1.98.1, x86_64 Linux, ext4, 16 cores. Sizes are allocated bytes in MB.

| fixture | mode | cold s | warm s | target MB | incremental MB | registry cache MB | registry src MB | exe MB | total MB |
|---|---|---|---|---|---|---|---|---|---|
| hello | plain | 0.2 | 0.1 | 13.3 | 2.0 | 0.0 | 0.0 | 4.3 | 13.4 |
| hello | superfield | 0.2 | 0.2 | 3.7 | 0.0 | 0.0 | 0.0 | 1.3 | 3.7 |
| cli | plain | 3.3 | 0.2 | 150.8 | 10.9 | 3.8 | 29.4 | 15.7 | 187.5 |
| cli | superfield | 3.3 | 0.4 | 65.2 | 0.0 | 3.8 | 29.4 | 3.7 | 101.9 |
| service | plain | 7.0 | 0.3 | 286.4 | 40.3 | 7.2 | 60.3 | 24.8 | 359.6 |
| service | superfield | 6.6 | 0.6 | 134.2 | 0.0 | 7.2 | 60.3 | 5.4 | 207.4 |
| workspace | plain | 2.7 | 0.2 | 107.3 | 9.4 | 0.9 | 7.2 | 6.1 | 117.0 |
| workspace | superfield | 2.7 | 0.3 | 46.1 | 0.0 | 0.9 | 7.2 | 1.3 | 55.8 |

What the table says:

- A small program under plain cargo defaults costs 13 MB (hello), 190 MB (a
  command-line tool with two popular libraries) or 360 MB (a small web
  service). The superfield defaults cut the target to roughly half to a
  quarter and the finished program to a quarter, with no measurable change in
  cold build time and a few tenths of a second slower on a rebuild.
- Small programs are not where disks fill. The incident of 2026-10-10 came
  from a 170-crate workspace with 71 test programs, each linking the whole
  library: 8.5 GB per checkout, eleven checkouts kept. The footprint work in
  the plan (`ci-build-footprint`) is about that shape of project and about
  never keeping more than a bounded amount.
- The registry's extracted sources (`registry src`) are several times the
  size of the downloaded crate files and can be rebuilt from them; that is
  `ci-library-cache-size`.

## Budgets

`tests/rust_footprint_budget.rs` builds the hello and CLI fixtures under the
superfield defaults and fails when either exceeds its budget by more than 10
percent. It also builds them under plain cargo defaults and requires them to
exceed the budget, so the budget keeps proving something.

| fixture | budget (total, MB) | measured with our defaults | plain cargo |
|---|---|---|---|
| hello | 10 | 3.7 | 13.4 |
| cli | 125 | 101.9 | 187.5 |

The service and workspace fixtures are in the table but not yet guarded: the
service's number is dominated by the async runtime's dependency tree and is
set once the shared library store (`ci-rustc-content-cache`) has been
measured against it.

## The defaults, one row at a time (rust-efficient-build-defaults)

`ci/rust-defaults.config.toml` is the whole set. Each entry below was applied
alone to the CLI fixture (`fixtures/rust-footprint/ablation/`, run with
`scripts/rust-footprint.sh cli <file> <scratch>`), against plain cargo at
187.5 MB total and 3.3 s cold. Measured 2026-10-11 on rustc 1.98.1.

| setting, applied alone | cold s | target MB | exe MB | total MB | verdict |
|---|---|---|---|---|---|
| `[profile.dev.package."*"] debug = false` | 3.6 | 88.7 | 7.6 | 127.1 | kept: largest single win |
| `[profile.dev] strip = "debuginfo"` | 3.8 | 95.7 | 3.2 | 134.1 | optional lean mode, see below |
| compress debug sections (zstd, linker flag) | 3.7 | 109.3 | 6.2 | 147.8 | kept |
| `[profile.dev] debug = "line-tables-only"` | 3.8 | 129.4 | 9.3 | 167.9 | kept: backtraces still name file and line |
| `[build] incremental = false` | 3.7 | 146.8 | 16.2 | 185.3 | kept: removes state a first build never reuses |
| `[profile.dev] codegen-units = 16` | 3.4 | 160.5 | 16.8 | 199.0 | rejected: bigger, not faster |
| `[profile.dev] panic = "abort"` | 5.6 | 207.2 | 16.1 | 245.7 | rejected: bigger and slower, and breaks tests that expect a panic |

Decisions that follow from the table:

- **lld.** The 1.98 toolchain on x86_64 Linux already links with lld, so the
  set does not name a linker. Naming one would be a guess.
- **codegen-units and panic = "abort".** Measured to hurt, so they are not
  in the set.
- **strip.** It trades away line numbers in backtraces for the smallest
  program. It is not in the default set because a developer who sees a panic
  wants the line. A customer who never debugs a dev build can add
  `[profile.dev] strip = "debuginfo"` to their own config.
- **cache.auto-clean-frequency = "1 day".** Lets cargo age out downloaded
  crates nobody has used. It has no effect on a single build, so it has no
  row.

### Where the set is applied, and how to turn it off

- The CI image ships the file. Its entrypoint copies it to
  `$CARGO_HOME/config.toml` when that file does not exist and
  `FORGE_RUST_DEFAULTS` is not `0`. A project's own `Cargo.toml` is never
  touched, and a `config.toml` the project already has wins.
- The agent sandbox sets `CARGO_INCREMENTAL=0` and the same environment
  switch (`rust_build_defaults` in `crates/sandbox/src/lib.rs`). The one
  named setting that turns it off is `FORGE_RUST_DEFAULTS=0`.
- `tests/ci_restore_ownership.rs` proves the three entrypoint cases:
  installed by default, absent when off, existing config left alone.

### Dependency hygiene

`forge-rust-hygiene [--manifest-path Cargo.toml] [--json]` (crate `crates/rust-hygiene`) reads
`cargo metadata` and reports three things, ranked by the bytes each costs in a
cold build: crates present at more than one version, default features turned
on but not used, and declared dependencies the source never names. Run on this
repository it found three unused dependencies in `forge-flowd-client`,
`forge-flowd-proto-grpc` and `forge-git`. They were removed:

| | before | after |
|---|---|---|
| packages in the graph | 227 | 215 |
| cold library build, GB | 1.024 | 0.988 |
