//! Path policy: normalization, root confinement, symlink checks and secret
//! globs. Everything here is pure and deterministic.

use std::fmt;
#[cfg(feature = "harness")]
use std::path::Path;

/// Why a path was refused before any bytes were read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathDenied {
    Empty,
    Absolute,
    Traversal,
    Symlink { component: String },
    EscapesRoot,
}

impl fmt::Display for PathDenied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathDenied::Empty => write!(f, "empty path"),
            PathDenied::Absolute => write!(f, "absolute path"),
            PathDenied::Traversal => write!(f, "parent traversal (..)"),
            PathDenied::Symlink { component } => write!(f, "symlink at {component}"),
            PathDenied::EscapesRoot => write!(f, "resolves outside the source root"),
        }
    }
}

/// Well-known secret locations excluded at source. Patterns without `/`
/// match the file name; patterns with `/` match the whole relative path.
pub fn default_secret_globs() -> Vec<&'static str> {
    vec![
        ".env",
        ".env.*",
        "*.pem",
        "*.key",
        "*.p12",
        "*.pfx",
        "*.jks",
        "*.keystore",
        "id_*",
        "*.secret",
        "secrets.*",
        ".netrc",
        ".npmrc",
        ".pypirc",
        ".git-credentials",
        "credentials",
        "credentials.*",
        "**/.ssh/**",
        "**/.aws/**",
        "**/.gnupg/**",
    ]
}

/// Normalize a caller-supplied relative path to `a/b/c` form. Rejects
/// absolute paths, `..` components and empty paths. `.` components are
/// dropped. Backslashes are treated as separators so Windows-style input
/// cannot smuggle a traversal.
pub fn normalize(path: &str) -> Result<String, PathDenied> {
    let unified = path.replace('\\', "/");
    if unified.starts_with('/') || looks_like_drive(&unified) {
        return Err(PathDenied::Absolute);
    }
    let mut parts = Vec::new();
    for part in unified.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(PathDenied::Traversal),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(PathDenied::Empty);
    }
    Ok(parts.join("/"))
}

fn looks_like_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// True when `normalized` sits at or under one of `roots`. Roots are
/// normalized the same way; an empty or `.` root allows everything.
pub fn within_roots(normalized: &str, roots: &[String]) -> bool {
    roots.iter().any(|root| {
        let root = root.replace('\\', "/");
        let root = root.trim_matches('/');
        if root.is_empty() || root == "." {
            return true;
        }
        normalized == root || normalized.starts_with(&format!("{root}/"))
    })
}

/// First secret glob matching the path, if any.
pub fn secret_match<'a>(normalized: &str, globs: &'a [String]) -> Option<&'a str> {
    globs
        .iter()
        .map(String::as_str)
        .find(|glob| glob_matches(glob, normalized))
}

/// Minimal glob: `*` matches within one component, `**` matches across
/// components, `?` matches one character. A pattern without `/` is matched
/// against the final path component only.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let pattern = pattern.replace('\\', "/");
    if pattern.contains('/') {
        let pat: Vec<&str> = pattern.split('/').filter(|p| !p.is_empty()).collect();
        let segs: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        segments_match(&pat, &segs)
    } else {
        let name = path.rsplit('/').next().unwrap_or(path);
        component_match(pattern.as_bytes(), name.as_bytes())
    }
}

fn segments_match(pat: &[&str], segs: &[&str]) -> bool {
    match pat.split_first() {
        None => segs.is_empty(),
        Some((&"**", rest)) => (0..=segs.len()).any(|skip| segments_match(rest, &segs[skip..])),
        Some((first, rest)) => match segs.split_first() {
            Some((seg, seg_rest)) => {
                component_match(first.as_bytes(), seg.as_bytes()) && segments_match(rest, seg_rest)
            }
            None => false,
        },
    }
}

fn component_match(pat: &[u8], text: &[u8]) -> bool {
    match pat.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|skip| component_match(rest, &text[skip..])),
        Some((b'?', rest)) => !text.is_empty() && component_match(rest, &text[1..]),
        Some((ch, rest)) => text.first() == Some(ch) && component_match(rest, &text[1..]),
    }
}

/// Deny any path whose components include a symlink, or whose canonical
/// location is outside the canonical root. `root` must already be canonical. Only the working-tree
/// reader calls it, so it is behind the `harness` feature with that reader.
#[cfg(feature = "harness")]
pub fn check_on_disk(root: &Path, normalized: &str) -> Result<(), PathDenied> {
    let mut cursor = root.to_path_buf();
    for component in normalized.split('/') {
        cursor.push(component);
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(PathDenied::Symlink {
                    component: component.to_string(),
                })
            }
            Ok(_) => {}
            // A missing path is reported as missing by the reader, not as
            // an escape.
            Err(_) => return Ok(()),
        }
    }
    match std::fs::canonicalize(&cursor) {
        Ok(real) if real.starts_with(root) => Ok(()),
        Ok(_) => Err(PathDenied::EscapesRoot),
        Err(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_cover_well_known_secrets() {
        let globs: Vec<String> = default_secret_globs()
            .into_iter()
            .map(String::from)
            .collect();
        for path in [
            ".env",
            "config/.env.local",
            "certs/server.pem",
            "home/.ssh/id_rsa",
            "keys/id_ed25519.pub",
            "deploy/private.key",
            ".netrc",
            "a/b/.aws/credentials",
        ] {
            assert!(secret_match(path, &globs).is_some(), "{path} should match");
        }
        for path in ["src/main.rs", "AGENTS.md", "environment.md", "keyboard.rs"] {
            assert!(
                secret_match(path, &globs).is_none(),
                "{path} should not match"
            );
        }
    }

    #[test]
    fn normalize_rejects_escapes() {
        assert_eq!(normalize("../x"), Err(PathDenied::Traversal));
        assert_eq!(normalize("a/../../x"), Err(PathDenied::Traversal));
        assert_eq!(normalize("/etc/passwd"), Err(PathDenied::Absolute));
        assert_eq!(normalize("C:\\x"), Err(PathDenied::Absolute));
        assert_eq!(normalize("./a//b/./c"), Ok("a/b/c".to_string()));
        assert_eq!(normalize("."), Err(PathDenied::Empty));
    }

    #[test]
    fn roots_confine_prefixes_by_component() {
        let roots = vec!["src".to_string()];
        assert!(within_roots("src/main.rs", &roots));
        assert!(!within_roots("srcx/main.rs", &roots));
        assert!(within_roots("anything", &[".".to_string()]));
    }
}
