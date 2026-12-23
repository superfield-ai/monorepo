//! Shared scaffolding for the integration tests, for the one thing every one of
//! them has to say and none of them is about.
//!
//! Not a test target of its own: `tests/support/mod.rs` is a module cargo does
//! not build as a test binary, so each file that needs it declares
//! `mod support;`.

pub mod lib_helpers;

use std::path::PathBuf;
use std::process::Command;

/// Install an executable test fixture atomically. Writing directly to a path
/// that another test process may exec can leave that process with ETXTBSY
/// while the writer still has the file open. Keep the write fd on a sibling,
/// fsync it, close it, and only then publish the executable with rename.
pub fn write_executable_atomic(path: &std::path::Path, contents: &[u8]) {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().expect("executable fixture needs a parent");
    std::fs::create_dir_all(parent).unwrap();
    let temp = parent.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name().unwrap().to_string_lossy(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .unwrap();
    file.write_all(contents).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    file.sync_all().unwrap();
    drop(file);
    std::fs::rename(&temp, path).unwrap();
    // Make the publication durable too; this is cheap for test fixtures and
    // keeps the helper's ordering explicit on filesystems with delayed dirs.
    File::open(parent).unwrap().sync_all().unwrap();
}

/// `tests-never-touch-real-home`: runs before `main` — before the harness has
/// started a single test thread — and points `HOME` and every XDG base
/// directory of this test process at a pid-stamped scratch home.
///
/// A constructor rather than a per-command helper because half of these tests
/// call the library in-process (`merge_feature`, `cleanup_worktrees`), and an
/// in-process `default_worktrees_root()` reads this process's own `HOME`. Every
/// child the tests spawn — forgectl, workctl, git — inherits the scratch home
/// the same way, so no call site can forget it. The real home is kept in
/// `FORGECTL_TEST_REAL_HOME`, which `forge_core::build_cleanup` refuses to
/// resolve a worktrees root under.
///
/// `CARGO_HOME` and `RUSTUP_HOME` are pinned to the real ones first, so a test
/// that runs cargo still finds its toolchain; the scratch `.gitconfig` gives
/// git the commit identity the operator's own config used to supply.
#[used]
#[link_section = ".init_array"]
static SCRATCH_HOME_CTOR: extern "C" fn() = scratch_home_ctor;

// `tests-never-mutate-process-env`: allowed past the `clippy.toml` ban on
// `std::env::set_var` because it runs before `main`, before any thread exists.
#[allow(clippy::disallowed_methods)]
extern "C" fn scratch_home_ctor() {
    let real = std::env::var_os("FORGECTL_TEST_REAL_HOME").or_else(|| std::env::var_os("HOME"));
    let Some(real) = real else {
        return;
    };
    let real = PathBuf::from(real);
    let home = scratch_home();
    for sub in ["config", "state", "cache", "runtime"] {
        let _ = std::fs::create_dir_all(home.join(sub));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ =
            std::fs::set_permissions(home.join("runtime"), std::fs::Permissions::from_mode(0o700));
    }
    let _ = std::fs::write(
        home.join(".gitconfig"),
        "[user]\n\tname = forgectl tests\n\temail = tests@forgectl.invalid\n[init]\n\tdefaultBranch = main\n",
    );
    if std::env::var_os("CARGO_HOME").is_none() {
        std::env::set_var("CARGO_HOME", real.join(".cargo"));
    }
    if std::env::var_os("RUSTUP_HOME").is_none() {
        std::env::set_var("RUSTUP_HOME", real.join(".rustup"));
    }
    std::env::set_var("FORGECTL_TEST_REAL_HOME", &real);
    std::env::set_var("HOME", &home);
    std::env::set_var("XDG_CONFIG_HOME", home.join("config"));
    std::env::set_var("XDG_STATE_HOME", home.join("state"));
    std::env::set_var("XDG_CACHE_HOME", home.join("cache"));
    std::env::set_var("XDG_RUNTIME_DIR", home.join("runtime"));
}

/// This test binary's scratch home: what `HOME` reads for the whole run.
pub fn scratch_home() -> PathBuf {
    std::env::temp_dir().join(format!("forgectl-tests-home-{}", std::process::id()))
}

/// The one way these tests spawn forgectl. The scratch home is already this
/// process's environment (see `scratch_home_ctor`); routing through here keeps
/// that the case even for a test that calls `env_clear` later, and is what
/// `tests/scratch_home_guard.rs` checks for.
#[allow(dead_code)]
pub fn forgectl() -> Command {
    let mut cmd = Command::new(&*std::env::var("CARGO_BIN_EXE_forgectl").unwrap().leak());
    let home = scratch_home();
    cmd.env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_RUNTIME_DIR", home.join("runtime"));
    if let Some(real) = std::env::var_os("FORGECTL_TEST_REAL_HOME") {
        cmd.env("FORGECTL_TEST_REAL_HOME", real);
    }
    cmd
}

/// Where a node key would live for this test binary — a path nothing here ever
/// creates.
///
/// Pinned rather than left to the default, which is the operator's own
/// `~/.config/forgectl/node.key`. Two things follow from leaving it unpinned,
/// and both are machine state a test cannot control: a plan commit made by
/// these tests would be signed by whatever key that machine happens to have,
/// and the tests' git objects would differ between a machine that has run
/// `forgectl node init` and one that has not. Pointing it at a path that does not
/// exist turns signing off, which is what every test outside
/// `node_identity_commands.rs` assumes.
///
/// Pid-stamped like the scratch roots beside it, so two test binaries running
/// at once cannot describe the same path.
#[allow(dead_code)]
pub fn absent_node_key() -> PathBuf {
    {
        sweep_dead_scratch_dirs_1da99c47();
        std::env::temp_dir()
    }
    .join(format!(
        "forgectl-tests-no-such-node-key-{}",
        std::process::id()
    ))
}

#[allow(dead_code)]
fn sweep_dead_scratch_dirs_1da99c47() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("forge")
            && !name_str.contains("workctl")
            && !name_str.contains("trunk")
        {
            continue;
        }

        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;

        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() {
                continue;
            }
            if let Ok(pid) = part.parse::<u32>() {
                has_pid = true;
                if pid == std::process::id() {
                    belongs_to_us = true;
                }
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    all_pids_dead = false;
                }
            }
        }
        if has_pid && !belongs_to_us && all_pids_dead {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
