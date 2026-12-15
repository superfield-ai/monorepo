//! Release tags on trunk. A plan group organizes work only and names no tag
//! (`forgectl-groups-are-not-releases`); the binary cases are
//! `release_due.rs` and `backup_command.rs`. What stays is the reader
//! `forgectl backup` uses to send the repo's own tags, those its
//! `release_tag_patterns` name, with trunk.

use crate::support;
use support::lib_helpers::*;

#[test]
fn release_tags_are_read_from_trunk_by_the_repos_patterns() {
    let _guard = lock_cwd();
    let repo = init_repo("release-cadence-tags");
    in_dir(&repo, || {
        let patterns = vec!["v*".to_string(), "melt/v*".to_string()];
        assert!(forgectl::release_tags_on("main", &patterns).is_empty());
        sh(
            &repo,
            "git tag web/v2026.10.09 && git tag v1.0.0 && git tag melt/v0.3.0 && git tag plain-tag",
        );
        sh(
            &repo,
            "git checkout -qb side && git commit -q --allow-empty -m side && git tag v9.9.9 && git checkout -q main",
        );
        assert!(
            forgectl::release_tags_on("main", &[]).is_empty(),
            "no pattern names no tag"
        );
        let tags = forgectl::release_tags_on("main", &patterns);
        assert_eq!(
            tags,
            vec!["melt/v0.3.0", "v1.0.0"],
            "only the tags the patterns name, only on trunk"
        );
    });
    let _ = std::fs::remove_dir_all(&repo);
}
