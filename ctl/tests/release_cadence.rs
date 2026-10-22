//! `release-tag-cadence`: a complete plan group with no `<group>/v*` tag on
//! trunk is a release nobody cut, and the loop says so by name with the
//! command that cuts it. These cover the detection and the wording; the
//! command itself (`forgectl release-tag`) is `release_tag_sender.rs`'s.

use crate::support;
use support::lib_helpers::*;

fn merged(id: &str, sha: &str) -> Feature {
    let mut f = make_feature(id);
    f.status = FeatureStatus::Merged;
    f.branch_sha = Some(sha.to_string());
    f
}

fn group_with(id: &str, children: &[GroupChild]) -> Group {
    let mut g = make_group(id);
    g.children = children.to_vec();
    g
}

#[test]
fn a_complete_group_without_a_release_tag_is_due_and_a_tagged_or_open_one_is_not() {
    let mut db = Database::new();
    db.add_feature(merged("a", &"1".repeat(40)));
    db.add_feature(merged("b", &"2".repeat(40)));
    db.add_feature(make_feature("open"));
    db.add_group(group_with(
        "done",
        &[
            GroupChild::Feature("a".into()),
            GroupChild::Feature("b".into()),
        ],
    ));
    db.add_group(group_with("tagged", &[GroupChild::Feature("b".into())]));
    db.add_group(group_with(
        "working",
        &[
            GroupChild::Feature("a".into()),
            GroupChild::Feature("open".into()),
        ],
    ));
    db.add_group(group_with("empty", &[]));
    let mut dropped = make_feature("dropped");
    dropped.status = FeatureStatus::Wontfix;
    db.add_feature(dropped);
    db.add_group(group_with(
        "wontfix-only",
        &[GroupChild::Feature("dropped".into())],
    ));
    db.add_group(group_with("parent", &[GroupChild::Group("done".into())]));

    let tags = vec!["tagged/v2026.10.01".to_string(), "other/v1".to_string()];
    assert_eq!(
        forgectl::release_complete_groups(&db),
        vec!["done", "parent", "tagged"],
        "complete groups with a merged feature beneath them, and nothing else (not the wontfix-only one)"
    );
    assert_eq!(
        forgectl::release_untagged_groups(&db, &tags),
        vec!["done", "parent"]
    );
    assert!(forgectl::group_has_release_tag(&tags, "tagged"));
    assert!(
        !forgectl::group_has_release_tag(&tags, "tag"),
        "a prefix is not a match"
    );
    assert_eq!(
        forgectl::release_groups_containing(&db, "a"),
        vec!["done", "parent", "working"]
    );
    assert_eq!(
        forgectl::release_leaf_features(&db, "parent"),
        vec!["a", "b"]
    );
}

#[test]
fn the_reminder_names_the_group_the_trunk_and_the_exact_command() {
    let mut db = Database::new();
    db.add_feature(merged("a", &"a".repeat(40)));
    db.add_group(group_with("web", &[GroupChild::Feature("a".into())]));
    let lines = forgectl::release_reminder_lines(&db, "main", &["web".to_string()], 1791571460);
    assert_eq!(
        lines,
        vec![
            "group web is complete and has no web/v* tag on main; cut it with:".to_string(),
            format!(
                "  forgectl release-tag web 2026.10.09 --sha {}",
                "a".repeat(40)
            ),
        ]
    );
    assert!(forgectl::release_reminder_lines(&db, "main", &[], 0).is_empty());
}

#[test]
fn the_release_commit_is_the_last_merged_features_branch_head_or_its_merge_commit() {
    let _guard = lock_cwd();
    let repo = init_repo("release-cadence-sha");
    in_dir(&repo, || {
        sh(&repo, "git commit -q --allow-empty -m first");
        let first = forge_git::git_head_sha("HEAD").unwrap();
        sh(&repo, "git commit -q --allow-empty -m second");
        let second = forge_git::git_head_sha("HEAD").unwrap();
        let mut db = Database::new();
        db.add_feature(merged("early", &first));
        db.add_feature(merged("late", &second));
        let mut no_branch = make_feature("by-merge");
        no_branch.status = FeatureStatus::Merged;
        no_branch.merge_commit = Some(first.clone());
        db.add_feature(no_branch);
        db.add_group(group_with(
            "g",
            &[
                GroupChild::Feature("late".into()),
                GroupChild::Feature("early".into()),
            ],
        ));
        db.add_group(group_with("m", &[GroupChild::Feature("by-merge".into())]));
        db.add_group(group_with("none", &[GroupChild::Feature("missing".into())]));
        assert_eq!(forgectl::release_sha_for(&db, "g"), Some(second));
        assert_eq!(forgectl::release_sha_for(&db, "m"), Some(first));
        assert_eq!(forgectl::release_sha_for(&db, "none"), None);
    });
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn release_tags_are_read_from_trunk_and_calver_is_the_version() {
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
    assert_eq!(forgectl::release_calver(0), "1970.01.01");
    assert_eq!(forgectl::release_calver(1791571460), "2026.10.09");
    assert_eq!(forgectl::release_calver(951_782_400), "2000.02.29");
}
