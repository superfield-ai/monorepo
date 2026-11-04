# Melt changelog

Every melt release tag `melt/vYYYY.MM.DD` has one section here, newest first. A section names the tag, the commit it sits on, its evidence tier, and what changed since the previous tag. `melt new` pins the newest tag by default (`DEFAULT_MELT_TAG` in `crates/melt-cli/src/new.rs`). The test `crates/melt-cli/tests/changelog_tags.rs` fails when a `melt/v*` tag has no section here, or a section names a tag that does not exist.

Evidence tiers:

- **gated**: cut by `ctl/scripts/release-tag.sh` after the sandboxed end-to-end gate passed on the commit.
- **advisory**: cut by hand with `git tag`, without the sandboxed gate. The tag is usable. Its evidence is advisory only.

To cut a release: tag a trunk commit `melt/vYYYY.MM.DD`, add its section here, and move `DEFAULT_MELT_TAG` to it in the same change.

## melt/v2026.11.03

- Commit: `a7ade13684579f5aca7bd4d5f0a122446f257c65` (merge: melt-runtime-native-default), on the trunk.
- Evidence tier: advisory. The tag was hand-cut with `git tag`. The sandboxed end-to-end gate was not run (owner decision, 31 October 2026).
- Changes: the first melt release tag. It covers every melt change merged to the trunk up to and including `melt-runtime-native-default`.
