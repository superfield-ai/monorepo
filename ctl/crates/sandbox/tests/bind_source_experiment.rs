//! Phase 2a experiment for `ci-docker-test-lane` (docs/technical/ci-docker-proxy.md,
//! "Bind source experiments"). No proxy code exists. These tests ask the
//! host's real dockerd two questions:
//!
//! A. Given a directory opened with `openat2(RESOLVE_BENEATH |
//!    RESOLVE_NO_SYMLINKS)` and passed as `/proc/<pid>/fd/<n>`, does the
//!    container see the opened inode even when the text path is swapped for a
//!    symlink? A dockerd that `EvalSymlinks` or `readlink`s the source and
//!    re-walks the text would be redirected to the planted marker.
//! B. With bind sources under a parent the job uid cannot write, can the job
//!    replace a path component, and where does a symlink inside the leaf
//!    resolve?
//!
//! Docker-gated: each test prints why and returns on a host without docker.
//! Scratch lives under `target/test-scratch`. Every container carries the
//! label `forge.test.bind-exp=<pid>` and is removed by that label only.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const IMAGE: &str = "alpine:3";
const OPENED: &str = "opened";
const PLANTED: &str = "planted";

fn docker_ready() -> bool {
    let ok = Command::new("docker")
        .args(["image", "inspect", IMAGE])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        forge_test_skip::skipping!("no docker, or no {IMAGE} image, on this host");
    }
    ok
}

/// Per test, not per process: the tests run in parallel, and one's
/// cleanup must never remove another's containers. libtest names each
/// test's thread after the test.
fn label() -> String {
    let test = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .replace(':', "_");
    format!("forge.test.bind-exp={}-{test}", std::process::id())
}

/// Removes every container this test process created, by its own label.
struct Cleanup;
impl Drop for Cleanup {
    fn drop(&mut self) {
        let out = Command::new("docker")
            .args(["ps", "-aq", "--filter", &format!("label={}", label())])
            .output();
        if let Ok(out) = out {
            for id in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                let _ = Command::new("docker").args(["rm", "-f", "-v", id]).output();
            }
        }
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .join("../../target/test-scratch")
        .join(format!("bind-exp-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn uid_gid() -> String {
    // SAFETY: getuid/getgid cannot fail.
    unsafe { format!("{}:{}", libc::getuid(), libc::getgid()) }
}

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}
const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
const RESOLVE_BENEATH: u64 = 0x08;

/// A held fd. Closed on drop.
struct Fd(i32);
impl Drop for Fd {
    fn drop(&mut self) {
        // SAFETY: we own the fd.
        unsafe { libc::close(self.0) };
    }
}

fn open_root(path: &Path) -> Fd {
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid C string; result checked.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    assert!(
        fd >= 0,
        "open {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
    Fd(fd)
}

/// `openat2(root, rel, O_PATH|O_DIRECTORY, BENEATH|NO_SYMLINKS|NO_MAGICLINKS)`.
fn openat2_beneath(root: &Fd, rel: &str) -> std::io::Result<Fd> {
    openat2_with(root, rel, libc::O_PATH)
}

/// As [`openat2_beneath`], with `access` (`O_PATH` or `O_RDONLY`).
fn openat2_with(root: &Fd, rel: &str, access: i32) -> std::io::Result<Fd> {
    let c = CString::new(rel).unwrap();
    let how = OpenHow {
        flags: (access | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64,
        mode: 0,
        resolve: RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS,
    };
    // SAFETY: arguments match the openat2(2) ABI; result checked.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.0,
            c.as_ptr(),
            &how as *const OpenHow,
            std::mem::size_of::<OpenHow>(),
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(Fd(fd as i32))
    }
}

fn magic(fd: &Fd) -> String {
    format!("/proc/{}/fd/{}", std::process::id(), fd.0)
}

/// Lays out `<root>/a/b/marker = opened` and `<root>/other/b/marker =
/// planted`, then opens `a/b` beneath `<root>`.
fn layout(root: &Path) -> (Fd, Fd) {
    std::fs::create_dir_all(root.join("a/b")).unwrap();
    std::fs::write(root.join("a/b/marker"), OPENED).unwrap();
    std::fs::create_dir_all(root.join("other/b")).unwrap();
    std::fs::write(root.join("other/b/marker"), PLANTED).unwrap();
    let root_fd = open_root(root);
    let leaf = openat2_beneath(&root_fd, "a/b").expect("openat2 a/b");
    (root_fd, leaf)
}

fn create(source: &str) -> Result<String, String> {
    let out = Command::new("docker")
        .args([
            "create",
            "--label",
            &label(),
            "--network",
            "none",
            "--user",
            &uid_gid(),
        ])
        .args(["-v", &format!("{source}:/m:ro"), IMAGE, "cat", "/m/marker"])
        .output()
        .unwrap();
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn start(id: &str) -> String {
    let out = Command::new("docker")
        .args(["start", "-a", id])
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout).trim(),
        String::from_utf8_lossy(&out.stderr).trim()
    )
}

/// Runs one case: `before` runs after the open and before create, `between`
/// after create and before start. Returns what the container read.
fn case(name: &str, before: impl FnOnce(&Path), between: impl FnOnce(&Path)) -> String {
    let root = scratch(name);
    let (_root_fd, leaf) = layout(&root);
    let src = magic(&leaf);
    eprintln!("[{name}] source {src} -> {:?}", std::fs::read_link(&src));
    before(&root);
    eprintln!("[{name}] after swap  -> {:?}", std::fs::read_link(&src));
    let id = match create(&src) {
        Ok(id) => id,
        Err(e) => return format!("create refused: {e}"),
    };
    between(&root);
    let seen = start(&id);
    eprintln!("[{name}] container read {seen:?}");
    let _ = std::fs::remove_dir_all(&root);
    seen
}

/// Replace the component `a` with a symlink to `other`.
fn swap_component(root: &Path) {
    std::fs::rename(root.join("a"), root.join("a.moved")).unwrap();
    symlink(root.join("other"), root.join("a")).unwrap();
}

/// Replace the leaf `a/b` with a symlink to `other/b`.
fn swap_leaf(root: &Path) {
    std::fs::rename(root.join("a/b"), root.join("a/b.moved")).unwrap();
    symlink(root.join("other/b"), root.join("a/b")).unwrap();
}

#[test]
fn a_openat2_refuses_a_symlinked_component() {
    let root = scratch("refuse");
    std::fs::create_dir_all(root.join("other/b")).unwrap();
    symlink(root.join("other"), root.join("a")).unwrap();
    let root_fd = open_root(&root);
    let err = openat2_beneath(&root_fd, "a/b")
        .err()
        .expect("a symlink must refuse");
    assert_eq!(err.raw_os_error(), Some(libc::ELOOP), "{err}");
    assert!(
        openat2_beneath(&root_fd, "../").is_err(),
        "BENEATH must refuse .."
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a1_component_swapped_after_open_before_create() {
    if !docker_ready() {
        return;
    }
    let _c = Cleanup;
    assert_fails_closed(&case("a1", swap_component, |_| {}));
}

#[test]
fn a2_component_swapped_between_create_and_start() {
    if !docker_ready() {
        return;
    }
    let _c = Cleanup;
    assert_fails_closed(&case("a2", |_| {}, swap_component));
}

#[test]
fn a3_leaf_swapped_for_a_symlink() {
    if !docker_ready() {
        return;
    }
    let _c = Cleanup;
    assert_fails_closed(&case("a3", swap_leaf, |_| {}));
}

#[test]
fn a4_text_path_gone_after_rename() {
    if !docker_ready() {
        return;
    }
    let _c = Cleanup;
    // The opened dir moves away and nothing is left at its old name. The
    // kernel's readlink text follows the dentry; a dockerd re-walking the
    // text it read before the move would find nothing.
    let seen = case(
        "a4",
        |root| std::fs::rename(root.join("a"), root.join("renamed")).unwrap(),
        |_| {},
    );
    assert_fails_closed(&seen);
}

/// What this host's docker does with a magic-link source (recorded
/// 2026-10-15, docker 29.1.3, runc 1.3.4): `docker create` accepts it, and
/// `docker start` fails in runc's container init with `MS_BIND ... invalid
/// argument`, because the fd's mount belongs to another process's mount
/// namespace. So the container never sees either marker: not redirected,
/// not usable. A container that read [`PLANTED`] would be a redirect, which
/// is what these tests exist to catch; one that read [`OPENED`] would mean a
/// newer runc made the design usable, and the doc must be revisited.
fn assert_fails_closed(seen: &str) {
    assert_ne!(
        seen, PLANTED,
        "REDIRECTED: the container read the planted marker"
    );
    assert_ne!(
        seen, OPENED,
        "the magic-link bind now works; revisit the doc"
    );
    assert!(seen.contains("invalid argument"), "{seen}");
}

/// The baseline with no swap at all, for both `O_PATH` and `O_RDONLY`: the
/// failure is the magic link itself, not any swap.
#[test]
fn a0_magic_link_bind_with_no_swap() {
    if !docker_ready() {
        return;
    }
    let _c = Cleanup;
    for (name, access) in [("a0-path", libc::O_PATH), ("a0-rdonly", libc::O_RDONLY)] {
        let root = scratch(name);
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/marker"), OPENED).unwrap();
        let root_fd = open_root(&root);
        let leaf = openat2_with(&root_fd, "a/b", access).unwrap();
        let id = create(&magic(&leaf)).expect("dockerd accepts the source at create");
        let seen = start(&id);
        eprintln!("[{name}] container read {seen:?}");
        assert_fails_closed(&seen);
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// The control: a plain text-path bind IS redirected by the same swap. Without
/// this, a passing A-case could mean the swap never took effect.
#[test]
fn a_control_text_path_bind_is_redirected() {
    if !docker_ready() {
        return;
    }
    let _c = Cleanup;
    let root = scratch("control");
    let (_r, _leaf) = layout(&root);
    let src = root.join("a/b").display().to_string();
    let id = create(&src).expect("create");
    swap_component(&root);
    assert_eq!(start(&id), PLANTED);
    let _ = std::fs::remove_dir_all(&root);
}

/// B: `<run>/binds/0` with `run` and `binds` owned by flowd (this uid, 0755)
/// and only the leaf writable by the job (uid 65534 here, mode 0777). The job,
/// in a container with `<run>` mounted, tries to replace each component.
#[test]
fn b1_job_cannot_replace_a_component_above_the_leaf() {
    if !docker_ready() {
        return;
    }
    let _c = Cleanup;
    let run = scratch("b1");
    let leaf = run.join("binds/0");
    std::fs::create_dir_all(&leaf).unwrap();
    for p in [&run, &run.join("binds")] {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::set_permissions(&leaf, std::fs::Permissions::from_mode(0o777)).unwrap();
    let script = "\
        mv /r/binds/0 /r/binds/x 2>/dev/null && echo FAIL-mv-leaf; \
        ln -s / /r/binds/1 2>/dev/null && echo FAIL-plant-sibling; \
        mv /r/binds /r/b2 2>/dev/null && echo FAIL-mv-parent; \
        rm -rf /r/binds 2>/dev/null; test -d /r/binds/0 || echo FAIL-rm-parent; \
        touch /r/binds/0/ok && echo leaf-writable";
    let out = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--label",
            &label(),
            "--network",
            "none",
            "--user",
            "65534:65534",
        ])
        .args([
            "-v",
            &format!("{}:/r", run.display()),
            IMAGE,
            "sh",
            "-c",
            script,
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    eprintln!("[b1] {text}");
    assert!(!text.contains("FAIL"), "{text}");
    assert!(text.contains("leaf-writable"), "{text}");
    // Every host ancestor of the leaf docker walks must not be writable by
    // another uid: no group or other write bit, or the sticky bit.
    let mut p = run.clone();
    loop {
        let m = std::fs::metadata(&p).unwrap().permissions().mode();
        // Other-write is fatal. Group-write is reported: on this host
        // `target/test-scratch` is 0775 for the user's private group, which
        // no other uid is in. The real `<run_root>` must be 0755 throughout.
        assert!(
            m & 0o002 == 0 || m & 0o1000 != 0,
            "{} is writable by any uid (mode {:o})",
            p.display(),
            m
        );
        if m & 0o020 != 0 {
            eprintln!("[b1] group-writable ancestor: {} ({:o})", p.display(), m);
        }
        if !p.pop() {
            break;
        }
    }
    let _ = std::fs::remove_dir_all(&run);
}

/// B: a symlink the job plants inside the leaf resolves in the child's mount
/// namespace. `h -> /etc/hostname` reads the child's hostname, not the host's.
#[test]
fn b2_symlink_inside_the_leaf_resolves_in_the_child() {
    if !docker_ready() {
        return;
    }
    let _c = Cleanup;
    let leaf = scratch("b2");
    symlink("/etc/hostname", leaf.join("h")).unwrap();
    let child = format!("forge-bexp-{}", std::process::id());
    let out = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--label",
            &label(),
            "--network",
            "none",
            "--user",
            &uid_gid(),
        ])
        .args([
            "--hostname",
            &child,
            "-v",
            &format!("{}:/m:ro", leaf.display()),
        ])
        .args([IMAGE, "cat", "/m/h"])
        .output()
        .unwrap();
    let seen = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    eprintln!("[b2] child read {seen:?}, host is {:?}", host.trim());
    assert_eq!(seen, child);
    assert_ne!(seen, host.trim());
    let _ = std::fs::remove_dir_all(&leaf);
}
