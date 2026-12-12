//! `superfield-shared-compile-cache`: host builds through the one store in
//! the user's XDG cache (docs/technical/rustc-cache.md).
//!
//! `forgectl cache enable` writes a managed `.cargo/config.toml` in each
//! superfield root. Cargo reads config from every ancestor of the directory
//! it runs in, so every worktree under a root compiles through the wrapper
//! with no environment to remember. Nothing is written outside `$HOME`, and
//! a config file this code did not write is never touched.

use std::path::{Path, PathBuf};

pub const STORE_DIR_NAME: &str = "forge-rustc-cache";
/// The first line of every config file this module writes, and the only
/// thing [`disable`] and a rewrite trust.
pub const MARKER: &str = "# forge-rustc-cache: managed by `forgectl cache enable`";

/// The user's store: `$XDG_CACHE_HOME/forge-rustc-cache`, or
/// `$HOME/.cache/forge-rustc-cache`. A relative `XDG_CACHE_HOME` is ignored,
/// as the XDG spec says.
pub fn default_store(home: &Path, xdg_cache_home: Option<&std::ffi::OsStr>) -> PathBuf {
    match xdg_cache_home.map(PathBuf::from) {
        Some(p) if p.is_absolute() => p.join(STORE_DIR_NAME),
        _ => home.join(".cache").join(STORE_DIR_NAME),
    }
}

/// The git common dir of the checkout at `dir` (`dir/.git` a directory, or a
/// worktree's `.git` file naming `<common>/worktrees/<name>`), canonical.
/// Read from the filesystem, no git process.
pub fn common_dir_of(dir: &Path) -> Option<PathBuf> {
    let dotgit = dir.join(".git");
    let meta = std::fs::symlink_metadata(&dotgit).ok()?;
    if meta.is_dir() {
        return dotgit.canonicalize().ok();
    }
    let text = std::fs::read_to_string(&dotgit).ok()?;
    let gitdir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    let gitdir = if gitdir.is_absolute() {
        gitdir
    } else {
        dir.join(gitdir)
    };
    let common = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(c) => {
            let c = PathBuf::from(c.trim());
            if c.is_absolute() {
                c
            } else {
                gitdir.join(c)
            }
        }
        Err(_) => gitdir.parent()?.parent()?.to_path_buf(),
    };
    common.canonicalize().ok()
}

/// The default root for the repo whose git common dir is `common`: its own
/// worktree folder `$HOME/tmp/superfield-worktrees/<repo>`, only. Never the
/// shared worktree parent (other projects build there), never a checkout
/// (see [`refuse_checkout`]).
pub fn default_roots(home: &Path, common: &Path) -> Vec<PathBuf> {
    common
        .parent()
        .and_then(Path::file_name)
        .map(|name| vec![home.join("tmp").join("superfield-worktrees").join(name)])
        .unwrap_or_default()
}

/// A checkout (any git working tree) is never a root, `--force` or not: an
/// untracked config there is invisible state, and the day the repo commits
/// its own `.cargo/config.toml`, `git pull` refuses to overwrite it.
pub fn refuse_checkout(root: &Path) -> Result<(), String> {
    if root.join(".git").exists() {
        return Err(format!(
            "refusing root {}: it is a git checkout, and `forgectl cache enable` never writes \
             into a checkout (an untracked .cargo/config.toml is invisible state that collides \
             with the repo's own the day it commits one). Name the folder holding this repo's \
             worktrees instead; --force covers foreign worktree folders, not checkouts",
            root.display()
        ));
    }
    Ok(())
}

/// `superfield-shared-compile-cache`: a root may hold only this repo: a
/// folder whose every entry is one of its worktrees. Anything
/// else is somebody else's project, whose builds a parent config would
/// silently route through this wrapper.
pub fn check_root(root: &Path, own_common: &Path) -> Result<(), String> {
    let own = own_common
        .canonicalize()
        .unwrap_or_else(|_| own_common.to_path_buf());
    let foreign = |what: &Path, why: &str| {
        Err(format!(
            "refusing root {}: {} {why}, so a config there would route builds that are not \
             this repo's through the wrapper; pass --root for this repo's own worktree folder, \
             or --force",
            root.display(),
            what.display()
        ))
    };
    let Ok(rd) = std::fs::read_dir(root) else {
        return Ok(()); // a folder that does not exist yet holds nothing
    };
    for e in rd.flatten() {
        let p = e.path();
        if e.file_name().to_string_lossy().starts_with('.') || !p.is_dir() {
            continue;
        }
        match common_dir_of(&p) {
            Some(c) if c == own => {}
            Some(_) => return foreign(&p, "is a different repository"),
            None => return foreign(&p, "is not a worktree of this repo"),
        }
    }
    Ok(())
}

pub fn config_path(root: &Path) -> PathBuf {
    root.join(".cargo").join("config.toml")
}

fn toml_string(p: &Path) -> String {
    let s = p.to_string_lossy();
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn render(wrapper: &Path, store: &Path) -> String {
    format!(
        "{MARKER}; `forgectl cache disable` removes it.\n\
         # Every cargo build under this directory compiles through one\n\
         # content-addressed store (docs/technical/rustc-cache.md in forgectl).\n\
         # One build without it: RUSTC_WRAPPER= cargo build\n\
         [build]\n\
         rustc-wrapper = {}\n\
         \n\
         [env]\n\
         FORGE_RUSTC_CACHE_DIR = {}\n",
        toml_string(wrapper),
        toml_string(store)
    )
}

fn inside(home: &Path, p: &Path) -> bool {
    p.is_absolute() && p.starts_with(home) && p != home
}

/// What `enable` did at one root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Written(PathBuf),
    Unchanged(PathBuf),
}

/// Write the managed config at every root. Refuses, writing nothing at any
/// root, when the wrapper is not an executable file, when a path is outside
/// `home`, or when a root already holds a config this code did not write.
pub fn enable(
    home: &Path,
    wrapper: &Path,
    store: &Path,
    roots: &[PathBuf],
    own_common: Option<&Path>,
    force: bool,
) -> Result<Vec<Outcome>, String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(wrapper).map_err(|e| {
        format!(
            "no forge-rustc-cache at {} ({e}); install it next to forgectl with \
             `cargo release-rustc-cache && scripts/install-release.sh`, or name one with --wrapper",
            wrapper.display()
        )
    })?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return Err(format!(
            "{} is not an executable file, so cargo could not run it as rustc-wrapper",
            wrapper.display()
        ));
    }
    if !inside(home, store) {
        return Err(format!(
            "refusing store {}: it must be inside $HOME ({})",
            store.display(),
            home.display()
        ));
    }
    for root in roots {
        if !inside(home, root) {
            return Err(format!(
                "refusing root {}: it must be inside $HOME ({})",
                root.display(),
                home.display()
            ));
        }
        refuse_checkout(root)?;
        if !force {
            let own = own_common.ok_or_else(|| {
                "not inside a git checkout, so no root can be shown to hold only this repo; \
                 run from the repo or pass --force"
                    .to_string()
            })?;
            check_root(root, own)?;
        }
        let path = config_path(root);
        if let Ok(text) = std::fs::read_to_string(&path) {
            if !text.starts_with(MARKER) {
                return Err(format!(
                    "{} exists and was not written by `forgectl cache enable`; \
                     add `build.rustc-wrapper = {}` and `[env] FORGE_RUSTC_CACHE_DIR = {}` \
                     to it yourself, or pass a different --root",
                    path.display(),
                    toml_string(wrapper),
                    toml_string(store)
                ));
            }
        }
    }
    std::fs::create_dir_all(store)
        .map_err(|e| format!("cannot create {}: {e}", store.display()))?;
    let text = render(wrapper, store);
    let mut done = Vec::new();
    for root in roots {
        let path = config_path(root);
        if std::fs::read_to_string(&path).is_ok_and(|t| t == text) {
            done.push(Outcome::Unchanged(path));
            continue;
        }
        let dir = path.parent().expect("config has a parent");
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let tmp = dir.join(format!(".config.toml.{}", std::process::id()));
        std::fs::write(&tmp, &text)
            .and_then(|()| std::fs::rename(&tmp, &path))
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        done.push(Outcome::Written(path));
    }
    Ok(done)
}

/// Remove the managed config at every root; a foreign file is left alone
/// and named. Returns the files removed.
pub fn disable(roots: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut removed, mut foreign) = (Vec::new(), Vec::new());
    for root in roots {
        let path = config_path(root);
        match std::fs::read_to_string(&path) {
            Ok(t) if t.starts_with(MARKER) => {
                if std::fs::remove_file(&path).is_ok() {
                    let _ = std::fs::remove_dir(path.parent().expect("parent"));
                    removed.push(path);
                }
            }
            Ok(_) => foreign.push(path),
            Err(_) => {}
        }
    }
    (removed, foreign)
}

/// The wrapper a managed config names, read back.
pub fn configured_wrapper(root: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(config_path(root)).ok()?;
    if !text.starts_with(MARKER) {
        return None;
    }
    let line = text.lines().find(|l| l.starts_with("rustc-wrapper = "))?;
    let v = line.strip_prefix("rustc-wrapper = ")?.trim();
    Some(PathBuf::from(v.trim_matches('"')))
}

/// `forgectl cache status`: one `key value` line each, then recent builds.
pub fn status(store: &Path, roots: &[PathBuf], recent: usize) -> String {
    let mut out = String::new();
    out.push_str(&format!("store {}\n", store.display()));
    for root in roots {
        let path = config_path(root);
        let state = match configured_wrapper(root) {
            Some(w) if w.is_file() => format!("enabled wrapper={}", w.display()),
            Some(w) => format!(
                "BROKEN wrapper={} is missing; cargo builds here fail until \
                 `forgectl cache enable` or `forgectl cache disable`",
                w.display()
            ),
            None if path.exists() => "foreign (not written by forgectl)".to_string(),
            None => "disabled".to_string(),
        };
        out.push_str(&format!("root {} {state}\n", root.display()));
    }
    let entries = crate::evict::entries(store);
    let bytes: u64 = entries.iter().map(|e| e.bytes).sum();
    out.push_str(&format!("entries {}\n", entries.len()));
    // `rustc-cache-writable-store-files-never-heal`: entries every restore
    // refuses until the next eviction pass removes them.
    let writable = entries.iter().filter(|e| e.writable).count();
    out.push_str(&format!("writable_entries {writable}\n"));
    out.push_str(&format!("store_bytes {bytes}\n"));
    out.push_str(&format!("budget_bytes {}\n", crate::evict::budget(store)));
    let mut log = std::fs::read_to_string(store.join("events.log.1")).unwrap_or_default();
    log.push_str(&std::fs::read_to_string(store.join("events.log")).unwrap_or_default());
    let all = crate::stats::counts(&log);
    out.push_str(&format!("hits {}\nmisses {}\n", all.hits, all.misses));
    for (kind, n) in &all.restore_failed {
        out.push_str(&format!("restore_failed {kind} {n}\n"));
    }
    let builds = crate::stats::builds(&log);
    for (id, c) in builds.iter().skip(builds.len().saturating_sub(recent)) {
        let passes: u64 = c.passthrough.values().sum();
        out.push_str(&format!(
            "build {id} hits {} misses {} passthrough {passes}\n",
            c.hits, c.misses
        ));
    }
    if std::env::var_os("CARGO_TARGET_DIR").is_some() {
        out.push_str(
            "warning CARGO_TARGET_DIR is set: worktrees sharing one target dir \
             serialize on cargo's lock; the store already shares what is worth sharing\n",
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("forge-rc-host-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn exe(p: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn xdg_cache_home_wins_when_absolute() {
        let home = Path::new("/h");
        assert_eq!(
            default_store(home, None),
            PathBuf::from("/h/.cache/forge-rustc-cache")
        );
        assert_eq!(
            default_store(home, Some("/x".as_ref())),
            PathBuf::from("/x/forge-rustc-cache")
        );
        assert_eq!(
            default_store(home, Some("rel".as_ref())),
            PathBuf::from("/h/.cache/forge-rustc-cache")
        );
    }

    #[test]
    fn enable_refuses_a_missing_wrapper_and_a_foreign_config_writing_nothing() {
        let home = scratch("refuse");
        let (store, a, b) = (home.join("c/s"), home.join("a"), home.join("b"));
        let err = enable(
            &home,
            &home.join("nope"),
            &store,
            std::slice::from_ref(&a),
            None,
            true,
        )
        .unwrap_err();
        assert!(err.contains("no forge-rustc-cache at"), "{err}");
        assert!(!config_path(&a).exists());

        let w = home.join("w");
        exe(&w);
        std::fs::create_dir_all(b.join(".cargo")).unwrap();
        std::fs::write(config_path(&b), "[build]\njobs = 2\n").unwrap();
        let err = enable(&home, &w, &store, &[a.clone(), b.clone()], None, true).unwrap_err();
        assert!(err.contains("was not written by"), "{err}");
        assert!(!config_path(&a).exists(), "a refusal writes no root");
        assert_eq!(
            std::fs::read_to_string(config_path(&b)).unwrap(),
            "[build]\njobs = 2\n"
        );

        let err = enable(
            &home,
            &w,
            Path::new("/elsewhere/s"),
            std::slice::from_ref(&a),
            None,
            true,
        )
        .unwrap_err();
        assert!(err.contains("inside $HOME"), "{err}");
        let _ = std::fs::remove_dir_all(&home);
    }

    fn git(dir: &Path, args: &[&str]) {
        let o = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }

    /// The decision of 2026-10-14: the shared worktree parent holds other
    /// people's projects, so only this repo's checkout and a folder of its
    /// own worktrees are roots; anything else is refused without --force.
    #[test]
    fn a_root_holding_another_project_is_refused_unless_forced() {
        let home = scratch("owner");
        let repo = home.join("superfield/ctl");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let mine = home.join("tmp/superfield-worktrees/ctl");
        std::fs::create_dir_all(&mine).unwrap();
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                mine.join("wt-a").to_str().unwrap(),
                "-b",
                "a",
            ],
        );
        let common = common_dir_of(&mine.join("wt-a")).expect("worktree common dir");
        assert_eq!(common, repo.join(".git").canonicalize().unwrap());
        assert_eq!(default_roots(&home, &common), vec![mine.clone()]);
        let shared = home.join("tmp/superfield-worktrees");
        let other = shared.join("robotmoney/wt-x");
        std::fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-q"]);
        let w = home.join("w");
        exe(&w);
        let store = home.join("c/s");

        enable(
            &home,
            &w,
            &store,
            std::slice::from_ref(&mine),
            Some(&common),
            false,
        )
        .expect("this repo's own worktree folder is allowed");
        // A checkout is refused even with --force: this repo's own, its
        // worktree, another repo.
        for root in [repo.clone(), mine.join("wt-a"), other.clone()] {
            for force in [false, true] {
                let err = enable(
                    &home,
                    &w,
                    &store,
                    std::slice::from_ref(&root),
                    Some(&common),
                    force,
                )
                .unwrap_err();
                assert!(
                    err.contains("is a git checkout"),
                    "{root:?} force={force}: {err}"
                );
                assert!(!config_path(&root).exists(), "a refusal writes nothing");
            }
        }
        for (root, why) in [
            (shared.clone(), "is not a worktree of this repo"),
            (shared.join("robotmoney"), "is a different repository"),
        ] {
            let err = enable(
                &home,
                &w,
                &store,
                std::slice::from_ref(&root),
                Some(&common),
                false,
            )
            .unwrap_err();
            assert!(
                err.contains(why) && err.contains("--force"),
                "{root:?}: {err}"
            );
            assert!(!config_path(&root).exists(), "a refusal writes nothing");
        }
        // A plain project folder (no git) beside our worktrees is foreign too.
        std::fs::create_dir_all(mine.join("smart-crm")).unwrap();
        let err = enable(
            &home,
            &w,
            &store,
            std::slice::from_ref(&mine),
            Some(&common),
            false,
        )
        .unwrap_err();
        assert!(err.contains("smart-crm"), "{err}");
        enable(
            &home,
            &w,
            &store,
            std::slice::from_ref(&shared),
            Some(&common),
            true,
        )
        .expect("--force overrides");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn enable_then_disable_round_trips_and_leaves_foreign_files() {
        let home = scratch("round");
        let (store, a) = (home.join("c/s"), home.join("a"));
        let w = home.join("w");
        exe(&w);
        let r = enable(&home, &w, &store, std::slice::from_ref(&a), None, true).unwrap();
        assert_eq!(r, vec![Outcome::Written(config_path(&a))]);
        assert_eq!(configured_wrapper(&a), Some(w.clone()));
        let r = enable(&home, &w, &store, std::slice::from_ref(&a), None, true).unwrap();
        assert_eq!(r, vec![Outcome::Unchanged(config_path(&a))]);
        assert!(status(&store, std::slice::from_ref(&a), 5).contains("enabled wrapper="));
        std::fs::remove_file(&w).unwrap();
        assert!(status(&store, std::slice::from_ref(&a), 5).contains("BROKEN"));
        let (removed, foreign) = disable(std::slice::from_ref(&a));
        assert_eq!((removed.len(), foreign.len()), (1, 0));
        assert!(!config_path(&a).exists());
        let _ = std::fs::remove_dir_all(&home);
    }
}
