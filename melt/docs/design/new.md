# melt new

`melt new <name> [--melt-git <url>] [--melt-rev <sha> | --melt-tag <tag>]` writes an app outside the monorepo.

## Pinning

Every melt dependency line names a git source, an exact `rev` or `tag`, and the melt crate `version` (`0.1.0`), so `cargo deny` does not read the git line as a wildcard. A branch is never written. The default is `DEFAULT_MELT_REV` in `melt-cli/src/new.rs`, a commit on the monorepo trunk. A test checks that the commit exists on the trunk. Release tags for the melt group are cut by `forgectl release-tag` through flowd. When one exists the default may move to it.

## What the app gets

- A self-contained workspace with `publish = false` and `unsafe_code = "forbid"` for every crate.
- A `deny.toml` that allows crates.io and the one melt git source. The app's own crates are `publish = false` and carry no license, so `[licenses.private]` skips them.
- A `Cargo.lock`, written by `cargo generate-lockfile`, so `cargo build --locked` works on the first build. If cargo is missing or the network is down, `melt new` warns and the step is run by hand.

## Limit

Melt crates inherit version, edition, license and repository from the monorepo root. They resolve only as git or path dependencies of a full checkout. A copied subdirectory or a registry package does not work.
