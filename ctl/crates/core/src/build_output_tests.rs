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
        worktree: None,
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

type Keeper<'a> = &'a dyn Fn(&OwnerRecord, &Path) -> Result<u64, String>;

/// [`super::release`] with no logs to keep, the real remover, and every
/// worktree live.
fn release(
    ledger: &Path,
    build_root: &Path,
    feature: Option<&str>,
    also_check: &[PathBuf],
    state: &dyn Fn(&str) -> FeatureState,
    in_use: &dyn Fn(&Path) -> bool,
    dry_run: bool,
) -> Result<Vec<Line>, String> {
    let probe = Probe {
        state,
        worktree_gone: &|_, _| false,
        in_use,
        keep_first: &|_, _| Ok(0),
        remove: &remove_path,
    };
    let select = feature.map_or(Select::All, Select::Named);
    super::release(ledger, build_root, select, also_check, &probe, dry_run)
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
    assert!(checked_dir(&s, &root).is_err(), "the root's parent");
    assert!(checked_dir(&root, &root).is_err(), "the root itself");
    assert!(checked_dir(Path::new("/"), &root).is_err());
    assert!(checked_dir(Path::new("rel"), &root).is_err());
    assert!(checked_dir(&root.join("child/../.."), &root).is_err());
    assert!(checked_dir(&root.join("child/debug/artifact"), &root).is_err(), "a file");
    assert!(checked_dir(&child, &root).is_ok());
    assert!(checked_dir(&root.join("child/../child"), &root).is_ok());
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
    let keeper: Keeper = &|_, d| {
        seen.borrow_mut().push(d.to_path_buf());
        Err("disk full".to_string())
    };
    let probe = Probe {
        state: &state,
        worktree_gone: &|_, _| false,
        in_use: &|_| false,
        keep_first: keeper,
        remove: &remove_path,
    };
    let lines = super::release(&ledger, &root, Select::All, &[], &probe, false).unwrap();
    assert_eq!(*seen.borrow(), vec![merged.clone()]);
    assert!(merged.join("debug/artifact").exists(), "the dir must stay");
    let l = lines.iter().find(|l| l.dir == merged).unwrap();
    assert!(matches!(&l.outcome, Outcome::Refused(why) if why.contains("disk full")), "{l:?}");
    assert_eq!(read_ledger(&ledger).unwrap().len(), 2);
}

// --- build-output-owned-by-worktree ---

/// The record `register --worktree` writes for a worktree no feature owns.
fn worktree_rec(worktree: &Path, dir: &Path) -> OwnerRecord {
    let name = worktree.file_name().unwrap().to_string_lossy();
    OwnerRecord {
        worktree: Some(worktree.to_path_buf()),
        owner: worktree.display().to_string(),
        ..rec(&format!("worktree-{name}"), dir)
    }
}

/// A repo's git common dir, a worktree of it and the worktree's build dir.
struct Owned {
    ledger: PathBuf,
    root: PathBuf,
    common: PathBuf,
    worktree: PathBuf,
    entry: PathBuf,
    dir: PathBuf,
}

impl Owned {
    fn new(name: &str) -> Owned {
        let s = scratch(name);
        let root = s.join("builds");
        let (common, worktree) = (s.join("repo/.git"), s.join("trees/adhoc-1"));
        let entry = common.join("worktrees/adhoc-1");
        for d in [&root, &entry, &worktree] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(entry.join("gitdir"), format!("{}/.git\n", worktree.display())).unwrap();
        let dir = make_dir(&root, "adhoc-1");
        let ledger = s.join(LEDGER_FILE);
        Owned { ledger, root, common, worktree, entry, dir }
    }

    /// A release of every record with the real worktree check.
    fn release(&self) -> Vec<Line> {
        let probe = Probe {
            state: &state,
            worktree_gone: &|w, d| worktree_gone(w, d, &self.common),
            in_use: &|_| false,
            keep_first: &|_, _| Ok(0),
            remove: &remove_path,
        };
        super::release(&self.ledger, &self.root, Select::All, &[], &probe, false).unwrap()
    }

    fn assert_kept(&self, why: &str) {
        let lines = self.release();
        assert!(self.dir.join("debug/artifact").exists(), "{why}");
        assert_eq!(lines[0].outcome, Outcome::KeptWorktree(self.worktree.clone()), "{why}");
        assert_eq!(read_ledger(&self.ledger).unwrap().len(), 1, "the record stays: {why}");
    }
}

/// Defeat run: make `worktree_gone` always answer true, and the first
/// assertion finds the live worktree's dir deleted.
#[test]
fn a_worktree_owned_dir_is_freed_only_when_path_and_git_entry_are_gone() {
    let o = Owned::new("wt-owned");
    register(&o.ledger, &o.root, worktree_rec(&o.worktree, &o.dir)).unwrap();
    o.assert_kept("the worktree is live");
    // The entry alone is gone, as after a prune while the path was hidden.
    let parked = o.common.join("parked");
    std::fs::rename(&o.entry, &parked).unwrap();
    o.assert_kept("the path exists");
    std::fs::rename(&parked, &o.entry).unwrap();
    std::fs::remove_dir(&o.worktree).unwrap();
    o.assert_kept("git still lists the path");
    std::fs::remove_dir_all(&o.entry).unwrap();
    let lines = o.release();
    assert_eq!(lines[0].outcome, Outcome::Freed);
    assert!(!o.dir.exists());
    assert!(read_ledger(&o.ledger).unwrap().is_empty());
}

/// Each doubt about the worktree counts as a live one.
#[test]
fn a_worktree_that_cannot_be_judged_counts_as_live() {
    let o = Owned::new("wt-doubt");
    std::fs::remove_dir(&o.worktree).unwrap();
    let gone = |w: &Path| worktree_gone(w, &o.dir, &o.common);
    // A live worktree of the same name elsewhere builds in the same dir.
    std::fs::write(o.entry.join("gitdir"), "/elsewhere/adhoc-1/.git\n").unwrap();
    assert!(!gone(&o.worktree), "same name elsewhere");
    std::fs::write(o.entry.join("gitdir"), "").unwrap();
    assert!(!gone(&o.worktree), "an entry that names nothing");
    std::fs::remove_file(o.entry.join("gitdir")).unwrap();
    std::fs::create_dir(o.entry.join("gitdir")).unwrap();
    assert!(!gone(&o.worktree), "an entry that cannot be read");
    std::fs::remove_dir_all(&o.entry).unwrap();
    assert!(!gone(Path::new("trees/adhoc-1")), "a relative path");
    // The path runs through a file, so it fails with ENOTDIR and not ENOENT.
    std::fs::write(o.common.join("file"), "").unwrap();
    assert!(!gone(&o.common.join("file/adhoc-1")), "a path that cannot be read");
    assert!(!worktree_gone(&o.worktree, &o.dir, &o.common.join("absent")), "no git dir");
    // An unrelated worktree does not keep it, and neither does no entry at all.
    std::fs::create_dir_all(o.common.join("worktrees/other")).unwrap();
    std::fs::write(o.common.join("worktrees/other/gitdir"), "/trees/adhoc-10/.git\n").unwrap();
    assert!(gone(&o.worktree));
    std::fs::remove_dir_all(o.common.join("worktrees")).unwrap();
    assert!(gone(&o.worktree));
}

#[test]
fn register_if_absent_leaves_a_feature_or_batch_record_byte_for_byte() {
    let o = Owned::new("wt-existing");
    // Written by hand with odd spacing: a rewrite would change the bytes.
    let feature = format!(
        "{{\"feature\": \"active-f\",  \"dir\":\"{}\",\"owner\":\"ci-user:t\",\"created\":7}}\n\n",
        o.dir.display()
    );
    let batch = format!(
        "{{\"feature\":\"integration-b\", \"members\":[\"merged-f\",\"active-f\"],\"dir\":\"{}\",\"owner\":\"ci-user:t\",\"created\":7}}\n",
        o.dir.display()
    );
    for (text, owner) in [(feature, "active-f"), (batch, "integration-b")] {
        std::fs::write(&o.ledger, &text).unwrap();
        let new = worktree_rec(&o.worktree, &o.dir);
        let old = register_if_absent(&o.ledger, &o.root, new).unwrap();
        assert_eq!(old.unwrap().feature, owner);
        assert_eq!(std::fs::read_to_string(&o.ledger).unwrap(), text);
    }
    std::fs::write(&o.ledger, "").unwrap();
    let new = worktree_rec(&o.worktree, &o.dir);
    assert_eq!(register_if_absent(&o.ledger, &o.root, new.clone()).unwrap(), None);
    assert_eq!(read_ledger(&o.ledger).unwrap(), vec![new]);
}

/// The rule for a dir with no record holds, whatever its worktree.
#[test]
fn a_dir_with_no_record_is_unowned_and_kept_when_no_worktree_has_its_name() {
    let o = Owned::new("wt-unowned");
    let stray = make_dir(&o.root, "gone-worktree");
    let probe = Probe {
        state: &state,
        worktree_gone: &|_, _| true,
        in_use: &|_| false,
        keep_first: &|_, _| Ok(0),
        remove: &remove_path,
    };
    let also = [stray.clone()];
    let lines = super::release(&o.ledger, &o.root, Select::All, &also, &probe, false).unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!((&lines[0].dir, &lines[0].outcome), (&stray, &Outcome::Unowned));
    assert!(stray.join("debug/artifact").exists());
}

/// Plan state decides a feature's dir. Its worktree is never asked about.
#[test]
fn an_active_features_dir_is_kept_when_its_worktree_is_gone() {
    let o = Owned::new("wt-active");
    let mut r = rec("active-f", &o.dir);
    r.owner = o.worktree.display().to_string();
    register(&o.ledger, &o.root, r).unwrap();
    std::fs::remove_dir(&o.worktree).unwrap();
    std::fs::remove_dir_all(&o.entry).unwrap();
    assert_eq!(o.release()[0].outcome, Outcome::KeptActive);
    assert!(o.dir.join("debug/artifact").exists());
}

/// A landing's second pass considers the worktree-owned dirs only.
#[test]
fn select_worktree_owned_leaves_feature_records_unreported() {
    let o = Owned::new("wt-select");
    let merged = make_dir(&o.root, "merged");
    register(&o.ledger, &o.root, rec("merged-f", &merged)).unwrap();
    register(&o.ledger, &o.root, worktree_rec(&o.worktree, &o.dir)).unwrap();
    let probe = Probe {
        state: &state,
        worktree_gone: &|_, _| true,
        in_use: &|_| false,
        keep_first: &|_, _| Ok(0),
        remove: &remove_path,
    };
    let lines =
        super::release(&o.ledger, &o.root, Select::WorktreeOwned, &[], &probe, false).unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!((&lines[0].dir, &lines[0].outcome), (&o.dir, &Outcome::Freed));
    assert!(merged.exists());
    assert_eq!(read_ledger(&o.ledger).unwrap(), vec![rec("merged-f", &merged)]);
}

/// The host of 22 December 2026: the filesystem 259:5 is mounted at /drive2,
/// so a container's mount of a build dir has a root without that prefix.
/// Defeat run: drop the mountinfo match in `dir_in_use_in`, and the container
/// is not seen.
#[test]
fn a_dir_mounted_at_another_path_is_in_use_and_a_sibling_with_its_prefix_is_not() {
    let proc = scratch("mountinfo");
    let host = "31 1 259:8 / / rw,relatime shared:1 - ext4 /dev/nvme3n1p2 rw\n\
                90 31 259:5 / /drive2 rw,relatime shared:64 - ext4 /dev/nvme2n1p1 rw\n\
                91 31 0:47 / /drive2/k3s/pod rw - tmpfs tmpfs rw\n";
    let write = |pid: &str, text: &str| {
        std::fs::create_dir_all(proc.join(pid)).unwrap();
        std::fs::write(proc.join(pid).join("mountinfo"), text).unwrap();
    };
    write("self", host);
    write("10", host);
    let builds = Path::new("/drive2/home/u/tmp/monorepo-ci-user");
    let used = |name: &str| dir_in_use_in(&proc, &builds.join(name));
    assert!(!used("wt-a"), "only the host's own mounts: nothing uses the dir");
    let container = |device: &str, root: &str| {
        format!(
            "700 600 0:60 / / rw - overlay overlay rw\n\
             701 700 {device} {root} /target rw,relatime - ext4 /dev/nvme2n1p1 rw\n"
        )
    };
    let inside = "/home/u/tmp/monorepo-ci-user";
    write("20", &container("259:5", &format!("{inside}/wt-a/target")));
    assert!(used("wt-a"), "a dir below it is mounted at /target");
    assert!(!used("wt"), "wt-a only starts with the same text");
    assert!(!used("wt-a-2"));
    write("20", &container("259:5", &format!("{inside}/wt-a")));
    assert!(used("wt-a"), "the dir itself is mounted");
    write("20", &container("259:8", &format!("{inside}/wt-a")));
    assert!(!used("wt-a"), "the same path on another filesystem");
    write("20", &container("259:5", &format!("{inside}/wt\\040b")));
    assert!(used("wt b"), "a mountinfo path is octal-escaped");
    // No own mountinfo, or something mounted inside the dir: kept.
    write("self", &format!("{host}92 90 0:50 / {}/wt-c/m rw - tmpfs t rw\n", builds.display()));
    assert!(used("wt-c"), "a delete would go through the mount");
    std::fs::remove_file(proc.join("self/mountinfo")).unwrap();
    assert!(used("wt-d"), "the dir cannot be placed");
}

#[test]
fn a_path_that_cannot_be_removed_is_named_and_the_rest_and_the_next_dir_go() {
    let root = scratch("partial");
    let ledger = root.join(LEDGER_FILE);
    let first = make_dir(&root, "first");
    let bad = first.join("melt/images/blob");
    std::fs::create_dir_all(first.join("melt/images")).unwrap();
    std::fs::create_dir_all(first.join("melt/other")).unwrap();
    std::fs::write(&bad, b"12345").unwrap();
    std::fs::write(first.join("melt/images/removable"), b"123").unwrap();
    let second = make_dir(&root, "second");
    register(&ledger, &root, rec("merged-f", &first)).unwrap();
    register(&ledger, &root, rec("abandoned-f", &second)).unwrap();
    // Like `remove_dir_all` on a root-owned file: it fails for the path and
    // for every tree that holds it.
    let remove: Remover = &|p| {
        if bad.starts_with(p) {
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
        remove_path(p)
    };
    let probe = Probe {
        state: &state,
        worktree_gone: &|_, _| false,
        in_use: &|_| false,
        keep_first: &|_, _| Ok(0),
        remove,
    };
    let lines = super::release(&ledger, &root, Select::All, &[], &probe, false).unwrap();
    let Outcome::Partial(left) = &lines[0].outcome else {
        panic!("{:?}", lines[0]);
    };
    assert_eq!(left.iter().map(|(p, _)| p).collect::<Vec<_>>(), vec![&bad]);
    assert_eq!(lines[0].bytes, 4, "the artifact and the removable blob");
    assert!(bad.exists());
    for gone in ["debug", "melt/other", "melt/images/removable"] {
        assert!(!first.join(gone).exists(), "{gone} must go");
    }
    assert_eq!((&lines[1].dir, &lines[1].outcome), (&second, &Outcome::Freed));
    assert!(!second.exists());
    assert_eq!(read_ledger(&ledger).unwrap(), vec![rec("merged-f", &first)]);
    // Once the path can go, the next pass frees the dir.
    let lines = release(&ledger, &root, None, &[], &state, &|_| false, false).unwrap();
    assert_eq!(lines[0].outcome, Outcome::Freed);
    assert!(!first.exists());
}

/// A foreign tree of many files is named once, at its top.
#[test]
fn a_tree_of_which_nothing_can_go_is_named_once() {
    let root = scratch("partial-tree");
    let foreign = root.join("d/foreign");
    std::fs::create_dir_all(&foreign).unwrap();
    for f in ["a", "b", "c"] {
        std::fs::write(foreign.join(f), b"x").unwrap();
    }
    let left = remove_what_can_go(&root.join("d"), &|p| {
        Err(std::io::Error::other(format!("no: {}", p.display())))
    });
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].0, foreign);
}

/// A symlink in the tree is removed itself. What it names stays.
#[test]
fn a_partial_removal_never_follows_a_symlink() {
    let root = scratch("partial-link");
    let victim = make_dir(&root, "victim");
    let d = make_dir(&root, "d");
    std::os::unix::fs::symlink(&victim, d.join("link")).unwrap();
    let bad = d.join("debug/artifact");
    let left = remove_what_can_go(&d, &|p| {
        if bad.starts_with(p) {
            return Err(std::io::Error::other("no"));
        }
        remove_path(p)
    });
    assert_eq!(left.len(), 1);
    assert!(std::fs::symlink_metadata(d.join("link")).is_err());
    assert!(victim.join("debug/artifact").exists());
}

/// A ledger line with no `worktree` field is written back without one, and an
/// older forgectl reads a worktree-owned line as a feature not in the plan.
#[test]
fn a_ledger_with_no_worktree_field_reads_releases_and_rewrites_as_before() {
    let root = scratch("no-worktree-field");
    let ledger = root.join(LEDGER_FILE);
    let merged = make_dir(&root, "merged");
    let active = make_dir(&root, "active");
    let batch = make_dir(&root, "batch");
    let line = |head: &str, d: &Path| {
        format!("{{{head},\"dir\":\"{}\",\"owner\":\"ci-user:t\",\"created\":1}}\n", d.display())
    };
    let kept = line("\"feature\":\"active-f\"", &active)
        + &line("\"feature\":\"integration-b\",\"members\":[\"merged-f\",\"active-f\"]", &batch);
    let old = line("\"feature\":\"merged-f\"", &merged) + &kept;
    std::fs::write(&ledger, old).unwrap();
    assert!(read_ledger(&ledger).unwrap().iter().all(|r| r.worktree.is_none()));
    let lines = release(&ledger, &root, None, &[], &state, &|_| false, false).unwrap();
    assert_eq!(
        lines.iter().map(|l| l.outcome.clone()).collect::<Vec<_>>(),
        vec![Outcome::Freed, Outcome::KeptActive, Outcome::KeptActive]
    );
    assert!(!merged.exists());
    assert_eq!(std::fs::read_to_string(&ledger).unwrap(), kept);
}
