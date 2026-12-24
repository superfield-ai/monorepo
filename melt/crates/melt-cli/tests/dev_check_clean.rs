//! `melt dev check-clean`: the built binary against temporary bases with marked and unmarked roots, a child process
//! and a socket of a run, and a `melt-dev-*` cgroup (`docs/design/deploy.md`, "Dev run checks").
//!
//! The check searches the user's own cgroups, so these tests take one lock: a cgroup one of them makes would be a
//! leftover to another. The cgroup test needs a cgroup v2 subtree delegated to the user (`user@UID.service`) and
//! fails by name without one. The CI lane has none (`ci/not-run-in-ci.tsv`).

use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};

use melt_test::password::generate;
use melt_test::socket::SocketDir;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|held| held.into_inner())
}

/// A base directory of one test, removed when dropped.
struct Base(SocketDir);

impl Base {
    fn new() -> Base {
        // Short, so the socket a test binds under the base fits a unix address.
        Base(SocketDir::new("melt-dev-0badf00d/s.sock").unwrap())
    }

    /// A directory under the base, marked as a run's root when asked.
    fn dir(&self, name: &str, marked: bool) -> PathBuf {
        let dir = self.0.join(name);
        fs::create_dir_all(&dir).unwrap();
        if marked {
            fs::write(dir.join(".melt-dev-run"), "{}").unwrap();
        }
        dir
    }

    /// The exit code and the lines of `melt dev check-clean --base <base>`.
    fn check(&self) -> (Option<i32>, String) {
        check(&self.0)
    }
}

fn check(base: &Path) -> (Option<i32>, String) {
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .args(["dev", "check-clean", "--base"])
        .arg(base)
        .output()
        .unwrap();
    assert_eq!(out.stdout, b"", "the check prints to stderr");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A process whose argv names a file of `root`, ended when dropped.
struct Held(Child);

impl Held {
    fn naming(root: &Path) -> Held {
        Held(
            Command::new("sh")
                .args(["-c", "while :; do sleep 1; done", "holder"])
                .arg(root.join("dev.yaml"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn leftover_root(root: &Path) -> String {
    format!(
        "melt dev check-clean: leftover runtime root {}",
        root.display()
    )
}

fn names_root(process: &Held, root: &Path) -> String {
    format!(
        "melt dev check-clean: process {} names the run root {}",
        process.0.id(),
        root.display()
    )
}

fn says(output: &str, line: &str) -> bool {
    output.lines().any(|l| l == line)
}

#[test]
fn a_marked_root_and_a_process_that_names_it_are_leftovers_until_both_are_gone() {
    let _alone = alone();
    let base = Base::new();
    let unmarked = base.dir("melt-dev-unmarked", false);
    let ignored = Held::naming(&unmarked);
    let (code, output) = base.check();
    assert_eq!(code, Some(0), "{output}");

    // Marked by the file, whatever its name.
    let root = base.dir("run-1", true);
    let process = Held::naming(&root);
    let (code, output) = base.check();
    assert_eq!(code, Some(1), "{output}");
    assert!(says(&output, &leftover_root(&root)), "{output}");
    assert!(says(&output, &names_root(&process, &root)), "{output}");
    assert!(!output.contains("melt-dev-unmarked"), "{output}");
    assert!(
        !output.contains(&format!("process {} ", ignored.0.id())),
        "{output}"
    );

    // The root alone is a leftover.
    drop(process);
    let (code, output) = base.check();
    assert_eq!(code, Some(1), "{output}");
    assert!(says(&output, &leftover_root(&root)), "{output}");
    assert!(!output.contains(" names the run root "), "{output}");

    fs::remove_dir_all(&root).unwrap();
    let (code, output) = base.check();
    assert_eq!(code, Some(0), "{output}");
    assert!(
        says(
            &output,
            &format!(
                "melt dev check-clean: no runtime root, process, cgroup or socket of a run is left under {}",
                base.0.display()
            )
        ),
        "{output}"
    );
}

#[test]
fn a_process_and_a_socket_of_a_removed_melt_dev_root_are_still_found() {
    let _alone = alone();
    let base = Base::new();
    let root = base.dir("melt-dev-0badf00d", true);
    let process = Held::naming(&root);
    let socket = root.join("s.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let (code, output) = base.check();
    assert_eq!(code, Some(1), "{output}");
    assert!(says(&output, &leftover_root(&root)), "{output}");
    assert!(says(&output, &socket_at(&socket)), "{output}");

    // The root is gone and the process and the bound socket stay.
    fs::remove_dir_all(&root).unwrap();
    let (code, output) = base.check();
    assert_eq!(code, Some(1), "{output}");
    assert!(!output.contains("leftover runtime root"), "{output}");
    assert!(says(&output, &names_root(&process, &root)), "{output}");
    assert!(says(&output, &socket_lost(&socket)), "{output}");

    drop((process, listener));
    let (code, output) = base.check();
    assert_eq!(code, Some(0), "{output}");
}

/// The line for a socket whose file is at `path`.
fn socket_at(path: &Path) -> String {
    format!("melt dev check-clean: leftover socket {}", path.display())
}

/// The line for a socket bound at `path` whose file is not there and was not found.
fn socket_lost(path: &Path) -> String {
    format!("{} (its file was moved or removed)", socket_at(path))
}

/// Bind as CCSD does (`bind_private_group` in `ccsd/crates/peercred/src/lib.rs`): in a private directory beside
/// `path`, then renamed to it. The kernel's table keeps the first name, which is returned.
fn bind_private(path: &Path, n: u32) -> (UnixListener, PathBuf) {
    let private = path.parent().unwrap().join(format!(".b1.{n}"));
    fs::create_dir(&private).unwrap();
    let bound = private.join("s");
    let listener = UnixListener::bind(&bound).unwrap();
    fs::rename(&bound, path).unwrap();
    fs::remove_dir(&private).unwrap();
    (listener, bound)
}

#[test]
fn a_socket_renamed_after_its_bind_is_named_by_the_path_it_has_now() {
    let _alone = alone();
    let base = Base::new();
    let root = base.dir("melt-dev-0badf00d", true);
    fs::create_dir(root.join("d")).unwrap();
    let (core, inner) = (root.join("c.sock"), root.join("d/i.sock"));
    let (_core, core_bound) = bind_private(&core, 0);
    let (_inner, inner_bound) = bind_private(&inner, 1);
    let (code, output) = base.check();
    assert_eq!(code, Some(1), "{output}");
    for path in [&core, &inner] {
        assert!(says(&output, &socket_at(path)), "{output}");
    }
    assert!(!output.contains("/.b1."), "{output}");

    // Only the first one's file goes. Its socket is still bound and still reported, by the name the kernel has.
    fs::remove_file(&core).unwrap();
    let (code, output) = base.check();
    assert_eq!(code, Some(1), "{output}");
    assert!(says(&output, &socket_lost(&core_bound)), "{output}");
    assert!(says(&output, &socket_at(&inner)), "{output}");

    fs::remove_dir_all(&root).unwrap();
    let (code, output) = base.check();
    assert_eq!(code, Some(1), "{output}");
    assert!(says(&output, &socket_lost(&core_bound)), "{output}");
    assert!(says(&output, &socket_lost(&inner_bound)), "{output}");
}

#[test]
fn two_sockets_bound_at_one_path_are_both_reported() {
    let _alone = alone();
    let base = Base::new();
    let path = base.dir("melt-dev-0badf00d", true).join("s.sock");
    let _first = UnixListener::bind(&path).unwrap();
    fs::remove_file(&path).unwrap();
    let _second = UnixListener::bind(&path).unwrap();
    let (code, output) = base.check();
    assert_eq!(code, Some(1), "{output}");
    assert!(says(&output, &socket_at(&path)), "{output}");
    assert!(says(&output, &socket_lost(&path)), "{output}");
}

/// The cgroup subtree delegated to this user. The test fails by name where there is none: it never passes and never
/// skips.
fn delegated_subtree() -> PathBuf {
    let own = fs::read_to_string("/proc/self/cgroup").unwrap();
    fastenv::run_cgroup::delegation_root(&own, Path::new("/sys/fs/cgroup"))
        .filter(|subtree| subtree.is_dir())
        .unwrap_or_else(|| {
            panic!(
                "refused: no-cgroup-delegation: dev_check_clean needs a cgroup v2 subtree delegated to this uid \
                 (user@UID.service), and /proc/self/cgroup reads {own:?}"
            )
        })
}

/// A cgroup of one test, removed when dropped.
struct Cgroup(PathBuf);

impl Cgroup {
    fn new(path: PathBuf) -> Cgroup {
        fs::create_dir(&path).unwrap_or_else(|e| {
            panic!(
                "refused: no-cgroup-delegation: dev_check_clean cannot make the cgroup {}: {e}",
                path.display()
            )
        });
        Cgroup(path)
    }
}

impl Drop for Cgroup {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

#[test]
fn a_leftover_melt_dev_cgroup_under_the_delegated_subtree_is_named() {
    let _alone = alone();
    let subtree = delegated_subtree();
    let tag = format!("{}-{}", std::process::id(), generate(6));
    let base = Base::new();
    let direct = Cgroup::new(subtree.join(format!("melt-dev-test-{tag}")));
    // One below another cgroup. The inner one is declared last, so it is removed first.
    let outer = Cgroup::new(subtree.join(format!("check-clean-test-{tag}")));
    let nested = Cgroup::new(outer.0.join(format!("melt-dev-test-nested-{tag}")));
    let line = |cgroup: &Cgroup| {
        format!(
            "melt dev check-clean: leftover cgroup {}",
            cgroup.0.display()
        )
    };
    let (code, output) = base.check();
    assert_eq!(code, Some(1), "{output}");
    assert!(says(&output, &line(&direct)), "{output}");
    assert!(says(&output, &line(&nested)), "{output}");
    assert!(
        !says(&output, &line(&outer)),
        "a cgroup with another name is no leftover:\n{output}"
    );

    drop(nested);
    drop(outer);
    drop(direct);
    let (code, output) = base.check();
    assert_eq!(code, Some(0), "{output}");
}

#[test]
fn a_base_that_is_no_directory_and_a_call_without_one_are_refused() {
    let base = Base::new();
    let (code, output) = check(&base.0.join("absent"));
    assert_eq!(code, Some(2), "{output}");
    let out = Command::new(&*std::env::var("CARGO_BIN_EXE_melt").unwrap().leak())
        .args(["dev", "check-clean"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}
