//! path_contain — the Rust counterpart of `server/path-contain.ts`'s shared
//! containment guard (chord/frames.md §10.5). Every filesystem boundary this
//! crate touches (seed-fixture loading for a `join`'s `seed`, and the static
//! `/chord/*` artifact route) resolves a client-supplied name through
//! [`contained_path`] before any read, refusing BOTH independent escapes
//! frames.md §10.5 requires:
//!
//! 1. **Logical traversal** — a `..` segment or absolute path that resolves
//!    outside the base dir.
//! 2. **Symlink escape** — a path (or its deepest existing in-sandbox
//!    ancestor) whose real path escapes the base dir.
//!
//! This is a from-scratch Rust reimplementation (chord-server-rs shares zero
//! code with the TS tree, `tests/no_shared_code.rs`) that reproduces the same
//! two-escape defense described in `server/path-contain.ts`, not a port of
//! its source.

use std::path::{Component, Path, PathBuf};

// SCOUT(chord-rs-schema-gate-frame-limits-and-one-contract) EDIT: decision pending: a seed name such as `a/../../b`
// resolves to `a/b` here but to `b` in studio/server/path-contain.ts (SUITE-12 item 3); pin the reference behaviour
// with a shared vector or drop the byte-compatibility claim in chord/frames.md.
/// Neutralize a request sub-path / bare name into a path that can only ever
/// be joined *inside* a base dir: drop any `..`/root/prefix components,
/// keeping only normal segments. Returns an empty PathBuf when nothing
/// contained remains (the input was entirely a traversal escape, empty, or
/// only separators) — mirrors `sanitizeRelative`'s "within-root miss" result.
pub fn sanitize_relative(requested: &str) -> PathBuf {
    if requested.is_empty() {
        return PathBuf::new();
    }
    let mut out = PathBuf::new();
    for component in Path::new(requested).components() {
        match component {
            Component::Normal(part) => out.push(part),
            // ParentDir / RootDir / Prefix / CurDir are all stripped — a
            // leading `..`/absolute request neutralizes to "nothing usable",
            // matching the TS reader-mode behaviour (never a writer's strict
            // refusal at this layer; strict refusal is a caller concern, and
            // this crate's callers are all readers).
            Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_)
            | Component::CurDir => {}
        }
    }
    out
}

/// Resolve `requested` (a URL sub-path or a bare fixture name) against
/// `base_dir` and return the absolute path to use — guaranteed to stay
/// inside `base_dir` — or `None` if it escapes either defense.
pub fn contained_path(base_dir: &Path, requested: &str) -> Option<PathBuf> {
    if requested.is_empty() {
        return None;
    }
    let rel = sanitize_relative(requested);
    if rel.as_os_str().is_empty() {
        return None;
    }
    let abs = base_dir.join(&rel);

    // (1) Logical containment: the joined path must stay within base_dir.
    // Because `rel` was built purely from Normal components, `abs` cannot
    // escape base_dir at this point — this check is defensive/documentary.
    if !abs.starts_with(base_dir) {
        return None;
    }

    // (2) Symlink defense.
    realpath_contained(&abs, base_dir)
}

/// Resolve the real path of `abs` (or its deepest existing ancestor, never
/// above `base_dir`) and require it to stay within the real `base_dir`.
/// Returns the target's real path if it exists, the logical `abs` if it does
/// not (its in-sandbox ancestors validated), or `None` on a symlink escape.
fn realpath_contained(abs: &Path, base_dir: &Path) -> Option<PathBuf> {
    let real_base = std::fs::canonicalize(base_dir).unwrap_or_else(|_| base_dir.to_path_buf());

    let mut ancestor: &Path = abs;
    loop {
        if ancestor == base_dir || ancestor == real_base {
            break;
        }
        if !ancestor.starts_with(base_dir) {
            break;
        }
        if let Ok(real) = std::fs::canonicalize(ancestor) {
            if !real.starts_with(&real_base) {
                return None; // symlink escape
            }
            break; // deepest existing in-sandbox ancestor is contained
        }
        match ancestor.parent() {
            Some(parent) if parent != ancestor => ancestor = parent,
            _ => break,
        }
    }

    match std::fs::canonicalize(abs) {
        Ok(real_target) => Some(real_target),
        Err(_) => Some(abs.to_path_buf()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "chord-server-rs-path-contain-test-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn plain_name_resolves_inside_base_dir() {
        let base = tmp_dir("plain");
        fs::write(base.join("baseline.json"), "{}").unwrap();
        let resolved = contained_path(&base, "baseline.json").expect("should resolve");
        assert!(resolved.starts_with(fs::canonicalize(&base).unwrap()));
    }

    #[test]
    fn dotdot_traversal_is_refused() {
        let base = tmp_dir("traversal");
        let escape = base.parent().unwrap().join("secret.json");
        fs::write(&escape, "{}").unwrap();
        // `../secret.json` neutralizes to `secret.json`, which does not exist
        // inside base — still contained (a within-root miss), never the
        // escape target.
        let resolved = contained_path(&base, "../secret.json").expect("neutralized, not escaped");
        assert!(resolved.starts_with(&base) || resolved == base.join("secret.json"));
        assert_ne!(resolved, escape);
    }

    #[test]
    fn absolute_path_traversal_is_refused() {
        let base = tmp_dir("absolute");
        let escape = base.parent().unwrap().join("secret2.json");
        fs::write(&escape, "{}").unwrap();
        let resolved = contained_path(&base, "/etc/passwd").expect("neutralized, not escaped");
        assert_ne!(resolved, PathBuf::from("/etc/passwd"));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_refused() {
        let base = tmp_dir("symlink");
        let outside = tmp_dir("symlink-outside");
        fs::write(outside.join("secret.json"), "{\"hostile\": true}").unwrap();
        symlink(outside.join("secret.json"), base.join("link.json")).unwrap();
        assert!(contained_path(&base, "link.json").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_but_contained_file_resolves() {
        let base = tmp_dir("symlink-ok");
        fs::write(base.join("real.json"), "{}").unwrap();
        symlink(base.join("real.json"), base.join("alias.json")).unwrap();
        let resolved =
            contained_path(&base, "alias.json").expect("contained symlink should resolve");
        assert_eq!(resolved, fs::canonicalize(base.join("real.json")).unwrap());
    }
}
