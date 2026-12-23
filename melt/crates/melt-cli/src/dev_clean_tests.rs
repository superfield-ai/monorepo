//! Unit tests of `melt dev check-clean`: which directories, argv paths, sockets and cgroups are a dev run's, over a
//! directory shaped as the host. `tests/dev_check_clean.rs` runs the built command on the real one.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};

use melt_test::socket::SocketDir;

use super::*;

#[test]
fn a_run_name_is_one_that_starts_with_melt_dev() {
    for name in ["melt-dev-1a2b3c4d", "melt-dev-test-7-0", "melt-dev-"] {
        assert!(is_run_name(OsStr::new(name)), "{name}");
    }
    for name in [
        "melt-dev",
        "melt-developer",
        "x-melt-dev-1",
        "fastenv-throwaway-1-0",
        "melt",
    ] {
        assert!(!is_run_name(OsStr::new(name)), "{name}");
    }
    assert_eq!(MARKER, ".melt-dev-run");
}

fn write(path: &Path, content: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn a_directory_is_marked_when_it_holds_the_marker() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    assert!(!is_marked(dir).unwrap());
    write(&dir.join("not-the-marker"), b"");
    assert!(!is_marked(dir).unwrap());
    write(&dir.join(MARKER), b"{}");
    assert!(is_marked(dir).unwrap());
    // A directory it cannot look into is neither.
    set_mode(dir, 0);
    let unknown = is_marked(dir);
    set_mode(dir, 0o700);
    assert!(unknown.is_err(), "this test needs a user a file mode binds");
}

#[test]
fn a_path_names_a_marked_root_or_a_run_root_that_is_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("base");
    fs::create_dir_all(base.join("run-a")).unwrap();
    fs::create_dir_all(base.join("melt-dev-unmarked")).unwrap();
    let alias = PathBuf::from("/alias/of/base");
    let roots = Roots {
        base: base.clone(),
        spellings: vec![base.clone(), alias.clone()],
        marked: BTreeSet::from([OsString::from("run-a")]),
    };
    let named =
        |text: &str| -> Vec<PathBuf> { roots.named_in(text.as_bytes()).into_iter().collect() };
    let b = base.display().to_string();
    let run = vec![base.join("run-a")];
    for text in [
        format!("{b}/run-a"),
        format!("{b}/run-a/dev.yaml"),
        format!("--root={b}/run-a"),
        format!("unix:{b}/run-a,mode=1"),
        "/alias/of/base/run-a/x".to_string(),
    ] {
        assert_eq!(named(&text), run, "{text}");
    }
    assert_eq!(
        named(&format!("{b}/melt-dev-gone/volumes {b}/run-a")),
        vec![base.join("melt-dev-gone"), base.join("run-a")]
    );
    for text in [
        b.clone(),
        format!("{b}/"),
        format!("{b}/run-ab"),
        format!("{b}/run"),
        format!("{b}/melt-dev-unmarked/dev.yaml"),
        format!("{b}/other"),
        format!("/mnt{b}/run-a"),
        format!("{b}-more/run-a"),
        "run-a".to_string(),
    ] {
        assert_eq!(named(&text), Vec::<PathBuf>::new(), "{text}");
    }
}

#[test]
fn the_socket_table_gives_the_inode_and_the_path_of_each_bound_socket() {
    let table = b"Num       RefCount Protocol Flags    Type St Inode Path\n\
        0000000000000000: 00000002 00000000 00010000 0001 01  1234 /run/a.sock\n\
        0000000000000000: 00000003 00000000 00000000 0001 03 99999999\n\
        0000000000000000: 00000002 00000000 00010000 0001 01     7 /dir with space/b.sock\n\
        0000000000000000: 00000002 00000000 00000000 0002 01 12 @abstract\n";
    let (inodes, paths): (Vec<u64>, Vec<&[u8]>) = bound_sockets(table).unzip();
    assert_eq!(inodes, [1234, 7, 12]);
    assert_eq!(
        paths,
        [
            b"/run/a.sock".as_slice(),
            b"/dir with space/b.sock",
            b"@abstract"
        ]
    );
}

#[test]
fn the_delegated_subtrees_are_the_users_and_the_one_this_process_runs_in() {
    let mount = Path::new("/sys/fs/cgroup");
    let users = mount.join("user.slice/user-7.slice/user@7.service");
    let in_it = "0::/user.slice/user-7.slice/user@7.service/app.slice/x.scope\n";
    assert_eq!(delegated(in_it, mount, 7), [(users.clone(), true)]);
    // A container's cgroup namespace, or a login outside the user's manager.
    assert_eq!(delegated("0::/\n", mount, 7), [(users.clone(), false)]);
    // Another manager's subtree that holds this process is searched too.
    let other = "0::/user.slice/user-9.slice/user@9.service/x.scope\n";
    assert_eq!(
        delegated(other, mount, 7),
        [
            (users, false),
            (mount.join("user.slice/user-9.slice/user@9.service"), true)
        ]
    );
}

/// A directory shaped as a host: `proc` with this process, pid 1, an empty socket table, and a cgroup mount.
struct FakeHost {
    /// Short, so a socket bound under its base fits a unix address.
    tmp: SocketDir,
    host: Host,
}

const TABLE_HEAD: &str = "Num       RefCount Protocol Flags    Type St Inode Path\n";

impl FakeHost {
    fn new(self_cgroup: &str) -> FakeHost {
        let tmp = SocketDir::new("base/melt-dev-x.sock").unwrap();
        let host = Host {
            proc_dir: tmp.join("proc"),
            cgroup_mount: tmp.join("cgroup"),
            uid: fs::metadata(&*tmp).unwrap().uid(),
            own: 1,
        };
        write(&host.proc_dir.join("self/cgroup"), self_cgroup.as_bytes());
        write(&host.proc_dir.join("net/unix"), TABLE_HEAD.as_bytes());
        fs::create_dir_all(&host.cgroup_mount).unwrap();
        fs::create_dir_all(tmp.join("base")).unwrap();
        let fake = FakeHost { tmp, host };
        let base = fake.base();
        fake.process(
            1,
            &["melt", "dev", "check-clean", &base.display().to_string()],
        );
        fake
    }

    fn base(&self) -> PathBuf {
        self.tmp.join("base")
    }

    fn process(&self, pid: u32, argv: &[&str]) {
        let dir = self.host.proc_dir.join(pid.to_string());
        let cmdline: Vec<u8> = argv
            .iter()
            .flat_map(|a| a.bytes().chain(std::iter::once(0)))
            .collect();
        write(&dir.join("cmdline"), &cmdline);
    }

    /// The subtree delegated to the user.
    fn subtree(&self) -> PathBuf {
        let uid = self.host.uid;
        self.host
            .cgroup_mount
            .join(format!("user.slice/user-{uid}.slice/user@{uid}.service"))
    }

    fn check(&self) -> Report {
        check_clean(&self.base(), &self.host).unwrap()
    }
}

fn holds(report: &Report, line: &str) -> bool {
    report.lines.iter().any(|l| l.contains(line))
}

#[test]
fn a_clean_host_passes_and_says_when_no_cgroup_is_delegated() {
    let fake = FakeHost::new("0::/\n");
    let report = fake.check();
    assert!(report.passed, "{:?}", report.lines);
    assert!(
        holds(&report, "no cgroup v2 subtree is delegated"),
        "{:?}",
        report.lines
    );
    // With a delegated subtree that holds no run's cgroup, there is nothing to say about it.
    fs::create_dir_all(fake.subtree().join("app.slice/other.scope")).unwrap();
    let report = fake.check();
    assert!(report.passed, "{:?}", report.lines);
    assert_eq!(report.lines.len(), 1, "{:?}", report.lines);
}

#[test]
fn each_leftover_is_named() {
    let fake = FakeHost::new("0::/\n");
    let base = fake.base();
    let root = base.join("run-a");
    write(&root.join(MARKER), b"{}");
    fs::create_dir_all(base.join("unmarked")).unwrap();
    fake.process(7, &["serve", &format!("{}/dev.yaml", root.display())]);
    fake.process(
        8,
        &["serve", &base.join("unmarked/x").display().to_string()],
    );
    fake.process(
        9,
        &["sleep", &base.join("melt-dev-gone").display().to_string()],
    );
    let socket = base.join("melt-dev-gone/s.sock");
    write(
        &fake.host.proc_dir.join("net/unix"),
        format!(
            "{TABLE_HEAD}0000000000000000: 00000002 00000000 00010000 0001 01  12 {}\n",
            socket.display()
        )
        .as_bytes(),
    );
    let _listener = UnixListener::bind(base.join("melt-dev-x.sock")).unwrap();
    fs::create_dir_all(fake.subtree().join("melt-dev-one/job")).unwrap();
    fs::create_dir_all(fake.subtree().join("app.slice/melt-dev-two")).unwrap();
    let report = fake.check();
    assert!(!report.passed);
    for line in [
        format!("leftover runtime root {}", root.display()),
        format!("process 7 names the run root {}", root.display()),
        format!(
            "process 9 names the run root {}",
            base.join("melt-dev-gone").display()
        ),
        format!("leftover socket {}", socket.display()),
        format!("leftover socket {}", base.join("melt-dev-x.sock").display()),
        format!(
            "leftover cgroup {}",
            fake.subtree().join("melt-dev-one").display()
        ),
        format!(
            "leftover cgroup {}",
            fake.subtree().join("app.slice/melt-dev-two").display()
        ),
        "7 left, 0 not checked".to_string(),
    ] {
        assert!(holds(&report, &line), "{line}: {:?}", report.lines);
    }
    assert!(!holds(&report, "unmarked"), "{:?}", report.lines);
    assert!(!holds(&report, "process 8 "), "{:?}", report.lines);
}

fn unchecked(fake: &FakeHost, line: &str) {
    let report = fake.check();
    assert!(!report.passed, "{line}");
    assert!(
        holds(&report, line) && holds(&report, "cannot be checked"),
        "{line}: {:?}",
        report.lines
    );
}

#[test]
fn what_cannot_be_read_fails_the_check() {
    // A directory that may or may not be a run root.
    let fake = FakeHost::new("0::/\n");
    let locked = fake.base().join("locked");
    fs::create_dir_all(&locked).unwrap();
    set_mode(&locked, 0);
    unchecked(&fake, "the directory");
    set_mode(&locked, 0o700);
    // The base itself.
    set_mode(&fake.base(), 0o100);
    unchecked(&fake, "the directory");
    set_mode(&fake.base(), 0o700);
    // The argv of a process of the user.
    fake.process(7, &["hidden"]);
    set_mode(&fake.host.proc_dir.join("7/cmdline"), 0);
    write(
        &fake.host.proc_dir.join("7/stat"),
        b"7 (x) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 5 0 0\n",
    );
    unchecked(&fake, "the argv of the process in");
    set_mode(&fake.host.proc_dir.join("7/cmdline"), 0o600);
    assert!(fake.check().passed);
    // The socket table.
    fs::remove_file(fake.host.proc_dir.join("net/unix")).unwrap();
    unchecked(&fake, "the unix sockets in");
    write(&fake.host.proc_dir.join("net/unix"), TABLE_HEAD.as_bytes());
    // A cgroup under the subtree.
    let hidden = fake.subtree().join("hidden");
    fs::create_dir_all(&hidden).unwrap();
    set_mode(&hidden, 0);
    unchecked(&fake, "the cgroup");
    set_mode(&hidden, 0o700);
    // The cgroups of this process.
    fs::remove_file(fake.host.proc_dir.join("self/cgroup")).unwrap();
    unchecked(&fake, "the cgroups");
}

#[test]
fn a_subtree_that_holds_this_process_must_be_there() {
    let fake = FakeHost::new("0::/user.slice/user-9.slice/user@9.service/x.scope\n");
    unchecked(&fake, "the cgroup");
}

#[test]
fn a_check_that_does_not_read_this_process_fails() {
    let mut fake = FakeHost::new("0::/\n");
    fake.host.own = 42;
    unchecked(&fake, "the processes in");
}

#[test]
fn a_base_that_is_not_a_directory_is_refused() {
    let fake = FakeHost::new("0::/\n");
    for base in [
        fake.base().join("absent"),
        fake.host.proc_dir.join("net/unix"),
    ] {
        assert!(check_clean(&base, &fake.host).is_err(), "{base:?}");
    }
}
