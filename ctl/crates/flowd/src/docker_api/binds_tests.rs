//! The bind swap guards (`ci-docker-test-lane` order (e)). Scratch lives
//! under `target/test-scratch`; the ancestry check stops at each test's own
//! base directory, because this host's scratch ancestors are `0775`
//! (recorded in the doc), while production checks up to `/`.

use super::binds::{
    acl_names_uid, check_ancestry, check_ancestry_until, reconcile, rewrite_bind_sources, Binder,
    Reconciled,
};
use super::CHILD_UID;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Fixture {
    base: PathBuf,
    run: PathBuf,
    tmp: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn me() -> u32 {
    // SAFETY: geteuid cannot fail.
    unsafe { libc::geteuid() }
}

fn fixture(name: &str) -> Fixture {
    let base = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../target/test-scratch")
        .join(format!("binds-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join("run")).unwrap();
    std::fs::create_dir_all(base.join("tmp")).unwrap();
    let base = base.canonicalize().unwrap();
    for p in [&base, &base.join("run")] {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    Fixture {
        run: base.join("run"),
        tmp: base.join("tmp"),
        base,
    }
}

fn binder(f: &Fixture) -> Binder {
    Binder::open_until(&f.run, &f.tmp, me(), &f.base).expect("binder")
}

fn dir_with_marker(p: &Path, text: &str) {
    std::fs::create_dir_all(p).unwrap();
    std::fs::write(p.join("marker"), text).unwrap();
}

fn ledger(f: &Fixture) -> Vec<Value> {
    std::fs::read_to_string(f.run.join("binds.ledger"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn events(f: &Fixture) -> Vec<String> {
    ledger(f)
        .iter()
        .map(|v| v["event"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn a_bind_moves_into_a_leaf_and_returns() {
    let f = fixture("move");
    let src = f.tmp.join("wt");
    dir_with_marker(&src, "opened");
    let mut b = binder(&f);
    let leaf = b.bind(&src).unwrap();
    assert!(leaf.starts_with(f.run.join("binds")));
    assert_eq!(
        std::fs::read_to_string(leaf.join("marker")).unwrap(),
        "opened"
    );
    assert!(!src.exists(), "the source left its old path");
    assert!(
        acl_names_uid(&leaf, CHILD_UID),
        "the leaf names the child uid"
    );
    assert!(acl_names_uid(&leaf.join("marker"), CHILD_UID));
    b.release(&src).unwrap();
    assert_eq!(
        std::fs::read_to_string(src.join("marker")).unwrap(),
        "opened"
    );
    assert!(
        !leaf.parent().unwrap().exists(),
        "binds/<m> is removed once empty"
    );
    assert_eq!(events(&f), ["move-in", "moved-in", "move-back", "returned"]);
}

#[test]
fn the_ledger_is_written_before_the_move() {
    let f = fixture("ledger");
    let src = f.tmp.join("wt");
    dir_with_marker(&src, "opened");
    let mut b = binder(&f);
    let ledger_path = f.run.join("binds.ledger");
    let src2 = src.clone();
    b.before_move = Some(Box::new(move |_| {
        let text = std::fs::read_to_string(&ledger_path).unwrap();
        let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(last["event"], "move-in");
        assert_eq!(last["from"], json!(src2));
        assert!(last["ino"].as_u64().is_some());
        assert!(src2.exists(), "nothing has moved yet");
    }));
    b.bind(&src).unwrap();
}

#[test]
fn a_swap_between_check_and_move_is_refused_and_put_back() {
    let f = fixture("swap");
    let src = f.tmp.join("wt");
    dir_with_marker(&src, "opened");
    let mut b = binder(&f);
    let tmp = f.tmp.clone();
    b.before_move = Some(Box::new(move |_| {
        std::fs::rename(tmp.join("wt"), tmp.join("wt.real")).unwrap();
        dir_with_marker(&tmp.join("wt"), "decoy");
    }));
    let err = b.bind(&src).unwrap_err();
    assert_eq!(err.rule, "bind-swapped", "{err}");
    assert_eq!(
        std::fs::read_to_string(src.join("marker")).unwrap(),
        "decoy"
    );
    assert_eq!(
        std::fs::read_to_string(f.tmp.join("wt.real/marker")).unwrap(),
        "opened"
    );
    assert!(events(&f).contains(&"returned".to_string()));
}

#[test]
fn a_parent_swapped_for_a_symlink_after_the_check_does_not_redirect() {
    let f = fixture("parent");
    let src = f.tmp.join("a/b");
    dir_with_marker(&src, "opened");
    dir_with_marker(&f.tmp.join("other/b"), "planted");
    let mut b = binder(&f);
    let tmp = f.tmp.clone();
    b.before_move = Some(Box::new(move |_| {
        std::fs::rename(tmp.join("a"), tmp.join("a.real")).unwrap();
        symlink(tmp.join("other"), tmp.join("a")).unwrap();
    }));
    let leaf = b.bind(&src).unwrap();
    assert_eq!(
        std::fs::read_to_string(leaf.join("marker")).unwrap(),
        "opened"
    );
    assert_eq!(
        std::fs::read_to_string(f.tmp.join("other/b/marker")).unwrap(),
        "planted"
    );
    b.release(&src).unwrap();
    assert_eq!(
        std::fs::read_to_string(f.tmp.join("a.real/b/marker")).unwrap(),
        "opened",
        "it returns into the parent it came from, by fd"
    );
}

#[test]
fn a_symlink_in_the_source_path_is_refused() {
    let f = fixture("symlink");
    dir_with_marker(&f.tmp.join("other/b"), "planted");
    // Relative links that stay beneath the TMPDIR: RESOLVE_BENEATH alone
    // would follow them, so only RESOLVE_NO_SYMLINKS refuses them.
    symlink("other", f.tmp.join("a")).unwrap();
    let err = binder(&f).bind(&f.tmp.join("a/b")).unwrap_err();
    assert_eq!(err.rule, "bind-symlink", "{err}");
    symlink("other/b", f.tmp.join("leaf")).unwrap();
    let err = binder(&f).bind(&f.tmp.join("leaf")).unwrap_err();
    assert_eq!(err.rule, "bind-symlink", "{err}");
}

#[test]
fn a_blocked_return_overwrites_nothing_and_keeps_the_leaf() {
    let f = fixture("noreplace");
    let src = f.tmp.join("wt");
    dir_with_marker(&src, "opened");
    let mut b = binder(&f);
    let leaf = b.bind(&src).unwrap();
    // The job plants an empty directory at the old path: a plain rename
    // would replace it silently.
    std::fs::create_dir(&src).unwrap();
    let err = b.release(&src).unwrap_err();
    assert!(err.contains("something now occupies it"), "{err}");
    assert!(err.contains(&leaf.display().to_string()), "{err}");
    assert_eq!(
        std::fs::read_to_string(leaf.join("marker")).unwrap(),
        "opened"
    );
    assert!(src.is_dir() && std::fs::read_dir(&src).unwrap().next().is_none());
    assert_eq!(events(&f).last().unwrap(), "return-blocked");
}

#[test]
fn nested_sources_are_refused() {
    let f = fixture("nested");
    dir_with_marker(&f.tmp.join("x/y"), "inner");
    dir_with_marker(&f.tmp.join("p/q"), "inner");
    let mut b = binder(&f);
    b.bind(&f.tmp.join("x/y")).unwrap();
    assert_eq!(b.bind(&f.tmp.join("x")).unwrap_err().rule, "nested-bind");
    b.bind(&f.tmp.join("p")).unwrap();
    assert_eq!(b.bind(&f.tmp.join("p/q")).unwrap_err().rule, "nested-bind");
}

#[test]
fn one_source_shared_by_two_children_returns_after_the_last() {
    let f = fixture("shared");
    let src = f.tmp.join("cache");
    dir_with_marker(&src, "shared");
    let mut b = binder(&f);
    let first = b.bind(&src).unwrap();
    let second = b.bind(&src).unwrap();
    assert_eq!(first, second);
    b.release(&src).unwrap();
    assert!(
        first.exists() && !src.exists(),
        "still bound for the second"
    );
    b.release(&src).unwrap();
    assert!(src.exists() && !first.exists());
}

#[test]
fn the_ancestry_check_refuses_a_group_writable_directory() {
    let f = fixture("ancestry");
    assert!(check_ancestry_until(&f.run, &f.base, me()).is_ok());
    std::fs::set_permissions(&f.run, std::fs::Permissions::from_mode(0o775)).unwrap();
    let err = Binder::open_until(&f.run, &f.tmp, me(), &f.base)
        .err()
        .expect("refused");
    assert!(err.contains("refuses to start"), "{err}");
    assert!(err.contains(&f.run.display().to_string()), "{err}");
    std::fs::set_permissions(&f.run, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&f.base, std::fs::Permissions::from_mode(0o757)).unwrap();
    let err = check_ancestry_until(&f.run, &f.base, me()).unwrap_err();
    assert!(err.contains(&f.base.display().to_string()), "{err}");
    std::fs::set_permissions(&f.base, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_source_on_another_filesystem_is_refused_never_copied() {
    let shm = Path::new("/dev/shm");
    if !shm.is_dir() {
        forge_test_skip::skipping!("no /dev/shm on this host");
        return;
    }
    let f = fixture("xdev");
    let other = shm.join(format!("forge-binds-xdev-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&other);
    dir_with_marker(&other.join("wt"), "opened");
    let mut b = Binder::open_until(&f.run, &other, me(), &f.base).unwrap();
    let err = b.bind(&other.join("wt")).unwrap_err();
    assert_eq!(err.rule, "bind-cross-device", "{err}");
    assert_eq!(
        std::fs::read_to_string(other.join("wt/marker")).unwrap(),
        "opened"
    );
    assert!(std::fs::read_dir(f.run.join("binds")).unwrap().all(|e| {
        std::fs::read_dir(e.unwrap().path())
            .unwrap()
            .next()
            .is_none()
    }));
    let _ = std::fs::remove_dir_all(&other);
}

#[test]
fn reconcile_restores_after_a_crash_and_reports_what_it_cannot() {
    let f = fixture("reconcile");
    let a = f.tmp.join("a");
    let c = f.tmp.join("c");
    dir_with_marker(&a, "a");
    dir_with_marker(&c, "c");
    let mut b = binder(&f);
    b.bind(&a).unwrap();
    let c_leaf = b.bind(&c).unwrap();
    drop(b); // flowd dies mid-run: nothing released.
    std::fs::create_dir(&c).unwrap(); // the job planted something at c.
    let out = reconcile(&f.run);
    assert!(
        out.contains(&Reconciled::Restored { from: a.clone() }),
        "{out:?}"
    );
    assert!(
        out.iter()
            .any(|r| matches!(r, Reconciled::Kept { leaf, .. } if leaf == &c_leaf)),
        "{out:?}"
    );
    assert_eq!(std::fs::read_to_string(a.join("marker")).unwrap(), "a");
    assert_eq!(
        std::fs::read_to_string(c_leaf.join("marker")).unwrap(),
        "c",
        "reconcile never deletes"
    );
}

#[test]
fn bind_sources_are_rewritten_to_their_leaves() {
    let mut body = json!({"HostConfig": {
        "Binds": ["/t/wt:/workspace:ro", "named:/v"],
        "Mounts": [{"Type": "bind", "Source": "/t/c", "Target": "/c"},
                   {"Type": "volume", "Source": "/t/c", "Target": "/v"}]
    }});
    let leaves: BTreeMap<PathBuf, PathBuf> = [
        (PathBuf::from("/t/wt"), PathBuf::from("/r/binds/0/wt")),
        (PathBuf::from("/t/c"), PathBuf::from("/r/binds/1/c")),
    ]
    .into();
    rewrite_bind_sources(&mut body, &leaves);
    assert_eq!(
        body["HostConfig"]["Binds"],
        json!(["/r/binds/0/wt:/workspace:ro", "named:/v"])
    );
    assert_eq!(body["HostConfig"]["Mounts"][0]["Source"], "/r/binds/1/c");
    assert_eq!(body["HostConfig"]["Mounts"][1]["Source"], "/t/c");
}

// ---- against the real daemon ----

fn docker_ready() -> bool {
    let ok = forge_sandbox::docker_available()
        && Command::new("docker")
            .args(["image", "inspect", "alpine:3"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
    if !ok {
        forge_test_skip::skipping!("no docker, or no alpine:3, on this host");
    }
    ok
}

struct Containers;
impl Drop for Containers {
    fn drop(&mut self) {
        let label = format!("label=forge.test.binds={}", std::process::id());
        if let Ok(out) = Command::new("docker")
            .args(["ps", "-aq", "--filter", &label])
            .output()
        {
            for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                let _ = Command::new("docker").args(["rm", "-f", "-v", id]).output();
            }
        }
    }
}

/// The whole guard against the real daemon: the job replaces its own old
/// path with a symlink between create and start, and the 65534 child still
/// gets the leaf. The child writes into the leaf and a pre-existing subdir
/// (ACLs), and the job can read and remove what the child wrote.
#[test]
fn a_65534_child_gets_the_leaf_whatever_the_job_does_to_its_old_path() {
    if !docker_ready() {
        return;
    }
    let _c = Containers;
    let f = fixture("docker");
    let src = f.tmp.join("wt");
    dir_with_marker(&src, "opened");
    std::fs::create_dir(src.join("target")).unwrap();
    dir_with_marker(&f.tmp.join("planted"), "planted");
    let mut b = binder(&f);
    let leaf = b.bind(&src).unwrap();
    let out = Command::new("docker")
        .args([
            "create",
            "--label",
            &format!("forge.test.binds={}", std::process::id()),
        ])
        .args(["--user", "65534:65534", "--network", "none"])
        .args([
            "-v",
            &format!("{}:/m", leaf.display()),
            "alpine:3",
            "sh",
            "-c",
        ])
        .arg("cat /m/marker && echo child > /m/child-file && echo deep > /m/target/child-file")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // The job's best move: its old path becomes a symlink to the planted dir.
    symlink(f.tmp.join("planted"), &src).unwrap();
    let run = Command::new("docker")
        .args(["start", "-a", &id])
        .output()
        .unwrap();
    let seen = String::from_utf8_lossy(&run.stdout);
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert_eq!(seen.trim(), "opened");
    let _ = Command::new("docker")
        .args(["rm", "-f", "-v", &id])
        .output();
    std::fs::remove_file(&src).unwrap();
    b.release(&src).unwrap();
    assert_eq!(
        std::fs::read_to_string(src.join("child-file")).unwrap(),
        "child\n"
    );
    assert_eq!(
        std::fs::read_to_string(src.join("target/child-file")).unwrap(),
        "deep\n"
    );
    std::fs::remove_file(src.join("child-file")).unwrap();
    std::fs::remove_file(src.join("target/child-file")).unwrap();
    assert!(!f.tmp.join("planted/child-file").exists());
}

/// The release path cannot stop early: with a group-writable directory
/// above the fixture's own clean base, the test-only stop passes and
/// `Binder::open` and `check_ancestry` still refuse, naming a directory
/// above the base.
#[test]
fn the_release_path_always_checks_up_to_the_root() {
    let f = fixture("to-root");
    let wrapper = f.base.join("w");
    let base = wrapper.join("base");
    std::fs::create_dir_all(base.join("run")).unwrap();
    std::fs::create_dir_all(base.join("tmp")).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o775)).unwrap();
    for p in [&base, &base.join("run")] {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(Binder::open_until(&base.join("run"), &base.join("tmp"), me(), &base).is_ok());
    let err = Binder::open(&base.join("run"), &base.join("tmp"), me())
        .err()
        .expect("the release path must walk past the base");
    assert!(err.contains("refuses to start"), "{err}");
    let named = err
        .split(" is mode ")
        .next()
        .unwrap()
        .rsplit(' ')
        .next()
        .unwrap();
    assert!(
        !Path::new(named).starts_with(&base),
        "it must name a directory above the base, got {named}"
    );
    assert!(check_ancestry(&base.join("run"), me()).is_err());
}

/// The defeat of the held-parent guard: with the parent re-opened by path
/// after the check, the same swap as
/// `a_parent_swapped_for_a_symlink_after_the_check_does_not_redirect`
/// lands the move in the planted directory. The dev/inode check then
/// catches it, so the bind is refused rather than redirected, but the
/// guard test's outcome (the bind succeeds with the opened directory) is
/// lost. That is what the held fd buys.
#[test]
fn without_the_held_parent_the_same_swap_hits_the_planted_directory() {
    let f = fixture("seam");
    let src = f.tmp.join("a/b");
    dir_with_marker(&src, "opened");
    dir_with_marker(&f.tmp.join("other/b"), "planted");
    let mut b = binder(&f);
    b.reopen_parent_by_path = true;
    let tmp = f.tmp.clone();
    b.before_move = Some(Box::new(move |_| {
        std::fs::rename(tmp.join("a"), tmp.join("a.real")).unwrap();
        symlink(tmp.join("other"), tmp.join("a")).unwrap();
    }));
    let err = b.bind(&src).unwrap_err();
    assert_eq!(err.rule, "bind-swapped", "{err}");
    // The planted directory was the one moved, then put back.
    assert_eq!(
        std::fs::read_to_string(f.tmp.join("other/b/marker")).unwrap(),
        "planted"
    );
    assert!(
        events(&f).contains(&"returned".to_string()),
        "{:?}",
        events(&f)
    );
}

/// flowd makes a missing binds_root at 0755 and accepts it when the
/// ancestry is clean; it refuses by name when an ancestor is group-writable,
/// and when the path is relative.
#[test]
fn the_binds_root_is_made_at_startup_and_refused_on_dirty_ancestry() {
    use super::binds::prepare_binds_root_for_test;
    let f = fixture("binds-root");
    let root = f.base.join("forge-binds");
    assert!(!root.exists());
    prepare_binds_root_for_test(&root, &f.base).expect("clean ancestry");
    let mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755);
    // Present already: accepted again, unchanged.
    prepare_binds_root_for_test(&root, &f.base).unwrap();
    std::fs::set_permissions(&f.base, std::fs::Permissions::from_mode(0o775)).unwrap();
    let err = prepare_binds_root_for_test(&f.base.join("other-binds"), &f.base).unwrap_err();
    assert!(
        err.contains("flowd refuses to start") && err.contains("binds_root"),
        "{err}"
    );
    assert!(err.contains(&f.base.display().to_string()), "{err}");
    std::fs::set_permissions(&f.base, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = prepare_binds_root_for_test(Path::new("relative/binds"), &f.base).unwrap_err();
    assert!(err.contains("not an absolute path"), "{err}");
}
