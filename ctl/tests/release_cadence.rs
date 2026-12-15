//! Release tags on trunk. A completed plan group needs no release tag (owner
//! decision, 15 December 2026), so forgectl names no due tag; the binary
//! cases are `release_due.rs`. What stays is the reader `forgectl backup`
//! uses to send trunk's `<group>/v*` tags with trunk. The command itself
//! (`forgectl release-tag`) is `release_tag_sender.rs`'s.

use crate::support;
use support::lib_helpers::*;

#[test]
fn release_tags_are_read_from_trunk() {
    let _guard = lock_cwd();
    let repo = init_repo("release-cadence-tags");
    in_dir(&repo, || {
        assert!(forgectl::release_tags_on("main").is_empty());
        sh(&repo, "git tag web/v2026.10.09 && git tag plain-tag");
        sh(
            &repo,
            "git checkout -qb side && git commit -q --allow-empty -m side && git tag side/v1 && git checkout -q main",
        );
        let tags = forgectl::release_tags_on("main");
        assert_eq!(
            tags,
            vec!["web/v2026.10.09"],
            "only release tags, only on trunk"
        );
    });
    let _ = std::fs::remove_dir_all(&repo);
}
