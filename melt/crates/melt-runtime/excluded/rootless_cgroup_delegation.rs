//! EXCLUDED from the build and the tests. No module declares this file, so cargo never compiles it.
//!
//! Feature `melt-runtime-rootless-tier-removed` (owner decision of 25 November 2026, `melt/docs/decisions.md`)
//! removed the rootless tier, the only caller of what is below: the delegated cgroup lookup, which was also
//! exported as `delegated_cgroup_base`, and the stable test binary directory that `melt/scripts/test-rootless.sh`
//! used. Nothing else called either. Orphaned code is excluded here, not deleted, until the owner decides. The
//! items are as they stood in `src/rootless.rs`; they used `CONTROLLERS` from `src/cgroup.rs` and `src/sys.rs`.

use std::fs;
use std::path::{Path, PathBuf};

use crate::cgroup::CONTROLLERS;
use crate::sys;

/// The environment variable that names the one directory the rootless test binaries run from. An AppArmor profile
/// names a binary by path, and cargo's own test binary paths change with every build, so the tests are copied into
/// this directory first (`melt/scripts/test-rootless.sh`) and the profile names the directory.
pub const TEST_RUNTIME_BIN_ENV: &str = "MELT_TEST_RUNTIME_BIN";

/// Where the rootless test binaries live when `MELT_TEST_RUNTIME_BIN` is not set: `$HOME/tmp/melt-test-runtime-bin`.
pub fn test_runtime_bin() -> PathBuf {
    if let Some(p) = std::env::var_os(TEST_RUNTIME_BIN_ENV) {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("~"), PathBuf::from);
    home.join("tmp").join("melt-test-runtime-bin")
}

/// The cgroup directory of this process: `/proc/self/cgroup`'s `0::<path>` under `mount`.
pub(crate) fn own_cgroup_dir(mount: &Path) -> std::result::Result<PathBuf, String> {
    let text = fs::read_to_string("/proc/self/cgroup")
        .map_err(|e| format!("cannot read /proc/self/cgroup ({e})"))?;
    let path = text
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .ok_or_else(|| {
            format!(
                "this process is not in a cgroup v2 hierarchy; melt-runtime needs the unified hierarchy mounted at {}",
                mount.display()
            )
        })?;
    Ok(mount.join(path.trim().trim_start_matches('/')))
}

fn writable(p: &Path) -> bool {
    crate::sys::cstr(p)
        // SAFETY: a valid C string and a mode.
        .map(|c| unsafe { libc::access(c.as_ptr(), libc::W_OK) } == 0)
        .unwrap_or(false)
}

/// The nearest cgroup at or above `own` (never `mount` itself) that this user may create cgroups in, and that
/// holds the `memory`, `pids`, and `cpu` controllers for its children: they are in its `cgroup.subtree_control`,
/// or it holds no process, so they can be enabled. On a systemd host that is `user@<uid>.service` or a unit started
/// with `Delegate=yes`.
pub(crate) fn delegated_base(mount: &Path, own: &Path) -> std::result::Result<PathBuf, String> {
    if !mount.join("cgroup.controllers").is_file() {
        return Err(format!(
            "cgroup v2 is not mounted at {}; melt-runtime needs the unified hierarchy",
            mount.display()
        ));
    }
    let words = |p: PathBuf| fs::read_to_string(p).unwrap_or_default();
    let mut lacking: Option<String> = None;
    let mut dir = own.to_path_buf();
    while dir != mount && dir.starts_with(mount) {
        if writable(&dir) && writable(&dir.join("cgroup.subtree_control")) {
            let enabled = words(dir.join("cgroup.subtree_control"));
            let available = words(dir.join("cgroup.controllers"));
            let empty = words(dir.join("cgroup.procs")).trim().is_empty();
            let missing: Vec<&str> = CONTROLLERS
                .iter()
                .copied()
                .filter(|c| {
                    let on = enabled.split_whitespace().any(|x| x == *c);
                    let can = empty && available.split_whitespace().any(|x| x == *c);
                    !on && !can
                })
                .collect();
            if missing.is_empty() {
                return Ok(dir);
            }
            lacking.get_or_insert_with(|| {
                format!(
                    "cgroup delegation is incomplete: {} is yours but the {} controller(s) are not delegated to it or hold processes; have systemd delegate them (Delegate=cpu memory pids on user@{}.service) or start under `systemd-run --user --scope -p Delegate=yes`",
                    dir.display(),
                    missing.join(", "),
                    sys::geteuid()
                )
            });
        }
        if !dir.pop() {
            break;
        }
    }
    Err(lacking.unwrap_or_else(|| {
        format!(
            "no cgroup at or above {} is writable by uid {}; systemd must delegate a cgroup subtree to the user (user@{}.service does by default), or start under `systemd-run --user --scope -p Delegate=yes`",
            own.display(),
            sys::geteuid(),
            sys::geteuid()
        )
    }))
}

/// The cgroup this user may use as a base, for callers that make their own cgroups below it.
pub fn delegated_cgroup_base() -> std::result::Result<PathBuf, String> {
    let mount = Path::new("/sys/fs/cgroup");
    own_cgroup_dir(mount).and_then(|own| delegated_base(mount, &own))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake cgroup tree: `mount/` with `cgroup.controllers`, and the named directories below it.
    fn tree(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("melt-rootless-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        p
    }

    fn cg(dir: &Path, controllers: &str, enabled: &str, procs: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("cgroup.controllers"), controllers).unwrap();
        fs::write(dir.join("cgroup.subtree_control"), enabled).unwrap();
        fs::write(dir.join("cgroup.procs"), procs).unwrap();
    }

    #[test]
    fn the_delegated_base_skips_a_scope_that_holds_processes() {
        let m = tree("scope");
        let svc = m.join("user.slice/user@1.service");
        let scope = svc.join("a.scope");
        cg(&svc, "cpu memory pids\n", "cpu memory pids\n", "");
        cg(&scope, "cpu memory pids\n", "", "42\n");
        assert_eq!(delegated_base(&m, &scope).unwrap(), svc);
        let _ = fs::remove_dir_all(&m);
    }

    #[test]
    fn the_delegated_base_accepts_an_empty_cgroup_that_can_enable_the_controllers() {
        let m = tree("empty");
        let svc = m.join("s");
        cg(&svc, "cpu memory pids\n", "", "");
        assert_eq!(delegated_base(&m, &svc).unwrap(), svc);
        let _ = fs::remove_dir_all(&m);
    }

    #[test]
    fn a_cgroup_without_the_controllers_is_named() {
        let m = tree("lacking");
        let svc = m.join("s");
        cg(&svc, "cpu\n", "", "9\n");
        let why = delegated_base(&m, &svc).unwrap_err();
        assert!(why.contains("cgroup delegation is incomplete"), "{why}");
        assert!(why.contains("memory"), "{why}");
        let _ = fs::remove_dir_all(&m);
    }

    #[test]
    fn no_cgroup_v2_is_named() {
        let m = std::env::temp_dir().join(format!("melt-rootless-nov2-{}", std::process::id()));
        fs::create_dir_all(&m).unwrap();
        let why = delegated_base(&m, &m.join("x")).unwrap_err();
        assert!(why.contains("cgroup v2 is not mounted"), "{why}");
        let _ = fs::remove_dir_all(&m);
    }

    #[test]
    fn an_unwritable_tree_is_named() {
        // Only meaningful for an ordinary user: root can write anywhere.
        if sys::geteuid() == 0 {
            return;
        }
        let m = tree("ro");
        let svc = m.join("s");
        cg(&svc, "cpu memory pids\n", "cpu memory pids\n", "");
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&svc, fs::Permissions::from_mode(0o555)).unwrap();
        let why = delegated_base(&m, &svc).unwrap_err();
        assert!(why.contains("is writable by uid"), "{why}");
        fs::set_permissions(&svc, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&m);
    }
}
