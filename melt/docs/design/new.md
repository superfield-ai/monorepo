# melt new

`melt new <name> [--backend-only] [--melt-git <url>] [--melt-rev <sha> | --melt-tag <tag>]` writes an app outside the monorepo.

`melt new --adopt <dir> [--name <name>] [--backend-only] [melt source flags]` adds the scaffold to an existing directory.

## Backend only

`--backend-only` drops `crates/web`. The workspace members, `docs/architecture.md`, and `rust-toolchain.toml` then name no browser crate and no wasm32 target. The architecture lints pass on the result, since `check_isolation` skips a missing `crates/web`.

## Adopt

`--adopt <dir>` writes each scaffold path that is missing from `<dir>`. It never changes an existing path. It prints the paths it left alone under a `skipped:` heading. It does not merge or rewrite an existing `Cargo.toml`, `docs/prd.md`, or `docs/architecture.md`. A second run over the same tree changes nothing and skips every path.

- The app name is `--name`, or else the directory's own name, so `.` and a trailing slash both resolve. A name that fails the name rule exits 2 and writes nothing.
- `--name` without `--adopt` exits 2. A positional name together with `--adopt` exits 2.
- A missing directory or a file path exits 2.
- Adopt writes no `Cargo.lock`, because the repo may already pin its own. Its last line tells the user to run `cargo generate-lockfile`.

`new::scaffold_paths` lists every path the scaffold writes. `melt-cli/tests/golden/scaffold-paths.txt` holds the default list. A test fails when the scaffold and the golden file differ.

## Pinning

Every melt dependency line names a git source, an exact `rev` or `tag`, and the melt crate `version` (`0.1.0`), so `cargo deny` does not read the git line as a wildcard. A branch is never written. With no pin flag the default is `tag = "<DEFAULT_MELT_TAG>"`, the newest melt release tag `melt/vYYYY.MM.DD`, set in `melt-cli/src/new.rs`. `--melt-tag <tag>` or `--melt-rev <sha>` pins another tag or an exact commit. A test fails when the default tag does not resolve to a commit or is not an ancestor of the trunk. A missing git or tag fails it too.

Every `melt/v*` tag has a section in `melt/CHANGELOG.md` that names its commit, its evidence tier, and what changed. A test fails when a tag has no section or a section names no tag. To cut a release, tag a trunk commit, add its section, and move `DEFAULT_MELT_TAG` to it in one change. The first tag, `melt/v2026.11.03`, was cut by hand without the sandboxed gate, so its evidence tier is advisory.

## What the app gets

- A self-contained workspace with `publish = false` and `unsafe_code = "forbid"` for every crate.
- A `deny.toml` that allows crates.io and the one melt git source. The app's own crates are `publish = false` and carry no license, so `[licenses.private]` skips them.
- A `Cargo.lock`, written by `cargo generate-lockfile`, so `cargo build --locked` works on the first build. If cargo is missing or the network is down, `melt new` warns and the step is run by hand.

## Limit

Melt crates inherit version, edition, license and repository from the monorepo root. They resolve only as git or path dependencies of a full checkout. A copied subdirectory or a registry package does not work.
