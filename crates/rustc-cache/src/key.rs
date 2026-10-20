//! The cache key: everything rustc reads, hashed.

use crate::args::Parsed;
use crate::paths::Rewrites;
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
///
/// `rw` normalises every path the key would otherwise pin to one machine
/// (`ci-host-store-keys-match-paths`): the working directory, the arguments
/// and the input paths. An empty [`Rewrites`] keys the raw paths, exactly as
/// this function did before normalisation existed.
pub fn compute(
    p: &Parsed,
    rustc_version: &str,
    cwd: &Path,
    inputs: &[String],
    env: &[String],
    rw: &Rewrites,
) -> Result<String, &'static str> {
    let mut h = Hasher::new();
    h.field("rustc", rustc_version.as_bytes());
    if !rw.is_empty() {
        h.field("paths", crate::paths::RULES.as_bytes());
    }
    h.field("cwd", rw.normalise(&cwd.to_string_lossy()).as_bytes());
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
            // `--env-set NAME=value` reaches the output as a literal
            // through `env!`, so where it points is part of what rustc
            // emits, not merely where this build stands.
            ("--env-set", Some(v)) => {
                h.field("arg", a.as_bytes());
                h.field("arg", v.as_bytes());
                i += 2;
                continue;
            }
            (x, _) if x.starts_with("--env-set=") => {
                h.field("arg", a.as_bytes());
                i += 1;
                continue;
            }
            _ => {}
        }
        h.field("arg", rw.normalise(a).as_bytes());
        i += 1;
    }
    for path in inputs {
        let d = file_digest(Path::new(path)).map_err(|_| "input-unreadable")?;
        h.field("input", format!("{}\0{d}", rw.normalise(path)).as_bytes());
    }
    // The environment a compilation read is left raw for the same reason as
    // `--env-set`: its value is what `env!` puts in the output.
    for e in env {
        h.field("env", e.as_bytes());
    }
    Ok(h.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Roots;
    use std::path::PathBuf;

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

    /// One machine's layout: a cargo home holding `dep 1.0`, a checkout and
    /// a build directory under it, with the arguments cargo gives rustc to
    /// compile that dependency.
    struct Machine {
        cargo_home: PathBuf,
        checkout: PathBuf,
        dep: PathBuf,
        input: String,
        args: Vec<std::ffi::OsString>,
    }

    fn machine(root: &Path, cargo_home: &str, checkout: &str, source: &str) -> Machine {
        let cargo_home = root.join(cargo_home);
        let checkout = root.join(checkout);
        let dep = cargo_home.join("registry/src/index.crates.io-1/dep-1.0.0");
        let out_dir = checkout.join("target/debug/deps");
        std::fs::create_dir_all(dep.join("src")).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(dep.join("src/lib.rs"), source).unwrap();
        // An upstream artifact: the key takes its content, never its path.
        let rlib = out_dir.join("libother-1.rlib");
        std::fs::write(&rlib, b"other").unwrap();
        let input = dep.join("src/lib.rs").display().to_string();
        let args = [
            "--crate-name",
            "dep",
            "--edition=2021",
            &input,
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "extra-filename=-1",
            "-C",
            "metadata=1",
            "--out-dir",
            &out_dir.display().to_string(),
            "-L",
            &format!("dependency={}", out_dir.display()),
            "--extern",
            &format!("other={}", rlib.display()),
        ]
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
        Machine {
            cargo_home,
            checkout,
            dep,
            input,
            args,
        }
    }

    impl Machine {
        fn rewrites(&self) -> crate::paths::Rewrites {
            crate::paths::Rewrites::detect(
                &self.dep,
                &self.checkout.join("target/debug/deps"),
                &self.input,
                &Roots {
                    cargo_home: Some(self.cargo_home.clone()),
                    home: Some(self.checkout.clone()),
                    target_dir: Some(self.checkout.join("target")),
                },
            )
        }

        fn key(&self, rw: &crate::paths::Rewrites) -> String {
            let crate::args::Verdict::Cacheable(p) = crate::args::parse(&self.args) else {
                panic!("not cacheable")
            };
            compute(
                &p,
                "rustc 1.99.1 (58cf8f9c3)",
                &self.dep,
                std::slice::from_ref(&self.input),
                &[],
                rw,
            )
            .expect("a key")
        }
    }

    /// `ci-host-store-keys-match-paths`: the same dependency, same content,
    /// same compiler, under a host cargo home and an image's own — one key.
    /// Without the normalisation the two keys differ, which is the gap
    /// measured on 2026-10-20.
    #[test]
    fn the_same_compile_under_two_cargo_homes_and_checkouts_is_one_key() {
        let dir = std::env::temp_dir().join(format!("forge-rc-key-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let host = machine(
            &dir.join("host"),
            "home/u/.cargo",
            "home/u/wt/repo",
            "pub fn v() {}",
        );
        let ci = machine(
            &dir.join("ci"),
            "usr/local/cargo",
            "workspace",
            "pub fn v() {}",
        );
        assert_eq!(
            host.key(&host.rewrites()),
            ci.key(&ci.rewrites()),
            "a host build and its CI run must share the entry"
        );
        let raw = crate::paths::Rewrites::default();
        assert_ne!(
            host.key(&raw),
            ci.key(&raw),
            "without normalisation the paths are in the key, so nothing is shared"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Normalising paths never merges keys for different inputs: the source,
    /// the arguments and the compiler each still decide the key.
    #[test]
    fn a_changed_source_flag_or_compiler_still_misses_under_normalised_paths() {
        let dir = std::env::temp_dir().join(format!("forge-rc-key-defeat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let host = machine(
            &dir.join("host"),
            "home/u/.cargo",
            "home/u/wt/repo",
            "pub fn v() {}",
        );
        let key = host.key(&host.rewrites());

        // One byte of the dependency's source.
        let other = machine(
            &dir.join("ci"),
            "usr/local/cargo",
            "workspace",
            "pub fn w() {}",
        );
        assert_ne!(key, other.key(&other.rewrites()), "a changed source hit");

        // A different compiler.
        let same = machine(
            &dir.join("ci2"),
            "usr/local/cargo",
            "workspace",
            "pub fn v() {}",
        );
        let p = match crate::args::parse(&same.args) {
            crate::args::Verdict::Cacheable(p) => p,
            v => panic!("{v:?}"),
        };
        let rw = same.rewrites();
        assert_ne!(
            key,
            compute(
                &p,
                "rustc 1.98.0 (deadbeef)",
                &same.dep,
                std::slice::from_ref(&same.input),
                &[],
                &rw
            )
            .unwrap(),
            "a different rustc hit"
        );
        // A different flag, and an upstream artifact whose content differs.
        let mut flagged = same.args.clone();
        flagged.push("-Cdebuginfo=0".into());
        let p = match crate::args::parse(&flagged) {
            crate::args::Verdict::Cacheable(p) => p,
            v => panic!("{v:?}"),
        };
        assert_ne!(
            key,
            compute(
                &p,
                "rustc 1.99.1 (58cf8f9c3)",
                &same.dep,
                std::slice::from_ref(&same.input),
                &[],
                &rw
            )
            .unwrap(),
            "a changed flag hit"
        );
        std::fs::write(
            same.checkout.join("target/debug/deps/libother-1.rlib"),
            b"changed",
        )
        .unwrap();
        assert_ne!(key, same.key(&rw), "a changed extern hit");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
