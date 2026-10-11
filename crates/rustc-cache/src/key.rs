//! The cache key: everything rustc reads, hashed.

use crate::args::Parsed;
use sha2::{Digest, Sha256};
use std::path::Path;

pub struct Hasher(Sha256);

impl Hasher {
    pub fn new() -> Self {
        let mut h = Sha256::new();
        h.update(b"forge-rustc-cache/key/v1");
        Hasher(h)
    }

    /// Length-prefixed, so two different field lists never collide.
    pub fn field(&mut self, tag: &str, bytes: &[u8]) {
        self.0.update((tag.len() as u64).to_le_bytes());
        self.0.update(tag.as_bytes());
        self.0.update((bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }

    pub fn finish(self) -> String {
        hex(&self.0.finalize())
    }
}

impl Default for Hasher {
    fn default() -> Self {
        Self::new()
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn file_digest(path: &Path) -> std::io::Result<String> {
    let mut h = Sha256::new();
    let mut f = std::fs::File::open(path)?;
    std::io::copy(&mut f, &mut h)?;
    Ok(hex(&h.finalize()))
}

/// Digest of a directory of native libraries: sorted names and contents.
pub fn dir_digest(dir: &Path) -> std::io::Result<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)?
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut h = Hasher::new();
    for n in names {
        h.field("name", n.as_bytes());
        h.field("digest", file_digest(&dir.join(&n))?.as_bytes());
    }
    Ok(h.finish())
}

/// The key for a parsed invocation. `Err` carries the passthrough reason.
pub fn compute(
    p: &Parsed,
    rustc_version: &str,
    cwd: &Path,
    inputs: &[String],
    env: &[String],
) -> Result<String, &'static str> {
    let mut h = Hasher::new();
    h.field("rustc", rustc_version.as_bytes());
    h.field("cwd", cwd.to_string_lossy().as_bytes());
    // The arguments, with every path that is not part of what the compiler
    // reads replaced by what it would read: the out-dir is dropped, an
    // extern is its artifact's content, a native search dir its contents,
    // `-L dependency=` dropped (reached only through the externs).
    let mut i = 0;
    while i < p.raw.len() {
        let a = p.raw[i].as_str();
        let next = p.raw.get(i + 1).map(String::as_str);
        match (a, next) {
            ("--out-dir", Some(_)) => {
                i += 2;
                continue;
            }
            (x, _) if x.starts_with("--out-dir=") => {
                i += 1;
                continue;
            }
            ("--extern", Some(v)) => {
                match v.split_once('=') {
                    Some((name, path)) => {
                        let d = file_digest(Path::new(path)).map_err(|_| "extern-unreadable")?;
                        h.field("extern", format!("{name}={d}").as_bytes());
                    }
                    None => h.field("extern", v.as_bytes()),
                }
                i += 2;
                continue;
            }
            ("-L", Some(v)) => {
                match v.split_once('=') {
                    Some(("dependency" | "crate" | "framework", _)) => {}
                    Some((kind @ ("native" | "all"), dir)) => {
                        let d = dir_digest(Path::new(dir)).unwrap_or_default();
                        h.field("native", format!("{kind}={d}").as_bytes());
                    }
                    Some(_) => return Err("unknown-search-kind"),
                    None => {
                        let d = dir_digest(Path::new(v)).unwrap_or_default();
                        h.field("native", format!("all={d}").as_bytes());
                    }
                }
                i += 2;
                continue;
            }
            _ => {}
        }
        h.field("arg", a.as_bytes());
        i += 1;
    }
    for path in inputs {
        let d = file_digest(Path::new(path)).map_err(|_| "input-unreadable")?;
        h.field("input", format!("{path}\0{d}").as_bytes());
    }
    for e in env {
        h.field("env", e.as_bytes());
    }
    Ok(h.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_are_length_prefixed_so_a_split_cannot_collide() {
        let mut a = Hasher::new();
        a.field("x", b"ab");
        a.field("y", b"c");
        let mut b = Hasher::new();
        b.field("x", b"a");
        b.field("y", b"bc");
        assert_ne!(a.finish(), b.finish());
    }

    #[test]
    fn a_file_digest_is_its_content_not_its_name_or_time() {
        let dir = std::env::temp_dir().join(format!("forge-rc-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a"), b"same").unwrap();
        std::fs::write(dir.join("b"), b"same").unwrap();
        assert_eq!(
            file_digest(&dir.join("a")).unwrap(),
            file_digest(&dir.join("b")).unwrap()
        );
        std::fs::write(dir.join("b"), b"diff").unwrap();
        assert_ne!(
            file_digest(&dir.join("a")).unwrap(),
            file_digest(&dir.join("b")).unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
