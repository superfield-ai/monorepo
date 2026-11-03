//! Evidence for `native_agent_volumes.rs`, against an in-memory provider double. Advisory: no real provider.
use crate::native_agent_volumes::*;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Default)]
struct Fake {
    vols: RefCell<BTreeMap<String, (u64, Vec<String>)>>,
}
impl VolumeProvider for Fake {
    fn create_volume(&self, name: &str, quota: u64) -> Result<(), VolumeRefusal> {
        self.vols.borrow_mut().insert(name.into(), (quota, vec![]));
        Ok(())
    }
    fn import_tree(&self, name: &str, t: &TreeManifest) -> Result<(), VolumeRefusal> {
        let mut v = self.vols.borrow_mut();
        let e = v.get_mut(name).expect("volume exists before import");
        assert!(t.total_bytes <= e.0, "import over the volume quota");
        e.1 = t
            .entries
            .iter()
            .map(|x| x.rel.display().to_string())
            .collect();
        Ok(())
    }
    fn remove_volume(&self, name: &str) -> Result<(), VolumeRefusal> {
        self.vols.borrow_mut().remove(name);
        Ok(())
    }
    fn list_volumes(&self, prefix: &str) -> Result<Vec<String>, VolumeRefusal> {
        Ok(self
            .vols
            .borrow()
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }
}
impl Fake {
    fn left(&self) -> Vec<String> {
        self.vols.borrow().keys().cloned().collect()
    }
}

struct Tree {
    root: PathBuf,
}
impl Tree {
    fn new(tag: &str) -> Tree {
        let root =
            std::env::temp_dir().join(format!("ctl-agent-volumes-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("wt")).unwrap();
        fs::write(root.join("wt/a.txt"), b"hello").unwrap();
        Tree { root }
    }
    fn wt(&self) -> PathBuf {
        self.root.join("wt")
    }
}
impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn req<'a>(t: &'a Tree, wt: &'a Path, max: u64) -> TurnVolumeRequest<'a> {
    TurnVolumeRequest {
        turn_id: "t1",
        worktrees_root: &t.root,
        worktree: wt,
        max_bytes: max,
    }
}
fn refusal_name<T>(r: Result<T, VolumeRefusal>) -> &'static str {
    match r {
        Ok(_) => "accepted",
        Err(e) => e.name,
    }
}

#[test]
fn both_volumes_are_created_bounded_used_and_removed() {
    let t = Tree::new("ok");
    let p = Fake::default();
    let v = prepare_turn_volumes(&p, &req(&t, &t.wt(), 1024)).unwrap();
    assert_eq!(p.left(), vec!["ctl-agent-t1-home", "ctl-agent-t1-wt"]);
    assert_eq!(p.vols.borrow()["ctl-agent-t1-wt"].0, 1024);
    assert_eq!(p.vols.borrow()["ctl-agent-t1-wt"].1, vec!["a.txt"]);
    // The login home starts empty: nothing from the host is imported into it.
    assert!(p.vols.borrow()["ctl-agent-t1-home"].1.is_empty());
    assert_eq!(
        (v.worktree_mount, v.login_mount),
        ("/workspace", crate::LOGIN_HOME)
    );
    v.finish(TurnEnd::Completed).unwrap();
    assert!(p.left().is_empty());
}

#[test]
fn a_cancelled_turn_leaves_nothing_behind() {
    let t = Tree::new("cancel");
    let p = Fake::default();
    let v = prepare_turn_volumes(&p, &req(&t, &t.wt(), 1024)).unwrap();
    v.finish(TurnEnd::Cancelled).unwrap();
    assert!(p.left().is_empty(), "leaked: {:?}", p.left());
}

#[test]
fn a_panic_mid_turn_removes_both_volumes() {
    let t = Tree::new("panic");
    let p = Fake::default();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _v = prepare_turn_volumes(&p, &req(&t, &t.wt(), 1024)).unwrap();
        panic!("turn killed mid-run");
    }));
    assert!(r.is_err());
    assert!(p.left().is_empty(), "leaked: {:?}", p.left());
}

#[test]
fn a_restart_reaps_the_volumes_of_a_dead_turn() {
    let t = Tree::new("restart");
    let p = Fake::default();
    let v = prepare_turn_volumes(&p, &req(&t, &t.wt(), 1024)).unwrap();
    std::mem::forget(v); // the process died: no finish, no drop
    p.create_volume("someone-elses", 1).unwrap();
    assert_eq!(p.left().len(), 3);
    let gone = reap_leftover_turn_volumes(&p).unwrap();
    assert_eq!(gone, vec!["ctl-agent-t1-home", "ctl-agent-t1-wt"]);
    assert_eq!(p.left(), vec!["someone-elses"]);
}

#[test]
fn a_failed_import_removes_the_volume_it_created() {
    struct Bad(Fake);
    impl VolumeProvider for Bad {
        fn create_volume(&self, n: &str, q: u64) -> Result<(), VolumeRefusal> {
            self.0.create_volume(n, q)
        }
        fn import_tree(&self, _: &str, _: &TreeManifest) -> Result<(), VolumeRefusal> {
            Err(VolumeRefusal {
                name: "provider-error",
                detail: "disk".into(),
            })
        }
        fn remove_volume(&self, n: &str) -> Result<(), VolumeRefusal> {
            self.0.remove_volume(n)
        }
        fn list_volumes(&self, p: &str) -> Result<Vec<String>, VolumeRefusal> {
            self.0.list_volumes(p)
        }
    }
    let t = Tree::new("badimport");
    let p = Bad(Fake::default());
    assert_eq!(
        refusal_name(prepare_turn_volumes(&p, &req(&t, &t.wt(), 1024))),
        "provider-error"
    );
    assert!(p.0.left().is_empty());
}

#[test]
fn a_removal_failure_is_an_error_not_a_clean_end() {
    struct Stuck;
    impl VolumeProvider for Stuck {
        fn create_volume(&self, _: &str, _: u64) -> Result<(), VolumeRefusal> {
            Ok(())
        }
        fn import_tree(&self, _: &str, _: &TreeManifest) -> Result<(), VolumeRefusal> {
            Ok(())
        }
        fn remove_volume(&self, _: &str) -> Result<(), VolumeRefusal> {
            Err(VolumeRefusal {
                name: "provider-error",
                detail: "busy".into(),
            })
        }
        fn list_volumes(&self, _: &str) -> Result<Vec<String>, VolumeRefusal> {
            Ok(vec![])
        }
    }
    let t = Tree::new("stuck");
    let v = prepare_turn_volumes(&Stuck, &req(&t, &t.wt(), 1024)).unwrap();
    assert_eq!(
        v.finish(TurnEnd::Completed).unwrap_err().name,
        "volume-removal-failed"
    );
}

#[test]
fn a_copy_over_the_bound_is_refused_before_any_volume() {
    let t = Tree::new("big");
    let p = Fake::default();
    assert_eq!(
        refusal_name(prepare_turn_volumes(&p, &req(&t, &t.wt(), 4))),
        "worktree-too-large"
    );
    assert!(p.left().is_empty());
}

#[test]
fn a_hostile_cross_worktree_path_is_refused_by_name() {
    let t = Tree::new("cross");
    let p = Fake::default();
    let outside = t.root.parent().unwrap().to_path_buf();
    for hostile in [outside, t.root.clone(), t.wt().join("..").join("..")] {
        let name = refusal_name(prepare_turn_volumes(&p, &req(&t, &hostile, 1024)));
        assert_eq!(name, "cross-worktree-path", "{}", hostile.display());
    }
    assert!(p.left().is_empty());
}

#[test]
fn a_symlink_into_another_worktree_is_refused_by_name() {
    let t = Tree::new("link");
    fs::create_dir_all(t.root.join("other")).unwrap();
    fs::write(t.root.join("other/x"), b"x").unwrap();
    std::os::unix::fs::symlink(t.root.join("other"), t.wt().join("sneak")).unwrap();
    let p = Fake::default();
    assert_eq!(
        refusal_name(prepare_turn_volumes(&p, &req(&t, &t.wt(), 1024))),
        "symlink-escapes-worktree"
    );
    assert!(p.left().is_empty());
}

#[test]
fn a_secret_path_is_refused_by_name() {
    for secret in [".env", ".ssh", "id_rsa", "deploy.pem", ".git-credentials"] {
        let t = Tree::new("secret");
        let target = t.wt().join(secret);
        if secret == ".ssh" {
            fs::create_dir_all(&target).unwrap()
        } else {
            fs::write(&target, b"s").unwrap()
        }
        let p = Fake::default();
        assert_eq!(
            refusal_name(prepare_turn_volumes(&p, &req(&t, &t.wt(), 1024))),
            "secret-path",
            "{secret}"
        );
        assert!(p.left().is_empty());
    }
    // The worktree path itself under a secret directory.
    let t = Tree::new("secretroot");
    let inner = t.root.join(".ssh").join("wt");
    fs::create_dir_all(&inner).unwrap();
    let p = Fake::default();
    assert_eq!(
        refusal_name(prepare_turn_volumes(&p, &req(&t, &inner, 1024))),
        "secret-path"
    );
}

#[test]
fn the_git_pointer_into_the_main_checkout_is_not_copied() {
    let t = Tree::new("git");
    fs::write(t.wt().join(".git"), b"gitdir: /main/.git/worktrees/x").unwrap();
    let p = Fake::default();
    let v = prepare_turn_volumes(&p, &req(&t, &t.wt(), 1024)).unwrap();
    assert_eq!(p.vols.borrow()["ctl-agent-t1-wt"].1, vec!["a.txt"]);
    v.finish(TurnEnd::Completed).unwrap();
}

#[test]
fn a_bad_turn_id_is_refused() {
    let t = Tree::new("id");
    let p = Fake::default();
    let wt = t.wt();
    let mut r = req(&t, &wt, 1024);
    r.turn_id = "../x";
    assert_eq!(
        refusal_name(prepare_turn_volumes(&p, &r)),
        "turn-id-invalid"
    );
}

/// Defeat run: with the removal left out on the cancel path, the leak test must fail.
#[test]
fn defeat_run_leaving_out_removal_on_cancel_is_caught() {
    DEFEAT.with(|d| d.set(Defeat::SkipRemoveOnCancel));
    let t = Tree::new("defeat");
    let p = Fake::default();
    let v = prepare_turn_volumes(&p, &req(&t, &t.wt(), 1024)).unwrap();
    v.finish(TurnEnd::Cancelled).unwrap();
    let leaked = p.left();
    DEFEAT.with(|d| d.set(Defeat::None));
    assert!(
        !leaked.is_empty(),
        "the leak check did not see the defeat: cancel path removed nothing wrongly"
    );
    // The honest test (`a_cancelled_turn_leaves_nothing_behind`) asserts `left().is_empty()`, which this fails.
    assert_eq!(leaked, vec!["ctl-agent-t1-home", "ctl-agent-t1-wt"]);
}
