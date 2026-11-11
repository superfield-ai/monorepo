use super::*;

// SCOUT(forgectl-build-output-release-path-safety) TEST: this helper does not change; its return value is the
// build_root the seven tests below (each marked) pass to register and release.
fn scratch(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_MANIFEST_DIR"))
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

// SCOUT(forgectl-build-output-release-path-safety) TEST: register/release gain a build_root parameter: pass the
// scratch root (the dir scratch(name) returns) as build_root.
#[test]
fn only_the_merged_features_dir_is_freed() {
    let root = scratch("two");
    let ledger = root.join(LEDGER_FILE);
    let merged = make_dir(&root, "merged");
    let active = make_dir(&root, "active");
    register(&ledger, rec("merged-f", &merged)).unwrap();
    register(&ledger, rec("active-f", &active)).unwrap();
    let lines = release(&ledger, None, &[], &state, &|_| false, false).unwrap();
    assert!(!merged.exists(), "merged feature's dir must be freed");
    assert!(active.exists(), "in-progress feature's dir must stay");
    assert!(lines.iter().any(|l| l.dir == merged && l.outcome == Outcome::Freed));
    assert!(lines.iter().any(|l| l.dir == active && l.outcome == Outcome::KeptActive));
    let left = read_ledger(&ledger).unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].dir, active);
}

// SCOUT(forgectl-build-output-release-path-safety) TEST: register/release gain a build_root parameter: pass the
// scratch root (the dir scratch(name) returns) as build_root.
#[test]
fn abandoned_feature_is_freed_and_unknown_feature_is_kept() {
    let root = scratch("abandoned");
    let ledger = root.join(LEDGER_FILE);
    let a = make_dir(&root, "a");
    let u = make_dir(&root, "u");
    register(&ledger, rec("abandoned-f", &a)).unwrap();
    register(&ledger, rec("not-in-plan", &u)).unwrap();
    release(&ledger, None, &[], &state, &|_| false, false).unwrap();
    assert!(!a.exists());
    assert!(u.exists());
}

// SCOUT(forgectl-build-output-release-path-safety) TEST: register/release gain a build_root parameter: pass the
// scratch root (the dir scratch(name) returns) as build_root.
#[test]
fn defeat_open_file_under_the_dir_refuses_release() {
    let root = scratch("open");
    let ledger = root.join(LEDGER_FILE);
    let merged = make_dir(&root, "merged");
    register(&ledger, rec("merged-f", &merged)).unwrap();
    // This process holds a file open under the dir: the real /proc check sees it.
    let held = std::fs::File::open(merged.join("debug/artifact")).unwrap();
    let lines = release(&ledger, None, &[], &state, &dir_in_use, false).unwrap();
    assert!(merged.exists(), "an open file must stop the release");
    assert_eq!(lines[0].outcome, Outcome::KeptInUse);
    assert_eq!(read_ledger(&ledger).unwrap().len(), 1, "record stays");
    drop(held);
    let lines = release(&ledger, None, &[], &state, &dir_in_use, false).unwrap();
    assert_eq!(lines[0].outcome, Outcome::Freed);
    assert!(!merged.exists());
}

// SCOUT(forgectl-build-output-release-path-safety) TEST: register/release gain a build_root parameter: pass the
// scratch root (the dir scratch(name) returns) as build_root.
#[test]
fn defeat_deleted_record_leaves_dir_and_reports_unowned() {
    let root = scratch("unowned");
    let ledger = root.join(LEDGER_FILE);
    let merged = make_dir(&root, "merged");
    register(&ledger, rec("merged-f", &merged)).unwrap();
    std::fs::write(&ledger, "").unwrap(); // the record is deleted
    let lines = release(&ledger, None, std::slice::from_ref(&merged), &state, &|_| false, false).unwrap();
    assert!(merged.exists(), "no record means no ownership, so no delete");
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].outcome, Outcome::Unowned);
}

// SCOUT(forgectl-build-output-release-path-safety) TEST: register/release gain a build_root parameter: pass the
// scratch root (the dir scratch(name) returns) as build_root.
#[test]
fn age_never_frees() {
    let root = scratch("age");
    let ledger = root.join(LEDGER_FILE);
    let d = make_dir(&root, "old");
    let mut r = rec("active-f", &d);
    r.created = 0;
    register(&ledger, r).unwrap();
    release(&ledger, None, &[], &state, &|_| false, false).unwrap();
    assert!(d.exists());
}

// SCOUT(forgectl-build-output-release-path-safety) TEST: register/release gain a build_root parameter: pass the
// scratch root (the dir scratch(name) returns) as build_root.
#[test]
fn dry_run_changes_nothing_and_feature_filter_limits_scope() {
    let root = scratch("dry");
    let ledger = root.join(LEDGER_FILE);
    let m = make_dir(&root, "m");
    register(&ledger, rec("merged-f", &m)).unwrap();
    let lines = release(&ledger, None, &[], &state, &|_| false, true).unwrap();
    assert_eq!(lines[0].outcome, Outcome::Freed);
    assert!(m.exists());
    assert_eq!(read_ledger(&ledger).unwrap().len(), 1);
    let lines = release(&ledger, Some("other"), &[], &state, &|_| false, false).unwrap();
    assert!(lines.is_empty());
    assert!(m.exists());
}

// SCOUT(forgectl-build-output-release-path-safety) TEST: register/release gain a build_root parameter: pass the
// scratch root (the dir scratch(name) returns) as build_root.
#[test]
fn register_refuses_relative_path_and_replaces_same_dir() {
    let root = scratch("reg");
    let ledger = root.join(LEDGER_FILE);
    assert!(register(&ledger, rec("f", Path::new("relative/target"))).is_err());
    let d = make_dir(&root, "d");
    register(&ledger, rec("f1", &d)).unwrap();
    register(&ledger, rec("f2", &d)).unwrap();
    let r = read_ledger(&ledger).unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].feature, "f2");
}

// SCOUT(forgectl-build-output-release-path-safety) TEST: add
// `fn a_record_naming_home_tmp_dotdot_documents_is_refused_at_register_and_release()` ($HOME/tmp/../Documents and a
// symlink into it: register errs; a hand-appended ledger line is Refused by release and the target survives), and
// `fn two_parallel_registers_keep_both_records()` (threads registering different dirs; read_ledger holds both).
// The tests above build records under scratch(name) (CARGO_MANIFEST_DIR/../../target/test-scratch, canonicalised);
// that scratch root is the build root they pass to register and release.
// SCOUT(forgectl-build-output-release-path-safety) TEST: refuses_a_dir_that_holds_home calls unsafe_path directly;
// rewrite its five assertions against the new `unsafe_path(dir: &Path, build_root: &Path) -> Option<String>` and a
// scratch build root.
#[test]
fn refuses_a_dir_that_holds_home() {
    // Calls the guard directly: a regression must not delete a real parent of home.
    let home = Path::new("/home/someone");
    assert!(unsafe_path(Path::new("/home"), Some(home)).is_some());
    assert!(unsafe_path(home, Some(home)).is_some());
    assert!(unsafe_path(Path::new("/"), None).is_some());
    assert!(unsafe_path(Path::new("rel"), None).is_some());
    assert!(unsafe_path(Path::new("/home/someone/tmp/t"), Some(home)).is_none());
}
