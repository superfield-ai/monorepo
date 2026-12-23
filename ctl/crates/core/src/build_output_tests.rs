use super::*;

/// A fresh, canonical scratch dir. The tests use it as the build root they
/// pass to register and release.
fn scratch(name: &str) -> PathBuf {
    let d = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../target/test-scratch")
        .join(format!("build-output-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

fn make_dir(root: &Path, name: &str) -> PathBuf {
    let d = root.join(name);
    std::fs::create_dir_all(d.join("debug")).unwrap();
    std::fs::write(d.join("debug/artifact"), b"x").unwrap();
    d
}

fn rec(feature: &str, dir: &Path) -> OwnerRecord {
    OwnerRecord {
        feature: feature.into(),
        members: Vec::new(),
        dir: dir.to_path_buf(),
        owner: "ci-user:test".into(),
        created: 1,
    }
}

fn state(id: &str) -> FeatureState {
    match id {
        "merged-f" | "abandoned-f" => FeatureState::Finished,
        "active-f" => FeatureState::Active,
        _ => FeatureState::Unknown,
    }
}

#[test]
fn only_the_merged_features_dir_is_freed() {
    let root = scratch("two");
    let ledger = root.join(LEDGER_FILE);
    let merged = make_dir(&root, "merged");
    let active = make_dir(&root, "active");
    register(&ledger, &root, rec("merged-f", &merged)).unwrap();
    register(&ledger, &root, rec("active-f", &active)).unwrap();
    let lines = release(&ledger, &root, None, &[], &state, &|_| false, false).unwrap();
    assert!(!merged.exists(), "merged feature's dir must be freed");
    assert!(active.exists(), "in-progress feature's dir must stay");
    assert!(lines.iter().any(|l| l.dir == merged && l.outcome == Outcome::Freed));
    assert!(lines.iter().any(|l| l.dir == active && l.outcome == Outcome::KeptActive));
    let left = read_ledger(&ledger).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].dir, active);
}

#[test]
fn abandoned_feature_is_freed_and_unknown_feature_is_kept() {
    let root = scratch("abandoned");
    let ledger = root.join(LEDGER_FILE);
    let a = make_dir(&root, "a");
    let u = make_dir(&root, "u");
    register(&ledger, &root, rec("abandoned-f", &a)).unwrap();
    register(&ledger, &root, rec("not-in-plan", &u)).unwrap();
    release(&ledger, &root, None, &[], &state, &|_| false, false).unwrap();
    assert!(!a.exists());
    assert!(u.exists());
}

#[test]
fn defeat_open_file_under_the_dir_refuses_release() {
    let root = scratch("open");
    let ledger = root.join(LEDGER_FILE);
    let merged = make_dir(&root, "merged");
    register(&ledger, &root, rec("merged-f", &merged)).unwrap();
    // This process holds a file open under the dir: the real /proc check sees it.
    let held = std::fs::File::open(merged.join("debug/artifact")).unwrap();
    let lines = release(&ledger, &root, None, &[], &state, &dir_in_use, false).unwrap();
    assert!(merged.exists(), "an open file must stop the release");
    assert_eq!(lines[0].outcome, Outcome::KeptInUse);
    assert_eq!(read_ledger(&ledger).unwrap().len(), 1, "record stays");
    drop(held);
    let lines = release(&ledger, &root, None, &[], &state, &dir_in_use, false).unwrap();
    assert_eq!(lines[0].outcome, Outcome::Freed);
    assert!(!merged.exists());
}

#[test]
fn defeat_deleted_record_leaves_dir_and_reports_unowned() {
    let root = scratch("unowned");
    let ledger = root.join(LEDGER_FILE);
    let merged = make_dir(&root, "merged");
    register(&ledger, &root, rec("merged-f", &merged)).unwrap();
    std::fs::write(&ledger, "").unwrap(); // the record is deleted
    let lines = release(
        &ledger,
        &root,
        None,
        std::slice::from_ref(&merged),
        &state,
        &|_| false,
        false,
    )
    .unwrap();
    assert!(merged.exists(), "no record means no ownership, so no delete");
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].outcome, Outcome::Unowned);
}

#[test]
fn age_never_frees() {
    let root = scratch("age");
    let ledger = root.join(LEDGER_FILE);
    let d = make_dir(&root, "old");
    let mut r = rec("active-f", &d);
    r.created = 0;
    register(&ledger, &root, r).unwrap();
    release(&ledger, &root, None, &[], &state, &|_| false, false).unwrap();
    assert!(d.exists());
}

/// A batch dir's record: the batch name, then its members.
fn batch_rec(name: &str, members: &[&str], dir: &Path) -> OwnerRecord {
    OwnerRecord {
        members: members.iter().map(|m| m.to_string()).collect(),
        ..rec(name, dir)
    }
}

/// `forgectl-build-output-owns-batch-dirs`: a batch dir stays while any member
/// is active and is freed once every member is merged or abandoned.
/// Defeat run: judge only the first member in `OwnerRecord::state`, and the
/// first release frees the dir while `second` is still active.
#[test]
fn a_batch_dir_is_kept_while_one_member_is_active_and_freed_when_all_are_finished() {
    use std::cell::RefCell;
    let root = scratch("batch");
    let ledger = root.join(LEDGER_FILE);
    let d = make_dir(&root, "integration-b1");
    register(&ledger, &root, batch_rec("integration-b1", &["first", "second"], &d)).unwrap();
    let merged: RefCell<Vec<&str>> = RefCell::new(vec!["first"]);
    let plan = |id: &str| match id {
        "first" | "second" if merged.borrow().contains(&id) => FeatureState::Finished,
        "first" | "second" => FeatureState::Active,
        _ => FeatureState::Unknown,
    };
    // The release after the first member merges: the second is still active.
    let lines = release(&ledger, &root, Some("first"), &[], &plan, &|_| false, false).unwrap();
    assert!(d.exists(), "a batch dir must stay while a member is active");
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].outcome, Outcome::KeptActive);
    assert_eq!(read_ledger(&ledger).unwrap().len(), 1, "the record stays");
    // A dir in use is kept as for a one-feature record.
    merged.borrow_mut().push("second");
    let lines = release(&ledger, &root, Some("second"), &[], &plan, &|_| true, false).unwrap();
    assert_eq!(lines[0].outcome, Outcome::KeptInUse);
    assert!(d.exists());
    // The release after the last member merges frees it.
    let lines = release(&ledger, &root, Some("second"), &[], &plan, &|_| false, false).unwrap();
    assert_eq!(lines[0].outcome, Outcome::Freed);
    assert!(!d.exists(), "every member is merged, so the dir is freed");
    assert!(read_ledger(&ledger).unwrap().is_empty());
}

/// A batch member that left the plan keeps the dir, as an unknown feature does.
#[test]
fn a_batch_with_a_member_not_in_the_plan_is_kept() {
    let root = scratch("batch-unknown");
    let ledger = root.join(LEDGER_FILE);
    let d = make_dir(&root, "integration-b2");
    register(&ledger, &root, batch_rec("integration-b2", &["merged-f", "gone"], &d)).unwrap();
    let lines = release(&ledger, &root, None, &[], &state, &|_| false, false).unwrap();
    assert_eq!(lines[0].outcome, Outcome::KeptUnknownFeature);
    assert!(d.exists());
}

/// A ledger line written by the forgectl before batches (no `members`) reads
/// as a one-feature record, is rewritten byte for byte, and releases as before.
#[test]
fn a_one_feature_ledger_of_the_old_format_reads_and_releases_unchanged() {
    let root = scratch("old-format");
    let ledger = root.join(LEDGER_FILE);
    let merged = make_dir(&root, "merged");
    let active = make_dir(&root, "active");
    let old_line = |f: &str, d: &Path| {
        format!(
            "{{\"feature\":\"{f}\",\"dir\":\"{}\",\"owner\":\"ci-user:test\",\"created\":1}}\n",
            d.display()
        )
    };
    let active_line = old_line("active-f", &active);
    std::fs::write(&ledger, format!("{}{active_line}", old_line("merged-f", &merged))).unwrap();
    let read = read_ledger(&ledger).unwrap();
    assert_eq!(read[0], rec("merged-f", &merged));
    assert_eq!(read[0].member_ids(), vec!["merged-f"]);
    let lines = release(&ledger, &root, None, &[], &state, &|_| false, false).unwrap();
    assert!(lines.iter().any(|l| l.dir == merged && l.outcome == Outcome::Freed));
    assert!(lines.iter().any(|l| l.dir == active && l.outcome == Outcome::KeptActive));
    assert!(!merged.exists());
    assert!(active.exists());
    assert_eq!(std::fs::read_to_string(&ledger).unwrap(), active_line);
}

#[test]
fn dry_run_changes_nothing_and_feature_filter_limits_scope() {
    let root = scratch("dry");
    let ledger = root.join(LEDGER_FILE);
    let m = make_dir(&root, "m");
    register(&ledger, &root, rec("merged-f", &m)).unwrap();
    let lines = release(&ledger, &root, None, &[], &state, &|_| false, true).unwrap();
    assert_eq!(lines[0].outcome, Outcome::Freed);
    assert!(m.exists());
    assert_eq!(read_ledger(&ledger).unwrap().len(), 1);
    let lines = release(&ledger, &root, Some("other"), &[], &state, &|_| false, false).unwrap();
    assert!(lines.is_empty());
    assert!(m.exists());
}

#[test]
fn register_refuses_relative_path_and_replaces_same_dir() {
    let root = scratch("reg");
    let ledger = root.join(LEDGER_FILE);
    assert!(register(&ledger, &root, rec("f", Path::new("relative/target"))).is_err());
    let d = make_dir(&root, "d");
    register(&ledger, &root, rec("f1", &d)).unwrap();
    register(&ledger, &root, rec("f2", &d)).unwrap();
    let r = read_ledger(&ledger).unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].feature, "f2");
}

/// CTL-N-9. The build root is `<scratch>/home/tmp/monorepo-ci-user`, shaped
/// like the real `$HOME/tmp/monorepo-ci-user`. `<scratch>/home/Documents` is
/// the victim. A lexical compare accepts `<build root>/../../Documents`.
/// Defeat run: drop the canonicalise in `checked_dir` and this test sees the
/// victim deleted.
#[test]
fn a_record_naming_home_tmp_dotdot_documents_is_refused_at_register_and_release() {
    let s = scratch("dotdot");
    let home = s.join("home");
    let build_root = home.join("tmp/monorepo-ci-user");
    std::fs::create_dir_all(&build_root).unwrap();
    let victim = make_dir(&home, "Documents");
    let ledger = s.join(LEDGER_FILE);

    // $HOME/tmp/../Documents, the same through the build root, and a symlink
    // under the build root that points at the victim.
    let via_tmp = home.join("tmp/../Documents");
    let via_root = build_root.join("../../Documents");
    let link = build_root.join("link");
    std::os::unix::fs::symlink(&victim, &link).unwrap();

    // Any process can append a ledger line. Release must refuse each one.
    let mut text = String::new();
    for p in [&via_root, &via_tmp, &link] {
        text.push_str(&serde_json::to_string(&rec("merged-f", p)).unwrap());
        text.push('\n');
    }
    std::fs::write(&ledger, text).unwrap();
    let lines = release(&ledger, &build_root, None, &[], &state, &|_| false, false).unwrap();
    assert!(victim.join("debug/artifact").exists(), "the victim survives");
    assert!(link.exists(), "the symlink is not followed or removed");
    assert_eq!(lines.len(), 3);
    for l in &lines {
        assert!(matches!(l.outcome, Outcome::Refused(_)), "{l:?}");
    }
    assert_eq!(read_ledger(&ledger).unwrap().len(), 3, "refused records stay");

    // Register refuses the same paths and writes nothing.
    std::fs::write(&ledger, "").unwrap();
    for p in [&via_tmp, &via_root] {
        let err = register(&ledger, &build_root, rec("merged-f", p)).unwrap_err();
        assert!(err.contains("not under the build root"), "{err}");
    }
    let err = register(&ledger, &build_root, rec("merged-f", &link)).unwrap_err();
    assert!(err.contains("symlink"), "{err}");
    // The root itself is not a dir under it.
    assert!(register(&ledger, &build_root, rec("merged-f", &build_root)).is_err());
    assert!(read_ledger(&ledger).unwrap().is_empty(), "nothing was registered");
}

/// CTL-N-10. Every register holds the ledger lock from read to rename, so no
/// record is lost to a concurrent writer.
#[test]
fn two_parallel_registers_keep_both_records() {
    let root = scratch("parallel");
    let ledger = root.join(LEDGER_FILE);
    let n = 16;
    let dirs: Vec<PathBuf> = (0..n).map(|i| make_dir(&root, &format!("d{i}"))).collect();
    std::thread::scope(|s| {
        for (i, d) in dirs.iter().enumerate() {
            let ledger = &ledger;
            let root = &root;
            s.spawn(move || register(ledger, root, rec(&format!("f{i}"), d)).unwrap());
        }
    });
    let got: BTreeSet<PathBuf> = read_ledger(&ledger)
        .unwrap()
        .into_iter()
        .map(|r| r.dir)
        .collect();
    assert_eq!(got, dirs.into_iter().collect::<BTreeSet<_>>());
    // No temporary file is left behind.
    let leftovers: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn refuses_a_dir_that_is_not_strictly_under_the_build_root() {
    // Calls the guard directly: a regression must not delete a parent of the root.
    let s = scratch("guard");
    let root = s.join("root");
    std::fs::create_dir_all(&root).unwrap();
    let child = make_dir(&root, "child");
    assert!(unsafe_path(&s, &root).is_some(), "the root's parent");
    assert!(unsafe_path(&root, &root).is_some(), "the root itself");
    assert!(unsafe_path(Path::new("/"), &root).is_some());
    assert!(unsafe_path(Path::new("rel"), &root).is_some());
    assert!(unsafe_path(&root.join("child/../.."), &root).is_some());
    assert!(unsafe_path(&root.join("child/debug/artifact"), &root).is_some(), "a file");
    assert!(unsafe_path(&child, &root).is_none());
    assert!(unsafe_path(&root.join("child/../child"), &root).is_none());
}

#[test]
fn a_read_only_tree_is_freed_and_the_bytes_are_reported() {
    use std::os::unix::fs::PermissionsExt;
    let root = scratch("readonly");
    let ledger = root.join(LEDGER_FILE);
    let dir = make_dir(&root, "ro");
    std::fs::write(dir.join("debug/big"), vec![0u8; 4096]).unwrap();
    std::fs::set_permissions(dir.join("debug/artifact"), std::fs::Permissions::from_mode(0o444))
        .unwrap();
    std::fs::set_permissions(dir.join("debug"), std::fs::Permissions::from_mode(0o555)).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    register(&ledger, &root, rec("merged-f", &dir)).unwrap();
    let lines = release(&ledger, &root, None, &[], &state, &|_| false, false).unwrap();
    assert!(!dir.exists(), "the read-only tree must be gone");
    let l = lines.iter().find(|l| l.dir == dir).unwrap();
    assert_eq!(l.outcome, Outcome::Freed);
    assert_eq!(l.bytes, 4097);
}

/// A dir whose logs could not be kept is not deleted, and the keeper runs only
/// for a dir every guard has passed.
#[test]
fn a_failed_keeper_leaves_the_dir_and_its_record() {
    let root = scratch("keeper");
    let ledger = root.join(LEDGER_FILE);
    let merged = make_dir(&root, "merged");
    let active = make_dir(&root, "active");
    register(&ledger, &root, rec("merged-f", &merged)).unwrap();
    register(&ledger, &root, rec("active-f", &active)).unwrap();
    let seen = std::cell::RefCell::new(Vec::new());
    let lines = release_keeping(&ledger, &root, None, &[], &state, &|_| false, false, &|_, d| {
        seen.borrow_mut().push(d.to_path_buf());
        Err("disk full".to_string())
    })
    .unwrap();
    assert_eq!(*seen.borrow(), vec![merged.clone()]);
    assert!(merged.join("debug/artifact").exists(), "the dir must stay");
    let l = lines.iter().find(|l| l.dir == merged).unwrap();
    assert!(matches!(&l.outcome, Outcome::Refused(why) if why.contains("disk full")), "{l:?}");
    assert_eq!(read_ledger(&ledger).unwrap().len(), 2);
}
