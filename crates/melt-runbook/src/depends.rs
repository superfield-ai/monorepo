//! What a receipt depends on. A receipt holds only while the files it names are unchanged and its artifacts still exist.
//!
//! `MELT_DEPENDS_ON` lists `repo:glob` entries. `repo` names a checkout root the caller supplies, and `glob` selects files inside it.
//! The hash covers each matching file's relative path and content, sorted, so any change to a named file, or a file added or removed
//! under a pattern, changes it. A pattern that matches nothing is an error: a receipt that depends on nothing would never expire.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub enum DependsError {
    UnknownRepo(String),
    NothingMatches(String),
    Unreadable(String),
    /// A pattern or path that would leave its repo.
    Escapes(String),
}

impl std::fmt::Display for DependsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DependsError::UnknownRepo(r) => write!(f, "no checkout is configured for repo {r:?}"),
            DependsError::NothingMatches(p) => write!(
                f,
                "{p:?} matches no files, so the receipt would depend on nothing"
            ),
            DependsError::Unreadable(p) => write!(f, "cannot read {p}"),
            DependsError::Escapes(p) => write!(f, "{p:?} leaves its repo"),
        }
    }
}

impl std::error::Error for DependsError {}

fn glob_files(root: &Path, pattern: &str) -> Result<Vec<PathBuf>, DependsError> {
    if pattern.starts_with('/') || pattern.contains("..") {
        return Err(DependsError::Escapes(pattern.into()));
    }
    // In a glob, `dir/**` matches directories only. People mean "everything under dir", so a trailing `**` also selects the files.
    let pattern = if pattern == "**" || pattern.ends_with("/**") {
        format!("{pattern}/*")
    } else {
        pattern.to_string()
    };
    let full = format!(
        "{}/{pattern}",
        glob::Pattern::escape(&root.to_string_lossy())
    );
    let paths = glob::glob(&full).map_err(|_| DependsError::Escapes(pattern))?;
    let root = root
        .canonicalize()
        .map_err(|_| DependsError::Unreadable(root.display().to_string()))?;
    let mut out = Vec::new();
    for p in paths.flatten().filter(|p| p.is_file()) {
        // A symlink could point out of the repo. Resolve it and check.
        let real = p
            .canonicalize()
            .map_err(|_| DependsError::Unreadable(p.display().to_string()))?;
        if !real.starts_with(&root) {
            return Err(DependsError::Escapes(p.display().to_string()));
        }
        out.push(p);
    }
    Ok(out)
}

/// The dependency hash for `entries` (`repo:glob` strings), using `roots` to find each repo.
pub fn hash_depends(
    entries: &[&str],
    roots: &BTreeMap<String, PathBuf>,
) -> Result<String, DependsError> {
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for e in entries {
        let (repo, pattern) = e
            .split_once(':')
            .ok_or_else(|| DependsError::Escapes((*e).into()))?;
        let root = roots
            .get(repo)
            .ok_or_else(|| DependsError::UnknownRepo(repo.into()))?;
        let matched = glob_files(root, pattern)?;
        if matched.is_empty() {
            return Err(DependsError::NothingMatches((*e).into()));
        }
        for p in matched {
            let rel = p.strip_prefix(root).unwrap_or(&p).display().to_string();
            let content =
                fs::read(&p).map_err(|_| DependsError::Unreadable(p.display().to_string()))?;
            files.insert(format!("{repo}:{rel}"), content);
        }
    }
    let mut h = Sha256::new();
    for (name, content) in &files {
        h.update((name.len() as u64).to_be_bytes());
        h.update(name.as_bytes());
        h.update((content.len() as u64).to_be_bytes());
        h.update(Sha256::digest(content));
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Every artifact pattern still matches at least one existing file.
pub fn artifacts_present(patterns: &[&str]) -> bool {
    patterns.iter().all(|p| {
        glob::glob(p)
            .map(|it| it.flatten().any(|f| f.exists()))
            .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lab(tag: &str) -> (PathBuf, BTreeMap<String, PathBuf>) {
        let dir = std::env::temp_dir().join(format!("melt-depends-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("crates/deep/er")).unwrap();
        fs::write(dir.join("crates/a.rs"), "a").unwrap();
        fs::write(dir.join("crates/deep/er/b.rs"), "b").unwrap();
        fs::write(dir.join("Cargo.lock"), "lock").unwrap();
        let roots = BTreeMap::from([("app".to_string(), dir.clone())]);
        (dir, roots)
    }

    #[test]
    fn a_trailing_double_star_means_every_file_underneath() {
        let (dir, roots) = lab("star");
        let base = hash_depends(&["app:crates/**"], &roots).unwrap();
        fs::write(dir.join("crates/deep/er/b.rs"), "changed").unwrap();
        assert_ne!(
            hash_depends(&["app:crates/**"], &roots).unwrap(),
            base,
            "a change three directories down counts"
        );
        fs::write(dir.join("crates/deep/er/c.rs"), "new").unwrap();
        let with_new = hash_depends(&["app:crates/**"], &roots).unwrap();
        fs::remove_file(dir.join("crates/deep/er/c.rs")).unwrap();
        assert_ne!(
            hash_depends(&["app:crates/**"], &roots).unwrap(),
            with_new,
            "and so does a file appearing or disappearing"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn glob_metacharacters_in_checkout_path_are_literal() {
        let (dir, _) = lab("special");
        let special = dir.join("repo[1]");
        fs::create_dir_all(&special).unwrap();
        fs::write(special.join("Cargo.lock"), "lock").unwrap();
        let roots = BTreeMap::from([("app".to_string(), special)]);
        assert!(hash_depends(&["app:Cargo.lock"], &roots).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_hash_ignores_file_order_and_mtime_but_not_content_or_name() {
        let (dir, roots) = lab("hash");
        let one = hash_depends(&["app:crates/**", "app:Cargo.lock"], &roots).unwrap();
        let swapped = hash_depends(&["app:Cargo.lock", "app:crates/**"], &roots).unwrap();
        assert_eq!(one, swapped);
        let overlapping = hash_depends(
            &["app:crates/**", "app:crates/a.rs", "app:Cargo.lock"],
            &roots,
        )
        .unwrap();
        assert_eq!(one, overlapping, "a file named twice counts once");
        fs::rename(dir.join("crates/a.rs"), dir.join("crates/z.rs")).unwrap();
        assert_ne!(
            hash_depends(&["app:crates/**", "app:Cargo.lock"], &roots).unwrap(),
            one,
            "a rename is a change"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn nothing_matching_unknown_repos_and_escapes_are_errors() {
        let (dir, roots) = lab("errs");
        assert!(matches!(
            hash_depends(&["app:nothing/**"], &roots),
            Err(DependsError::NothingMatches(_))
        ));
        assert!(matches!(
            hash_depends(&["other:crates/**"], &roots),
            Err(DependsError::UnknownRepo(_))
        ));
        assert!(matches!(
            hash_depends(&["app:../etc/passwd"], &roots),
            Err(DependsError::Escapes(_))
        ));
        assert!(matches!(
            hash_depends(&["app:/etc/passwd"], &roots),
            Err(DependsError::Escapes(_))
        ));
        assert!(matches!(
            hash_depends(&["noscheme"], &roots),
            Err(DependsError::Escapes(_))
        ));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_symlink_out_of_the_repo_is_refused() {
        let (dir, roots) = lab("link");
        let outside =
            std::env::temp_dir().join(format!("melt-depends-outside-{}", std::process::id()));
        fs::write(&outside, "secret").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("crates/escape.rs")).unwrap();
        assert!(matches!(
            hash_depends(&["app:crates/**"], &roots),
            Err(DependsError::Escapes(_))
        ));
        let _ = fs::remove_file(outside);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn artifacts_must_match_existing_files() {
        let (dir, _) = lab("art");
        let f = dir.join("dump-2026.gpg");
        fs::write(&f, "x").unwrap();
        assert!(artifacts_present(&[&format!(
            "{}/dump-*.gpg",
            dir.display()
        )]));
        assert!(!artifacts_present(&[&format!(
            "{}/missing-*.gpg",
            dir.display()
        )]));
        assert!(
            !artifacts_present(&[
                &f.display().to_string(),
                &format!("{}/missing", dir.display())
            ]),
            "every pattern must match"
        );
        assert!(
            artifacts_present(&[]),
            "no artifacts declared means nothing to check"
        );
        let _ = fs::remove_dir_all(dir);
    }
}
