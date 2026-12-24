//! `tests-never-touch-real-home`, shared: the scratch `HOME` a test process
//! runs under, and the guard that refuses the operator's real trees.
//!
//! forgectl's own tests carry this in `tests/support`. workctl and the flowd
//! crates get it from here (`workctl-flowd-tests-never-touch-real-home`): each
//! test binary expands [`scratch_home_ctor!`](crate::scratch_home_ctor), which
//! runs [`install_scratch_home`] before `main` — before the harness starts a
//! single test thread — so in-process calls and every spawned child, a real
//! `flowd` included, resolve their config, state, durable root and socket
//! under the scratch home.
//!
//! The real home is kept in [`REAL_HOME_ENV`]. While it is set, resolving a
//! worktrees root ([`crate::build_cleanup::default_worktrees_root`]) or a
//! flowd same-user layout ([`crate::config::FlowdLayout::user`]) under the
//! real home's `tmp/superfield-worktrees`, `.local/state/flowd` or
//! `.config/flowd` panics, in the test process and in any child it spawned.

use std::path::{Path, PathBuf};

/// Where the test harness keeps the operator's real home after swapping
/// `HOME` for a scratch one.
pub const REAL_HOME_ENV: &str = "FORGECTL_TEST_REAL_HOME";

/// The trees under the real home no test may resolve a path into.
pub const GUARDED_UNDER_REAL_HOME: [&str; 3] = [
    "tmp/superfield-worktrees",
    ".local/state/flowd",
    ".config/flowd",
];

/// This test process's scratch home: what `HOME` reads for the whole run.
pub fn scratch_home() -> PathBuf {
    std::env::temp_dir().join(format!("forge-tests-home-{}", std::process::id()))
}

/// Point `HOME` and every XDG base directory of this process at
/// [`scratch_home`], recording the real home in [`REAL_HOME_ENV`].
///
/// Only sound before any other thread exists, which is why the one caller is
/// the `.init_array` constructor [`scratch_home_ctor!`](crate::scratch_home_ctor)
/// emits. `CARGO_HOME` and `RUSTUP_HOME` are pinned to the real ones first so a
/// test that runs cargo still finds its toolchain; the scratch `.gitconfig`
/// gives git the commit identity the operator's config used to supply.
///
/// `tests-never-mutate-process-env`: one of the three places in the workspace
/// allowed past the `std::env::set_var` ban in `clippy.toml`, because it runs
/// before `main` and so before any thread that could read the environment.
#[allow(clippy::disallowed_methods)]
pub fn install_scratch_home() {
    let real = std::env::var_os(REAL_HOME_ENV).or_else(|| std::env::var_os("HOME"));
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
        "[user]\n\tname = forge tests\n\temail = tests@forgectl.invalid\n[init]\n\tdefaultBranch = main\n",
    );
    if std::env::var_os("CARGO_HOME").is_none() {
        std::env::set_var("CARGO_HOME", real.join(".cargo"));
    }
    if std::env::var_os("RUSTUP_HOME").is_none() {
        std::env::set_var("RUSTUP_HOME", real.join(".rustup"));
    }
    std::env::set_var(REAL_HOME_ENV, &real);
    std::env::set_var("HOME", &home);
    std::env::set_var("XDG_CONFIG_HOME", home.join("config"));
    std::env::set_var("XDG_STATE_HOME", home.join("state"));
    std::env::set_var("XDG_CACHE_HOME", home.join("cache"));
    std::env::set_var("XDG_RUNTIME_DIR", home.join("runtime"));
}

/// Panics when `path` lies under one of [`GUARDED_UNDER_REAL_HOME`] of
/// `real_home`.
pub fn refuse_real_path(path: &Path, real_home: &Path) {
    for tree in GUARDED_UNDER_REAL_HOME {
        let guarded = real_home.join(tree);
        if path.starts_with(&guarded) {
            panic!(
                "tests-never-touch-real-home: a test resolved {} under the real {} \
                 ({REAL_HOME_ENV}={}); run it under the scratch HOME",
                path.display(),
                guarded.display(),
                real_home.display()
            );
        }
    }
}

/// [`refuse_real_path`] against [`REAL_HOME_ENV`]; a no-op outside a test run.
pub fn guard_path(path: &Path) {
    if let Some(real) = std::env::var_os(REAL_HOME_ENV) {
        refuse_real_path(path, Path::new(&real));
    }
}

/// The check each crate's `tests/scratch_home_guard.rs` makes of its own test
/// binary: the constructor ran, `HOME` and every XDG directory are the
/// scratch home, and the flowd layout and worktrees root this process resolves
/// lie under it.
pub fn assert_scratch_home_installed() {
    let real =
        PathBuf::from(std::env::var_os(REAL_HOME_ENV).expect(
            "the scratch_home_ctor! constructor records the real home before swapping HOME",
        ));
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    assert_eq!(home, scratch_home());
    assert_ne!(home, real);
    for var in [
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
        "XDG_RUNTIME_DIR",
    ] {
        let dir = PathBuf::from(std::env::var_os(var).unwrap_or_default());
        assert!(
            dir.starts_with(&home),
            "{var}={} escapes the scratch home",
            dir.display()
        );
    }
    let layout = crate::config::FlowdLayout::user_from_process().expect("a user layout");
    for path in [
        &layout.config,
        &layout.policy,
        &layout.socket,
        &layout.log_root,
        &layout.durable_root,
    ] {
        assert!(path.starts_with(&home), "{}", path.display());
    }
    let root = crate::build_cleanup::default_worktrees_root().expect("a worktrees root");
    assert!(root.starts_with(&home), "{}", root.display());
}

/// The defeat run kept as a check: a flowd layout resolved with the real home
/// as `HOME` (and no XDG override), and the real worktrees root, both panic.
/// Pure path arithmetic — nothing is opened, created or listed.
pub fn assert_real_home_is_refused() {
    let real = PathBuf::from(std::env::var_os(REAL_HOME_ENV).expect(REAL_HOME_ENV));
    let layout = std::panic::catch_unwind(|| {
        crate::config::FlowdLayout::user(&crate::config::XdgEnv {
            config_home: None,
            runtime_dir: None,
            cache_home: None,
            state_home: None,
            home: Some(real.as_os_str()),
        })
    });
    assert!(
        layout.is_err(),
        "a flowd layout under the real home got through the guard"
    );
    for tree in GUARDED_UNDER_REAL_HOME {
        let path = real.join(tree).join("x");
        assert!(
            std::panic::catch_unwind(|| guard_path(&path)).is_err(),
            "{} got through the guard",
            path.display()
        );
    }
    guard_path(&scratch_home().join(".local/state/flowd/durable"));
}

/// Emit, in the calling test binary, the `.init_array` constructor that runs
/// [`install_scratch_home`] before `main`. Expanded in the binary itself
/// rather than defined here because a linker drops an unreferenced static from
/// a library archive.
#[macro_export]
macro_rules! scratch_home_ctor {
    () => {
        #[used]
        #[link_section = ".init_array"]
        static FORGE_SCRATCH_HOME_CTOR: extern "C" fn() = {
            extern "C" fn forge_scratch_home_ctor() {
                $crate::test_home::install_scratch_home();
            }
            forge_scratch_home_ctor
        };
    };
}

/// Set fixed environment variables in the calling test binary before `main`,
/// for a test whose subject reads the process environment itself (an
/// `env://` credential, a scrubbed API key).
///
/// `tests-never-mutate-process-env`: `std::env::set_var` once the harness has
/// started its threads is undefined behaviour — another thread's `getenv` can
/// read the environment block while it is reallocated, which is how a CI run
/// died with `realloc(): invalid next size`. An `.init_array` constructor runs
/// before any thread exists, so this is the second place the `clippy.toml`
/// ban is allowed. Use a variable no other test in the binary reads; a value
/// that must differ between tests goes to a child process through
/// `Command::env`, or through [`rerun_with_env`].
///
/// ```ignore
/// #[cfg(test)]
/// forge_core::pre_main_env!("MY_TEST_TOKEN" => "env-value");
/// ```
#[macro_export]
macro_rules! pre_main_env {
    ($($key:expr => $value:expr),+ $(,)?) => {
        const _: () = {
            #[used]
            #[link_section = ".init_array"]
            static FORGE_PRE_MAIN_ENV: extern "C" fn() = {
                #[allow(clippy::disallowed_methods)]
                extern "C" fn forge_pre_main_env() {
                    $( ::std::env::set_var($key, $value); )+
                }
                forge_pre_main_env
            };
        };
    };
}

/// Set in the child [`rerun_with_env`] starts, to the test it re-runs.
pub const RERUN_ENV: &str = "FORGE_TEST_RERUN";

/// Whether this process is the child [`rerun_with_env`] started for `test`.
pub fn is_rerun_of(test: &str) -> bool {
    std::env::var(RERUN_ENV).as_deref() == Ok(test)
}

/// Run `test` again, alone, in a child copy of this test binary with `envs`
/// set on the child only (`None` removes the variable from the child),
/// optionally in `cwd`; panic unless the child ran exactly that test and it
/// passed.
///
/// For a test whose subject inherits the process environment (git spawned by
/// a save, an agent's `run_ci`) and that needs a value the rest of the binary
/// must not see. The child branches on [`is_rerun_of`]. `test` is the path
/// libtest prints, without the crate name (`plan::tests::some_test`).
pub fn rerun_with_env(test: &str, envs: &[(&str, Option<&std::ffi::OsStr>)], cwd: Option<&Path>) {
    let exe = std::env::current_exe().expect("a test binary knows its own path");
    let mut command = std::process::Command::new(&exe);
    command
        .args([test, "--exact", "--test-threads", "1", "--nocapture"])
        .env(RERUN_ENV, test)
        .stdin(std::process::Stdio::null());
    for (key, value) in envs {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    // Never the inherited cwd: another test thread may have
    // `set_current_dir`'d this process into a scratch dir and deleted it,
    // and the child's `current_dir()` would then fail with NotFound. The test
    // binary's own directory always exists.
    let fallback = exe.parent().map(Path::to_path_buf);
    if let Some(cwd) = cwd.map(Path::to_path_buf).or(fallback) {
        command.current_dir(cwd);
    }
    let out = command
        .output()
        .expect("the test binary must be re-runnable");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("test result: ok. 1 passed"),
        "the re-run of {test} failed or ran nothing:\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_guarded_tree_is_refused_and_scratch_is_not() {
        let real = Path::new("/home/op");
        for tree in GUARDED_UNDER_REAL_HOME {
            let p = real.join(tree).join("durable");
            assert!(std::panic::catch_unwind(|| refuse_real_path(&p, real)).is_err());
        }
        refuse_real_path(Path::new("/home/op/tmp/other"), real);
        refuse_real_path(Path::new("/scratch/.local/state/flowd/durable"), real);
    }
}
