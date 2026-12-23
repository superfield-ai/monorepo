// Tests of `build_cleanup`, included into its `#[cfg(test)] mod tests`.
// Every fixture is a real git repository under this crate's build tree
// (`target/test-scratch`), and every sweep is bound to that fixture's own
// root: none ever reads the operator's real worktrees root.
use super::*;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn classify(dir: &Path) -> MergeState {
    if !is_live_worktree(dir) {
        return MergeState::Live;
    }
    match forge_git::trunk_reach(dir) {
        forge_git::TrunkReach::MergeCommit => MergeState::Merged,
        forge_git::TrunkReach::FirstParent { branch } => MergeState::FirstParent { branch },
        forge_git::TrunkReach::NotReached => MergeState::Live,
    }
}
fn checkout_merged(dir: &Path) -> bool {
    classify(dir) == MergeState::Merged
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
fn dirty(dir: &Path) -> bool {
    forge_git::worktree_dirty(dir)
}
fn recorded_head_merged(_head: &str) -> bool {
    true
}
fn probe() -> Probe<'static> {
    Probe {
        classify: &classify,
        dirty: &dirty,
        recorded_head_merged: &recorded_head_merged,
        now: now(),
    }
}

/// A scratch directory under this crate's build tree in `$HOME`, never
/// the system temp directory.
fn scratch(name: &str) -> PathBuf {
    let d = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../target/test-scratch")
        .join(format!("build-cleanup-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

fn run(dir: &Path, args: &[&str]) {
    let st = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(st.status.success(), "git {args:?}: {st:?}");
}

fn commit(dir: &Path, file: &str) {
    std::fs::write(dir.join(file), file).unwrap();
    run(dir, &["add", file]);
    run(dir, &["commit", "-q", "-m", file]);
}

/// A build output whose files are an hour old: outside the in-use guard.
fn fill_target(wt: &Path) {
    std::fs::create_dir_all(wt.join("target/debug")).unwrap();
    let blob = wt.join("target/debug/blob");
    std::fs::write(&blob, vec![1u8; 8192]).unwrap();
    age(&blob);
}
fn age(file: &Path) {
    std::fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
}

/// A repo named `name` under `base`, with `target/` ignored, one commit on
/// `main`, and its worktree folder `<base>/worktrees/<name>`.
struct Fixture {
    repo: PathBuf,
    root: PathBuf,
    scope: Scope,
}
fn fixture(base: &Path, name: &str) -> Fixture {
    let repo = base.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    run(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    run(&repo, &["add", ".gitignore"]);
    commit(&repo, "a");
    let root = base.join("worktrees");
    std::fs::create_dir_all(root.join(name)).unwrap();
    let scope = Scope::for_repo(&root, &repo.join(".git")).unwrap();
    assert_eq!(scope.repo_dir, root.join(name));
    Fixture { repo, root, scope }
}
impl Fixture {
    fn add(&self, name: &str) -> PathBuf {
        let p = self.scope.repo_dir.join(name);
        run(
            &self.repo,
            &["worktree", "add", "-q", "-b", name, p.to_str().unwrap(), "main"],
        );
        p
    }
    /// A worktree whose branch is merged into trunk with a merge commit.
    fn merged(&self, name: &str) -> PathBuf {
        let p = self.add(name);
        commit(&p, &format!("{name}.txt"));
        run(&self.repo, &["merge", "-q", "--no-ff", "-m", "merge", name]);
        fill_target(&p);
        p
    }
}

/// The test plan: a merged branch, a removed worktree this repo recorded,
/// and a live branch; only the first two targets go, a dry run lists exactly
/// those two and deletes nothing, and the bytes freed are reported.
#[test]
fn only_merged_and_removed_worktree_targets_are_cleaned() {
    let base = scratch("plan");
    let fx = fixture(&base, "repo");
    let merged = fx.add("merged");
    commit(&merged, "m");
    let live = fx.add("live");
    commit(&live, "l");
    let fresh = fx.add("fresh");
    let removed = fx.add("removed");
    run(&fx.repo, &["merge", "-q", "--no-ff", "-m", "merge", "merged"]);
    commit(&fx.repo, "b"); // trunk moves on: `fresh` now sits behind it
    for wt in [&merged, &live, &fresh, &removed] {
        fill_target(wt);
    }
    // Removed: git forgets the worktree, its target is left on disk. Only
    // forgectl's ledger still shows this repo created it.
    std::fs::write(
        fx.scope.common_dir.join(WORKTREE_LEDGER),
        format!("{}\t{}\n", removed.display(), "merged-head"),
    )
    .unwrap();
    std::fs::remove_file(removed.join(".git")).unwrap();
    run(&fx.repo, &["worktree", "prune"]);

    assert!(checkout_merged(&merged));
    assert!(!checkout_merged(&live));
    assert!(!checkout_merged(&fresh));
    assert!(!checkout_merged(&fx.repo), "trunk is never merged");

    let (lines, ok) = sweep(&fx.scope, true, &probe());
    assert!(ok);
    // The fresh branch sits on trunk's first-parent line: kept, and listed
    // with path, branch and size; the live branch is not listed.
    let kept_lines: Vec<_> = lines.iter().filter(|l| l.contains("kept:")).collect();
    assert_eq!(kept_lines.len(), 1, "{lines:?}");
    let fresh_target = fresh.join("target").display().to_string();
    assert!(
        kept_lines[0].contains(&fresh_target)
            && kept_lines[0].contains("possibly fast-forward merged (branch fresh)"),
        "{lines:?}"
    );
    assert!(!kept_lines[0].contains(" 0 bytes"), "{lines:?}");
    let listed: Vec<_> = stale_targets(&fx.scope, &probe())
        .into_iter()
        .map(|t| t.target)
        .collect();
    assert_eq!(
        listed,
        vec![merged.join("target"), removed.join("target")],
        "{lines:?}"
    );
    assert!(merged.join("target").exists(), "a dry run deletes nothing");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("would remove 2 worktree target")),
        "{lines:?}"
    );

    let (lines, ok) = sweep(&fx.scope, false, &probe());
    assert!(ok, "{lines:?}");
    assert!(!merged.join("target").exists());
    assert!(!removed.join("target").exists());
    assert!(live.join("target/debug/blob").exists(), "live target kept");
    assert!(
        fresh.join("target/debug/blob").exists(),
        "fresh branch target kept"
    );
    assert!(merged.join("m").exists(), "only target/ goes, never source");
    let total = lines
        .iter()
        .find(|l| l.contains("worktree target dir(s)"))
        .unwrap();
    assert!(total.contains("removed 2 worktree target"), "{total}");
    assert!(
        !total.ends_with(", 0 bytes"),
        "bytes freed are reported: {total}"
    );

    // CI eviction reclaims a per-checkout partition whose checkout still
    // exists once its branch is merged; the live checkout's partition stays.
    let cache_root = base.join("cache");
    let mounts = vec![crate::cache::CacheMount {
        name: "target".into(),
        key: String::new(),
        paths: vec!["/workspace/target".into()],
        ephemeral: false,
        read_only: false,
    }];
    for wt in [&merged, &live] {
        crate::cache::prepare_mounts_in(&cache_root, "ci", &mounts, wt, "/workspace").unwrap();
    }
    let (gone, failed) =
        crate::cache_budget::reclaim_dead(&cache_root, u64::MAX / 2, 0, None, &checkout_merged);
    assert!(failed.is_empty(), "{failed:?}");
    let parts = crate::cache::checkout_partitions(&cache_root, u64::MAX / 2);
    assert_eq!(gone.len(), 1, "{gone:?}");
    assert_eq!(parts.len(), 1, "{parts:?}");
    assert!(
        crate::cache::same_checkout(&parts[0].checkout, &live),
        "{parts:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// Refusal (a): another repo's merged worktree, in its own folder, is never
/// read; a non-git folder with a `target/` in this repo's folder, and a live
/// worktree of another repo placed there, are kept as unprovable. A removed
/// worktree still in git's metadata (not yet pruned) is provably ours.
#[test]
fn refuses_targets_it_cannot_prove_this_repo_made() {
    let base = scratch("scope");
    let ours = fixture(&base, "ours");
    let theirs = fixture(&base, "theirs");
    let their_merged = theirs.merged("done");
    // A live worktree of `theirs`, sitting inside our folder, merged there.
    let planted = ours.scope.repo_dir.join("planted");
    run(
        &theirs.repo,
        &["worktree", "add", "-q", "-b", "planted", planted.to_str().unwrap(), "main"],
    );
    commit(&planted, "p");
    run(&theirs.repo, &["merge", "-q", "--no-ff", "-m", "m", "planted"]);
    fill_target(&planted);
    // A plain folder nobody recorded.
    let stray = ours.scope.repo_dir.join("stray");
    std::fs::create_dir_all(&stray).unwrap();
    fill_target(&stray);
    // Ours, removed but still in git's worktree metadata.
    let gone = ours.add("gone");
    fill_target(&gone);
    std::fs::remove_file(gone.join(".git")).unwrap();

    let (lines, ok) = sweep(&ours.scope, false, &probe());
    assert!(ok, "{lines:?}");
    assert!(their_merged.join("target/debug/blob").exists(), "{lines:?}");
    assert!(planted.join("target/debug/blob").exists(), "{lines:?}");
    assert!(stray.join("target/debug/blob").exists(), "{lines:?}");
    assert!(!gone.join("target").exists(), "{lines:?}");
    for wt in [&planted, &stray] {
        let t = wt.join("target").display().to_string();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("kept: cannot prove ownership") && l.contains(&t)),
            "{lines:?}"
        );
    }
    assert!(
        !lines.iter().any(|l| l.contains(&theirs.root.join("theirs").display().to_string())),
        "another repo's folder is never read: {lines:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// Refusal (b): a merged worktree whose `target/` holds a live cargo lock,
/// or a file written within the guard window, is kept.
#[test]
fn refuses_a_target_with_a_build_running() {
    let base = scratch("busy");
    let fx = fixture(&base, "repo");
    let locked = fx.merged("locked");
    let lock = locked.join("target/debug/.cargo-lock");
    std::fs::write(&lock, "").unwrap();
    age(&lock);
    let held = std::fs::File::open(&lock).unwrap();
    held.try_lock().unwrap(); // what cargo holds for a build
    let fresh = fx.merged("writing");
    std::fs::write(fresh.join("target/debug/new.o"), "x").unwrap();

    let (lines, ok) = sweep(&fx.scope, false, &probe());
    assert!(ok, "{lines:?}");
    assert!(locked.join("target/debug/blob").exists(), "{lines:?}");
    assert!(fresh.join("target/debug/blob").exists(), "{lines:?}");
    assert_eq!(
        lines.iter().filter(|l| l.contains("kept: build running")).count(),
        2,
        "{lines:?}"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&base);
}

/// Refusal (c): a merged worktree with an uncommitted edit, or an untracked
/// file, keeps its `target/`.
#[test]
fn refuses_a_merged_worktree_with_uncommitted_changes() {
    let base = scratch("dirty");
    let fx = fixture(&base, "repo");
    let edited = fx.merged("edited");
    std::fs::write(edited.join("edited.txt"), "changed").unwrap();
    let untracked = fx.merged("untracked");
    std::fs::write(untracked.join("new.rs"), "x").unwrap();
    let clean = fx.merged("clean");

    let (lines, ok) = sweep(&fx.scope, false, &probe());
    assert!(ok, "{lines:?}");
    assert!(edited.join("target/debug/blob").exists(), "{lines:?}");
    assert!(untracked.join("target/debug/blob").exists(), "{lines:?}");
    assert!(!clean.join("target").exists(), "{lines:?}");
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.contains("kept: uncommitted or untracked changes"))
            .count(),
        2,
        "{lines:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

// ---- build-cleanup-tmp-target-dirs ----

fn no_proc(_: &Path) -> Option<String> {
    None
}

/// A cargo target dir `name` directly under `<home>/tmp`, files an hour old.
fn tmp_target(home: &Path, name: &str) -> PathBuf {
    let d = home.join("tmp").join(name);
    std::fs::create_dir_all(d.join("debug")).unwrap();
    std::fs::write(d.join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55").unwrap();
    let blob = d.join("debug/blob");
    std::fs::write(&blob, vec![1u8; 8192]).unwrap();
    age(&blob);
    age(&d.join("CACHEDIR.TAG"));
    d
}

#[test]
fn tmp_sweep_dry_run_lists_bytes_per_dir_then_delete_removes() {
    let home = scratch("tmp-sweep");
    let a = tmp_target(&home, "cargo-target-a");
    let b = tmp_target(&home, "b-target");
    let tmp = home.join("tmp");
    let (lines, ok) = sweep_tmp_targets(&home, &tmp, true, now(), &no_proc);
    assert!(ok);
    for d in [&a, &b] {
        assert!(
            lines
                .iter()
                .any(|l| l.contains("would remove") && l.contains(&d.display().to_string()) && l.contains(" bytes")),
            "{lines:?}"
        );
        assert!(d.is_dir(), "a dry run deletes nothing");
    }
    let (lines, ok) = sweep_tmp_targets(&home, &tmp, false, now(), &no_proc);
    assert!(ok, "{lines:?}");
    assert!(!a.exists() && !b.exists());
}

#[test]
fn tmp_sweep_never_touches_protected_or_foreign_folders() {
    let home = scratch("tmp-protected");
    let tmp = home.join("tmp");
    let keep: Vec<PathBuf> = [
        "claude-1003",
        "my-keys-target",
        "rm-target-lock-1",
        "retarget-unit-noloader-9",
    ]
    .iter()
    .map(|n| tmp_target(&home, n))
    .collect();
    // A folder that is not a cargo target stays too.
    let plain = tmp.join("notes");
    std::fs::create_dir_all(&plain).unwrap();
    // A symlink to a target outside the home is never followed.
    let outside = scratch("tmp-outside");
    let foreign = tmp_target(&outside, "foreign-target");
    std::os::unix::fs::symlink(&foreign, tmp.join("link-target")).unwrap();
    // A tmp that is not directly under home is refused outright.
    let other_tmp = outside.join("tmp");
    let (lines, _) = sweep_tmp_targets(&home, &other_tmp, false, now(), &no_proc);
    assert!(lines.iter().all(|l| !l.contains("removed foreign")), "{lines:?}");

    let (lines, _) = sweep_tmp_targets(&home, &tmp, false, now(), &no_proc);
    for d in keep.iter().chain([&plain, &foreign]) {
        assert!(d.exists(), "{} was removed: {lines:?}", d.display());
    }
    assert!(foreign.join("debug/blob").is_file());
    assert!(lines.iter().all(|l| !l.contains("claude-1003")), "{lines:?}");
}

#[test]
fn tmp_sweep_names_a_path_it_cannot_remove() {
    use std::os::unix::fs::PermissionsExt;
    let home = scratch("tmp-stuck");
    let d = tmp_target(&home, "stuck-target");
    // A read-only subdirectory stops its entries from being unlinked.
    let sub = d.join("debug");
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o555)).unwrap();
    let (lines, ok) = sweep_tmp_targets(&home, &home.join("tmp"), false, now(), &no_proc);
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
    if d.exists() {
        assert!(!ok);
        assert!(
            lines.iter().any(|l| l.contains("could not remove") && l.contains(&d.display().to_string())),
            "{lines:?}"
        );
    } else {
        // Running as root: permissions do not bind, so nothing was stuck.
        assert!(ok);
    }
}

#[test]
fn tmp_sweep_keeps_a_dir_a_live_cargo_process_uses() {
    let home = scratch("tmp-live");
    let d = tmp_target(&home, "live-target");
    let live = |p: &Path| (p == d).then(|| "cargo pid 1 uses it".to_string());
    let (lines, _) = sweep_tmp_targets(&home, &home.join("tmp"), false, now(), &live);
    assert!(d.is_dir());
    assert!(lines.iter().any(|l| l.contains("kept") && l.contains("pid 1")), "{lines:?}");
}

#[test]
fn tmp_sweep_keeps_a_recently_written_dir() {
    let home = scratch("tmp-recent");
    let d = tmp_target(&home, "fresh-target");
    std::fs::write(d.join("debug/new"), "x").unwrap();
    let (_, _) = sweep_tmp_targets(&home, &home.join("tmp"), false, now(), &no_proc);
    assert!(d.is_dir());
}

/// Defeat run: a held cargo lock keeps the dir, releasing it lets it go.
#[test]
fn tmp_sweep_defeat_run_held_lock_keeps_then_release_removes() {
    let home = scratch("tmp-lock");
    let d = tmp_target(&home, "locked-target");
    let lock = d.join("debug/.cargo-lock");
    std::fs::write(&lock, "").unwrap();
    age(&lock);
    let f = std::fs::File::open(&lock).unwrap();
    f.lock().unwrap();
    let tmp = home.join("tmp");
    let (lines, _) = sweep_tmp_targets(&home, &tmp, false, now(), &no_proc);
    assert!(d.is_dir(), "a held lock must keep the dir: {lines:?}");
    assert!(lines.iter().any(|l| l.contains("is locked")), "{lines:?}");
    f.unlock().unwrap();
    drop(f);
    let (lines, ok) = sweep_tmp_targets(&home, &tmp, false, now(), &no_proc);
    assert!(ok, "{lines:?}");
    assert!(!d.exists(), "released lock lets the sweep remove it");
}

#[test]
fn protected_names() {
    for n in ["claude-1", "x-KEY-y", "rm-target-lock-a", "retarget-unit-noloader-b", "superfield-worktrees"] {
        assert!(tmp_name_is_protected(n), "{n}");
    }
    assert!(!tmp_name_is_protected("cargo-target-1"));
}
