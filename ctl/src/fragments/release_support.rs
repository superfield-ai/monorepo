// Release tags on trunk. A completed plan group needs no release tag (owner
// decision, 15 December 2026, `forgectl-no-release-due-for-groups`), so
// nothing here says a group tag is due: `merge-feature` and `show` print no
// reminder. `forgectl release-tag` still cuts a `<group>/v<version>` tag when
// someone asks for one by name, and `forgectl backup` sends trunk's tags with
// trunk (`push_release_tags`), which is what this helper is for.
//
// Included from `lib.rs` with `include!`, like the other fragments.

/// Every `<group>/v<version>` tag reachable from `trunk`, as git lists them.
/// A repository git cannot answer for (no checkout, no such branch) has no
/// tags.
pub fn release_tags_on(trunk: &str) -> Vec<String> {
    let out = forge_git::run("git", &["tag", "--merged", trunk, "--list", "*/v*"]);
    if !out.exit_ok {
        return Vec::new();
    }
    out.stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}
