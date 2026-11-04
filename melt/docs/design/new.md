# melt new

`melt new <name> [--melt-git <url>] [--melt-rev <sha> | --melt-tag <tag>]` writes an app outside the monorepo.

## Pinning

Every melt dependency line names a git source, an exact `rev` or `tag`, and the melt crate `version` (`0.1.0`), so `cargo deny` does not read the git line as a wildcard. A branch is never written. With no pin flag the default is `tag = "<DEFAULT_MELT_TAG>"`, the newest melt release tag `melt/vYYYY.MM.DD`, set in `melt-cli/src/new.rs`. `--melt-tag <tag>` or `--melt-rev <sha>` pins another tag or an exact commit. A test fails when the default tag does not resolve to a commit or is not an ancestor of the trunk. A missing git or tag fails it too.

Every `melt/v*` tag has a section in `melt/CHANGELOG.md` that names its commit, its evidence tier, and what changed. A test fails when a tag has no section or a section names no tag. To cut a release, tag a trunk commit, add its section, and move `DEFAULT_MELT_TAG` to it in one change. The first tag, `melt/v2026.11.03`, was cut by hand without the sandboxed gate, so its evidence tier is advisory.

## What the app gets

- A self-contained workspace with `publish = false` and `unsafe_code = "forbid"` for every crate.
- A `deny.toml` that allows crates.io and the one melt git source. The app's own crates are `publish = false` and carry no license, so `[licenses.private]` skips them.
- A `Cargo.lock`, written by `cargo generate-lockfile`, so `cargo build --locked` works on the first build. If cargo is missing or the network is down, `melt new` warns and the step is run by hand.

## Limit

Melt crates inherit version, edition, license and repository from the monorepo root. They resolve only as git or path dependencies of a full checkout. A copied subdirectory or a registry package does not work.
