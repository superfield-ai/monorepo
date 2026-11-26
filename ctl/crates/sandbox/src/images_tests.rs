//! `ctl-docker-image-retention`: only the current sandbox tag survives a prune.
//! `ctl-sandbox-build-prunes-live-run-tags`: and so does every tag a live run
//! holds, in this process or another, until the holder releases it or dies.

use crate::images::{
    current_tag, prune_with, superseded, tag_for_bytes, ImageHolds, ImagePrune, Retention,
    HELD_REASON,
};
use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

#[test]
fn every_sandbox_tag_but_the_current_one_is_superseded() {
    let listed = s(&[
        "forge-sandbox/aaaa:latest",
        "forge-sandbox/bbbb:latest",
        "forge-sandbox-gate:latest",
        "ubuntu:24.04",
    ]);
    let keep = s(&["forge-sandbox/bbbb"]);
    assert_eq!(
        superseded(&listed, &keep),
        s(&["forge-sandbox/aaaa:latest"])
    );
}

#[test]
fn the_tag_a_dockerfile_resolves_to_follows_its_bytes() {
    let dir = std::env::temp_dir().join(format!("img-ret-tag-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Dockerfile"), b"FROM scratch\n").unwrap();
    let base = dir.display().to_string();
    let tag = current_tag("dockerfile:Dockerfile", Some(&base)).unwrap();
    assert_eq!(tag, tag_for_bytes(b"FROM scratch\n"));
    assert_eq!(current_tag("ubuntu:24.04", None), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_image_docker_refuses_to_remove_is_kept_not_an_error() {
    let listed = s(&["forge-sandbox/old1:latest", "forge-sandbox/busy:latest"]);
    let report = prune_with(&[], false, &|| listed.clone(), &|img| {
        if img.contains("busy") {
            Err("image is being used by running container".into())
        } else {
            Ok(())
        }
    });
    assert_eq!(report.removed, s(&["forge-sandbox/old1:latest"]));
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].0, "forge-sandbox/busy:latest");
}

#[test]
fn a_dry_run_removes_nothing() {
    let calls = RefCell::new(0);
    let report = prune_with(
        &s(&["forge-sandbox/cur"]),
        true,
        &|| s(&["forge-sandbox/old:latest", "forge-sandbox/cur:latest"]),
        &|_| {
            *calls.borrow_mut() += 1;
            Ok(())
        },
    );
    assert_eq!(*calls.borrow(), 0);
    assert_eq!(
        report,
        ImagePrune {
            removed: s(&["forge-sandbox/old:latest"]),
            kept: vec![]
        }
    );
}

fn build(tag: &str, dockerfile: &str, dir: &std::path::Path) -> bool {
    let path = dir.join(format!("Dockerfile.{}", tag.replace('/', "_")));
    std::fs::write(&path, dockerfile).unwrap();
    Command::new("docker")
        .args(["build", "-q", "-f"])
        .arg(&path)
        .args(["-t", tag])
        .arg(dir)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Two real builds from two Dockerfile versions, then the real prune. The
/// tags sit under a repository prefix unique to this run and the listing is
/// narrowed to them, so no image of the host's own is touched and no other
/// sandbox build's prune touches them. Needs a docker that can build, which
/// the CI lane's proxy may refuse: listed in ci/not-run-in-ci.tsv.
#[test]
fn after_two_dockerfile_versions_only_the_current_tag_remains() {
    if !crate::docker_available() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    // Under a repository prefix of its own, never `forge-sandbox/`: every
    // sandbox build on this host (another test in this suite, another
    // worker's CI) prunes each unheld `forge-sandbox/*` tag it did not just
    // build, which removed these two between their build and the first
    // listing, and this test must never list or remove the host's images.
    let scratch = DockerScratch::new("retention");
    let dir = scratch.dir.clone();
    let id = std::process::id();
    let v1 = scratch
        .retention
        .tag_for_bytes(format!("FROM scratch\nLABEL retention=v1-{id}\n").as_bytes());
    let v2 = scratch
        .retention
        .tag_for_bytes(format!("FROM scratch\nLABEL retention=v2-{id}\n").as_bytes());
    let ok = build(
        &v1,
        &format!("FROM scratch\nLABEL retention=v1-{id}\n"),
        &dir,
    ) && build(
        &v2,
        &format!("FROM scratch\nLABEL retention=v2-{id}\n"),
        &dir,
    );
    if !ok {
        forge_test_skip::skipping!("docker cannot build here");
        return;
    }
    let mine = [format!("{v1}:latest"), format!("{v2}:latest")];
    let present = || -> Vec<String> {
        let out = Command::new("docker")
            .args(["image", "ls", "--format", "{{.Repository}}:{{.Tag}}"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| mine.iter().any(|m| m == l))
            .map(String::from)
            .collect()
    };
    assert_eq!(present().len(), 2);
    let report = scratch
        .retention
        .prune(std::slice::from_ref(&v2), false, &present, &|img| {
            let o = Command::new("docker")
                .args(["rmi", img])
                .output()
                .map_err(|e| e.to_string())?;
            if o.status.success() {
                Ok(())
            } else {
                Err(String::from_utf8_lossy(&o.stderr).into())
            }
        });
    assert_eq!(report.removed, vec![format!("{v1}:latest")]);
    assert_eq!(present(), vec![format!("{v2}:latest")]);
}

// --- Holds (`ctl-sandbox-build-prunes-live-run-tags`) ---

/// A fresh hold directory under the system temp dir, unique to `name`.
fn scratch(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("img-hold-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn retention(dir: &std::path::Path) -> Retention {
    Retention {
        prefix: "forge-sandbox/".to_string(),
        holds: ImageHolds::at(dir.join("holds")),
    }
}

/// An injected docker: `list` reads `images`, `rmi` removes from it.
fn fake_docker(
    images: &Mutex<Vec<String>>,
) -> (
    impl Fn() -> Vec<String> + '_,
    impl Fn(&str) -> Result<(), String> + '_,
) {
    let list = move || images.lock().unwrap().clone();
    let rmi = move |image: &str| {
        images.lock().unwrap().retain(|i| i != image);
        Ok(())
    };
    (list, rmi)
}

/// The unit case of the test plan: two runs hold two different tags, a build
/// for a third prunes. Neither held tag goes, and the unheld superseded one
/// does.
#[test]
fn two_held_tags_survive_a_third_builds_prune_and_an_unheld_superseded_tag_goes() {
    let dir = scratch("two");
    let r = retention(&dir);
    let run_a = r.holds.hold("forge-sandbox/aaaa").unwrap();
    let run_b = r.holds.hold("forge-sandbox/bbbb").unwrap();
    let images = Mutex::new(s(&[
        "forge-sandbox/aaaa:latest",
        "forge-sandbox/bbbb:latest",
        "forge-sandbox/old0:latest",
        "forge-sandbox/cccc:latest",
    ]));
    let (list, rmi) = fake_docker(&images);
    let report = r.prune(&s(&["forge-sandbox/cccc"]), false, &list, &rmi);
    assert_eq!(report.removed, s(&["forge-sandbox/old0:latest"]));
    assert_eq!(
        report.kept,
        vec![
            (
                "forge-sandbox/aaaa:latest".to_string(),
                HELD_REASON.to_string()
            ),
            (
                "forge-sandbox/bbbb:latest".to_string(),
                HELD_REASON.to_string()
            ),
        ]
    );
    assert_eq!(
        *images.lock().unwrap(),
        s(&[
            "forge-sandbox/aaaa:latest",
            "forge-sandbox/bbbb:latest",
            "forge-sandbox/cccc:latest",
        ])
    );
    assert_eq!(run_a.tag(), "forge-sandbox/aaaa");
    drop((run_a, run_b));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Released at run end: once the hold drops, the next prune removes the
/// superseded tag, so the disk bound of `ctl-docker-image-retention` holds.
#[test]
fn a_released_hold_no_longer_keeps_its_tag() {
    let dir = scratch("released");
    let r = retention(&dir);
    let hold = r.holds.hold("forge-sandbox/aaaa").unwrap();
    let images = Mutex::new(s(&[
        "forge-sandbox/aaaa:latest",
        "forge-sandbox/cccc:latest",
    ]));
    let (list, rmi) = fake_docker(&images);
    let keep = s(&["forge-sandbox/cccc"]);
    assert!(r.prune(&keep, false, &list, &rmi).removed.is_empty());
    drop(hold);
    let report = r.prune(&keep, false, &list, &rmi);
    assert_eq!(report.removed, s(&["forge-sandbox/aaaa:latest"]));
    assert!(report.kept.is_empty());
    assert_eq!(*images.lock().unwrap(), s(&["forge-sandbox/cccc:latest"]));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fail closed: a prune that cannot read the holds removes nothing and says
/// why for each tag.
#[test]
fn a_prune_that_cannot_read_the_holds_removes_nothing() {
    let dir = scratch("unreadable");
    // A file where the hold directory should be.
    std::fs::write(dir.join("holds"), b"not a directory").unwrap();
    let r = retention(&dir);
    let images = Mutex::new(s(&[
        "forge-sandbox/aaaa:latest",
        "forge-sandbox/cccc:latest",
    ]));
    let (list, rmi) = fake_docker(&images);
    let report = r.prune(&s(&["forge-sandbox/cccc"]), false, &list, &rmi);
    assert!(report.removed.is_empty(), "{report:?}");
    assert_eq!(report.kept.len(), 1);
    assert!(
        report.kept[0].1.contains("holds are unreadable"),
        "{report:?}"
    );
    assert_eq!(images.lock().unwrap().len(), 2);
    assert!(r.holds.hold("forge-sandbox/aaaa").is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// No gap between a prune reading the holds and removing tags: a hold asked
/// for while a prune runs waits until the prune is done, so the resolver's
/// build that follows remakes anything the prune removed.
#[test]
fn a_hold_asked_for_during_a_prune_waits_for_the_prune() {
    let dir = scratch("gate");
    let r = retention(&dir);
    let images = Mutex::new(s(&["forge-sandbox/aaaa:latest"]));
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let held_at = Mutex::new(None::<std::time::Instant>);
    let pruned_at = Mutex::new(None::<std::time::Instant>);
    std::thread::scope(|scope| {
        let (images, r, pruned_at) = (&images, &r, &pruned_at);
        scope.spawn(move || {
            let list = || images.lock().unwrap().clone();
            let rmi = |_: &str| {
                entered_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                *pruned_at.lock().unwrap() = Some(std::time::Instant::now());
                Ok(())
            };
            r.prune(&[], false, &list, &rmi);
        });
        entered_rx.recv().unwrap();
        let holder = scope.spawn(|| {
            let hold = r.holds.hold("forge-sandbox/aaaa").unwrap();
            *held_at.lock().unwrap() = Some(std::time::Instant::now());
            hold
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            held_at.lock().unwrap().is_none(),
            "a hold was granted while a prune was removing tags"
        );
        go_tx.send(()).unwrap();
        drop(holder.join().unwrap());
    });
    assert!(held_at.lock().unwrap().unwrap() >= pruned_at.lock().unwrap().unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `flowd-tenant-isolation-and-merge-lock-leak`: a gate that stays locked (a
/// prune that never ends, or a leaked descriptor) makes a waiting hold refuse
/// by name inside its bound instead of blocking forever.
#[test]
fn hold_waits_for_prune_are_bounded() {
    let dir = scratch("bounded");
    let holds = ImageHolds::at(dir.join("holds"));
    std::fs::create_dir_all(holds.dir()).unwrap();
    let gate = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(holds.dir().join(".prune.lock"))
        .unwrap();
    gate.lock().unwrap();
    let started = std::time::Instant::now();
    let err = holds
        .hold_waiting("forge-sandbox/aaaa", std::time::Duration::from_millis(200))
        .unwrap_err();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "{err}"
    );
    assert!(err.contains(".prune.lock"), "{err}");
    assert!(err.contains("not released within"), "{err}");
    drop(gate);
    holds
        .hold_waiting("forge-sandbox/aaaa", std::time::Duration::from_millis(200))
        .expect("a released gate is taken at once");
    let _ = std::fs::remove_dir_all(&dir);
}

const CHILD_DIR_ENV: &str = "FORGE_IMAGE_HOLD_TEST_CHILD_DIR";
const CHILD_READY: &str = "IMAGE-HOLD-CHILD-READY";

/// Another process holds a tag: a prune here keeps it. That process then dies
/// by SIGKILL, which runs no destructor, and the next prune removes the tag
/// and sweeps the dead hold's file. Run as the child (with
/// [`CHILD_DIR_ENV`] set), the same test takes the hold and waits on stdin.
#[test]
fn a_hold_another_process_takes_is_kept_until_that_process_dies() {
    if let Some(dir) = std::env::var_os(CHILD_DIR_ENV) {
        let _hold = ImageHolds::at(PathBuf::from(dir))
            .hold("forge-sandbox/other")
            .unwrap();
        // Straight to the descriptor: libtest's capture never sees it.
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{CHILD_READY}").unwrap();
        stdout.flush().unwrap();
        drop(stdout);
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        return;
    }
    let dir = scratch("process");
    let r = retention(&dir);
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "images_tests::a_hold_another_process_takes_is_kept_until_that_process_dies",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_DIR_ENV, r.holds.dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Read on a thread so a child that never holds fails the test in a minute
    // rather than hanging it. libtest's own "test <name> ... " may precede the
    // marker on its line.
    let out = BufReader::new(child.stdout.take().unwrap());
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in out.lines() {
            if line.map(|l| l.contains(CHILD_READY)).unwrap_or(false) {
                let _ = ready_tx.send(());
                return;
            }
        }
    });
    if ready_rx
        .recv_timeout(std::time::Duration::from_secs(60))
        .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the child process never took its hold");
    }
    let images = Mutex::new(s(&[
        "forge-sandbox/other:latest",
        "forge-sandbox/cccc:latest",
    ]));
    let (list, rmi) = fake_docker(&images);
    let keep = s(&["forge-sandbox/cccc"]);
    let report = r.prune(&keep, false, &list, &rmi);
    assert!(report.removed.is_empty(), "{report:?}");
    assert_eq!(
        report.kept,
        vec![(
            "forge-sandbox/other:latest".to_string(),
            HELD_REASON.to_string()
        )]
    );
    child.kill().unwrap();
    child.wait().unwrap();
    let report = r.prune(&keep, false, &list, &rmi);
    assert_eq!(report.removed, s(&["forge-sandbox/other:latest"]));
    let left: Vec<_> = std::fs::read_dir(r.holds.dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".hold"))
        .collect();
    assert!(
        left.is_empty(),
        "the dead holder's file was not swept: {left:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A real docker under a repository prefix unique to this run, never
/// `forge-sandbox/`, so no image of the host's own is listed or removed.
struct DockerScratch {
    dir: PathBuf,
    retention: Retention,
}

impl DockerScratch {
    fn new(name: &str) -> Self {
        let dir = scratch(name);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let retention = Retention {
            prefix: format!("ctl-hold-test-{}-{nanos}/", std::process::id()),
            holds: ImageHolds::at(dir.join("holds")),
        };
        DockerScratch { dir, retention }
    }

    /// The `dockerfile:` spec for a one-label image, its version in `label`.
    fn spec(&self, label: &str) -> String {
        let path = self.dir.join(format!("Dockerfile.{label}"));
        std::fs::write(
            &path,
            format!(
                "FROM scratch\nLABEL hold-test={label}-{}\n",
                self.retention.prefix
            ),
        )
        .unwrap();
        format!("dockerfile:{}:{}", path.display(), self.dir.display())
    }

    /// `docker create --pull never` on `tag`: what a run does at container
    /// start. The container is removed again at once.
    fn create(&self, tag: &str) -> Result<(), String> {
        let out = Command::new("docker")
            .args(["create", "--pull", "never", tag, "/nothing"])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).into_owned());
        }
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let _ = Command::new("docker").args(["rm", &id]).output();
        Ok(())
    }
}

impl Drop for DockerScratch {
    fn drop(&mut self) {
        let listed = Command::new("docker")
            .args(["image", "ls", "--format", "{{.Repository}}:{{.Tag}}"])
            .args(["--filter", &format!("reference={}*", self.retention.prefix)])
            .output();
        if let Ok(out) = listed {
            for image in String::from_utf8_lossy(&out.stdout).lines() {
                if image.starts_with(&self.retention.prefix) {
                    let _ = Command::new("docker").args(["rmi", image]).output();
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn docker_builds_here() -> bool {
    crate::docker_available()
}

/// The integration case of the test plan, over the real resolve and the real
/// docker: run A resolves T1 and pauses before its container; a build of T2
/// completes and prunes; run A then creates its container on T1. Needs a
/// docker that can build, which the CI lane's proxy refuses: listed in
/// ci/not-run-in-ci.tsv.
#[test]
fn a_run_holding_its_tag_creates_its_container_after_another_build_prunes() {
    if !docker_builds_here() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let scratch = DockerScratch::new("it-held");
    let r = &scratch.retention;
    let (t1, run_a) = crate::resolve_dockerfile(r, &scratch.spec("v1"), None, &[]).unwrap();
    let (t2, run_b) = crate::resolve_dockerfile(r, &scratch.spec("v2"), None, &[]).unwrap();
    assert_ne!(t1, t2);
    assert!(t1.starts_with(&r.prefix) && t2.starts_with(&r.prefix));
    scratch
        .create(&t1)
        .expect("run A's held tag survived run B's build");
    drop((run_a, run_b));
    // Released, T1 is superseded and the next build's prune removes it.
    let (t3, _run_c) = crate::resolve_dockerfile(r, &scratch.spec("v3"), None, &[]).unwrap();
    let gone = scratch.create(&t1).unwrap_err();
    assert!(gone.contains("No such image"), "{gone}");
    scratch.create(&t3).unwrap();
}

/// The same race with the hold out of the prune's sight (run B prunes against
/// a hold directory run A never wrote to): run A's container create fails
/// with `No such image`, the failure seen on 27 October 2026. This is what the
/// test above would see if the prune ignored holds. Listed in
/// ci/not-run-in-ci.tsv for the same reason.
#[test]
fn without_the_hold_another_build_removes_the_tag_and_create_fails() {
    if !docker_builds_here() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let scratch = DockerScratch::new("it-unheld");
    let r = &scratch.retention;
    let blind = Retention {
        prefix: r.prefix.clone(),
        holds: ImageHolds::at(scratch.dir.join("other-holds")),
    };
    let (t1, _run_a) = crate::resolve_dockerfile(r, &scratch.spec("v1"), None, &[]).unwrap();
    let (_t2, _run_b) = crate::resolve_dockerfile(&blind, &scratch.spec("v2"), None, &[]).unwrap();
    let err = scratch.create(&t1).unwrap_err();
    assert!(err.contains("No such image"), "{err}");
}

/// A one-file context directory under the scratch dir, and a Dockerfile that
/// copies that file out of the named context `web`.
fn context_spec(scratch: &DockerScratch, content: &str) -> (String, Vec<crate::BuildContext>) {
    let ctx = scratch.dir.join("web-input");
    std::fs::create_dir_all(&ctx).unwrap();
    std::fs::write(ctx.join("marker"), content).unwrap();
    let path = scratch.dir.join("Dockerfile.ctx");
    std::fs::write(&path, "FROM scratch\nCOPY --from=web marker /marker\n").unwrap();
    let grants = std::collections::BTreeMap::from([("web".to_string(), ctx.display().to_string())]);
    let contexts = crate::resolve_build_contexts(&["web".to_string()], &grants).unwrap();
    (
        format!("dockerfile:{}:{}", path.display(), scratch.dir.display()),
        contexts,
    )
}

/// The `/marker` file of `tag`'s image, read through `docker create` and
/// `docker cp`.
fn marker_of(tag: &str) -> String {
    let out = Command::new("docker")
        .args(["create", "--pull", "never", tag, "/nothing"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let cp = Command::new("docker")
        .args(["cp", &format!("{id}:/marker"), "-"])
        .output()
        .unwrap();
    let _ = Command::new("docker").args(["rm", &id]).output();
    assert!(cp.status.success(), "{cp:?}");
    // `docker cp -` writes a tar stream: the file's bytes are in it.
    String::from_utf8_lossy(&cp.stdout).into_owned()
}

/// Criterion 1: a Dockerfile copies a file from a granted named context.
/// Builds a real image, so it is listed in ci/not-run-in-ci.tsv.
#[test]
fn a_dockerfile_copies_a_file_from_a_granted_named_context() {
    if !docker_builds_here() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let scratch = DockerScratch::new("ctx-copy");
    let (spec, contexts) = context_spec(&scratch, "from-the-context");
    let (tag, _hold) =
        crate::resolve_dockerfile_with(&scratch.retention, &spec, None, &[], &contexts).unwrap();
    assert!(marker_of(&tag).contains("from-the-context"));
}

/// Criterion 3: the same Dockerfile with different context content gets a
/// different tag, and each run's image holds its own content. Defeat run:
/// with the tag over the Dockerfile bytes only, the second build reuses the
/// first tag and this fails. Builds real images, so it is listed in
/// ci/not-run-in-ci.tsv.
#[test]
fn two_builds_with_different_context_content_never_share_an_image() {
    if !docker_builds_here() {
        forge_test_skip::skipping!("no docker on this host");
        return;
    }
    let scratch = DockerScratch::new("ctx-swap");
    let (spec, contexts) = context_spec(&scratch, "first");
    let (t1, _run_a) =
        crate::resolve_dockerfile_with(&scratch.retention, &spec, None, &[], &contexts).unwrap();
    let (spec, contexts) = context_spec(&scratch, "second");
    let (t2, _run_b) =
        crate::resolve_dockerfile_with(&scratch.retention, &spec, None, &[], &contexts).unwrap();
    assert_ne!(t1, t2);
    assert!(marker_of(&t1).contains("first"));
    assert!(marker_of(&t2).contains("second"));
}
