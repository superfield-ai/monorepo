// Release tags on trunk. A plan group organizes work only: it names no tag and
// is cut as no release (`forgectl-groups-are-not-releases`, owner concern of
// 15 December 2026). Each repo names and cuts its own releases, and tells
// `forgectl backup` which of its tags travel with trunk through
// `release_tag_patterns` in `.forgectl.yaml`. No pattern set means no tag is
// pushed.
//
// Included from `lib.rs` with `include!`, like the other fragments.

/// Every tag reachable from `trunk` that matches one of `patterns`, as git
/// lists them. No patterns means no tags. A repository git cannot answer for
/// (no checkout, no such branch) has no tags.
pub fn release_tags_on(trunk: &str, patterns: &[String]) -> Vec<String> {
    if patterns.is_empty() {
        return Vec::new();
    }
    let mut args: Vec<&str> = vec!["tag", "--merged", trunk, "--list"];
    args.extend(patterns.iter().map(String::as_str));
    let out = forge_git::run("git", &args);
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
