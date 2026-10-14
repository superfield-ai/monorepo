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

/// The roots that get a config: superfield's worktree root and the
/// directory holding the current repo.
pub fn default_roots(home: &Path, repo_root: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = vec![home.join("tmp").join("superfield-worktrees")];
    if let Some(parent) = repo_root.and_then(Path::parent) {
        if parent != home && !roots.iter().any(|r| r == parent) {
            roots.push(parent.to_path_buf());
        }
    }
    roots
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
    out.push_str(&format!("store_bytes {bytes}\n"));
    out.push_str(&format!("budget_bytes {}\n", crate::evict::budget(store)));
    let mut log = std::fs::read_to_string(store.join("events.log.1")).unwrap_or_default();
    log.push_str(&std::fs::read_to_string(store.join("events.log")).unwrap_or_default());
    let all = crate::stats::counts(&log);
    out.push_str(&format!("hits {}\nmisses {}\n", all.hits, all.misses));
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
        let err = enable(&home, &home.join("nope"), &store, std::slice::from_ref(&a)).unwrap_err();
        assert!(err.contains("no forge-rustc-cache at"), "{err}");
        assert!(!config_path(&a).exists());

        let w = home.join("w");
        exe(&w);
        std::fs::create_dir_all(b.join(".cargo")).unwrap();
        std::fs::write(config_path(&b), "[build]\njobs = 2\n").unwrap();
        let err = enable(&home, &w, &store, &[a.clone(), b.clone()]).unwrap_err();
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
        )
        .unwrap_err();
        assert!(err.contains("inside $HOME"), "{err}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn enable_then_disable_round_trips_and_leaves_foreign_files() {
        let home = scratch("round");
        let (store, a) = (home.join("c/s"), home.join("a"));
        let w = home.join("w");
        exe(&w);
        let r = enable(&home, &w, &store, std::slice::from_ref(&a)).unwrap();
        assert_eq!(r, vec![Outcome::Written(config_path(&a))]);
        assert_eq!(configured_wrapper(&a), Some(w.clone()));
        let r = enable(&home, &w, &store, std::slice::from_ref(&a)).unwrap();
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
