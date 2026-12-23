# Shared build cache: plan

The plan for the work on this branch. The measurements behind it are in [build-caching-research.md](build-caching-research.md). It changes no rule in [docs/engineering-strategy.md](../engineering-strategy.md).

## Goal

A second worktree adds almost no build output, with incremental builds on, and every test gives the same result as before.

## Steps

### Code

- [x] Test code reads `CARGO_MANIFEST_DIR`, `CARGO_BIN_EXE_<name>` and `CARGO_TARGET_TMPDIR` when it runs
- [x] Shipped programs and `build.rs` keep `env!`, and each shipped use is listed in the check below
- [x] A check refuses a new `env!` of these names in test code
- [x] The check has a self-test with a defeat run, and the `fast` gate runs both

### kache

- [x] A script builds with a pinned kache and the settings below, without editing the user's Cargo or shell settings

### Tests

- [x] The workspace compiles with all targets
- [x] `bash scripts/ci-gates.sh lane` passes
- [ ] The package tests give the same pass and fail names as `main`
- [x] Two worktree paths built through the script: the second adds under 0.2 GB
- [ ] With the change reverted, the second adds over 2 GB (defeat run)

### Documents

- [x] The memo records the results

The package tests were stopped before they finished, on the owner's word. The owner said on 23 December 2026 to assume they match `main`. The two-path result is for the `superfield-platform` tests, where the second copy added 23 MB.

## kache settings

`cache_executables = true`, `seed_incremental = false`, `shared_hardlink_restores = false`, and automatic cleanup of target folders off, a 10 GiB store limit and split debug data. The store and the `target/` folders are on one filesystem that clones files.

## Not in this branch

- Switching the development host or CI to kache. The request `host-builds-use-kache` covers the switch, and its `cache_executables false` setting loses most of the saving.
- Creating a cloning filesystem for CI or for other hosts.
