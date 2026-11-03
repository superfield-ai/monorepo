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
        match out_dir_value(e).and_then(|v| out_dir_field(v, inputs, rw)) {
            Some(f) => h.field("env-out-dir", f.as_bytes()),
            None => h.field("env", e.as_bytes()),
        }
    }
    Ok(h.finish())
}

/// `FORGE_RUSTC_CACHE_OUT_DIR=path` keys `OUT_DIR` by its path again, the way
/// this wrapper did before `ctl-rustc-cache-out-dir-content-key`.
pub const OUT_DIR_ENV: &str = "FORGE_RUSTC_CACHE_OUT_DIR";

fn out_dir_value(e: &str) -> Option<&str> {
    if std::env::var_os(OUT_DIR_ENV).is_some_and(|v| v == "path") {
        return None;
    }
    e.strip_prefix("OUT_DIR=")
}

/// The key field for `OUT_DIR=<value>` when its path may be left out, else
/// `None` (the raw `NAME=value` is keyed, so the crate misses on a new path).
///
/// The path may be left out only when all of these hold; any doubt is a miss:
/// 1. the value lies under the build directory, so `--remap-path-prefix`
///    already turns every path rustc embeds for it into `/forge/target/...`;
/// 2. the crate's own inputs name `OUT_DIR` at least once, and every
///    occurrence is `include!`, `include_str!` or `include_bytes!` of
///    `concat!(env!("OUT_DIR"), "literal")`, so the value locates a file and
///    never becomes data in the output (`env!("OUT_DIR").len()` would);
/// 3. the directory holds only regular files and directories, which are
///    hashed whole (names and bytes, unnormalised: a build script that
///    writes an absolute path into its output changes the hash and misses).
fn out_dir_field(value: &str, inputs: &[String], rw: &Rewrites) -> Option<String> {
    let token = rw.normalise(value);
    if !token.starts_with(crate::paths::TARGET) || token == value {
        return None;
    }
    let mut seen = false;
    for path in inputs {
        let bytes = std::fs::read(path).ok()?;
        match out_dir_uses(&bytes) {
            Uses::None => {}
            Uses::OnlyIncludes => seen = true,
            Uses::Other => return None,
        }
    }
    if !seen {
        return None;
    }
    let content = tree_digest(Path::new(value)).ok()?;
    Some(format!("{token}\0{content}"))
}

/// Sorted relative names and bytes of every file under `dir`; `Err` on a
/// symlink or any other non-regular entry.
pub fn tree_digest(dir: &Path) -> std::io::Result<String> {
    fn walk(dir: &Path, rel: &str, h: &mut Hasher) -> std::io::Result<()> {
        let mut names: Vec<_> = std::fs::read_dir(dir)?
            .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<Result<_, _>>()?;
        names.sort();
        for n in names {
            let path = dir.join(&n);
            let ty = std::fs::symlink_metadata(&path)?.file_type();
            let name = format!("{rel}/{n}");
            if ty.is_dir() {
                h.field("dir", name.as_bytes());
                walk(&path, &name, h)?;
            } else if ty.is_file() {
                h.field("file", name.as_bytes());
                h.field("digest", file_digest(&path)?.as_bytes());
            } else {
                return Err(std::io::Error::other("not a regular file"));
            }
        }
        Ok(())
    }
    let mut h = Hasher::new();
    walk(dir, "", &mut h)?;
    Ok(h.finish())
}

#[derive(Debug, PartialEq, Eq)]
enum Uses {
    None,
    OnlyIncludes,
    Other,
}

/// Classify every occurrence of `OUT_DIR` in one input file.
fn out_dir_uses(src: &[u8]) -> Uses {
    const NEEDLE: &[u8] = b"OUT_DIR";
    let mut found = false;
    let mut from = 0;
    while let Some(at) = src[from..].windows(NEEDLE.len()).position(|w| w == NEEDLE) {
        let at = from + at;
        from = at + NEEDLE.len();
        found = true;
        if !is_include_of_out_dir(src, at) {
            return Uses::Other;
        }
    }
    if found {
        Uses::OnlyIncludes
    } else {
        Uses::None
    }
}

fn skip_ws_back(s: &[u8], mut i: usize) -> usize {
    while i > 0 && s[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    i
}

fn skip_ws(s: &[u8], mut i: usize) -> usize {
    while i < s.len() && s[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Whether the `OUT_DIR` at `at` is exactly
/// `include*!(concat!(env!("OUT_DIR"), "literal"))`.
fn is_include_of_out_dir(s: &[u8], at: usize) -> bool {
    // Backwards: `"` before, then `env!(`, `concat!(`, `include*!(`.
    if at == 0 || s[at - 1] != b'"' {
        return false;
    }
    let mut i = skip_ws_back(s, at - 1);
    let step = |i: &mut usize, name: &[&[u8]]| -> bool {
        // expects `<ident>!(` ending at *i (after whitespace)
        if *i == 0 || s[*i - 1] != b'(' {
            return false;
        }
        let j = skip_ws_back(s, *i - 1);
        if j == 0 || s[j - 1] != b'!' {
            return false;
        }
        let k = skip_ws_back(s, j - 1);
        let mut st = k;
        while st > 0 && (s[st - 1].is_ascii_alphanumeric() || s[st - 1] == b'_') {
            st -= 1;
        }
        // The identifier must stand alone (no `::path` prefix, no longer name).
        if st > 0 && (s[st - 1] == b':' || s[st - 1] == b'.') {
            return false;
        }
        if !name.contains(&&s[st..k]) {
            return false;
        }
        *i = skip_ws_back(s, st);
        true
    };
    if !step(&mut i, &[b"env"]) {
        return false;
    }
    if !step(&mut i, &[b"concat"]) {
        return false;
    }
    if !step(&mut i, &[b"include", b"include_str", b"include_bytes"]) {
        return false;
    }
    // Forwards: `"` `)` `,` `"literal"` `)` `)`.
    let mut j = at + b"OUT_DIR".len();
    if s.get(j) != Some(&b'"') {
        return false;
    }
    j = skip_ws(s, j + 1);
    if s.get(j) != Some(&b')') {
        return false;
    }
    j = skip_ws(s, j + 1);
    if s.get(j) != Some(&b',') {
        return false;
    }
    j = skip_ws(s, j + 1);
    if s.get(j) != Some(&b'"') {
        return false;
    }
    j += 1;
    while j < s.len() && s[j] != b'"' {
        if s[j] == b'\\' {
            return false;
        }
        j += 1;
    }
    if j >= s.len() {
        return false;
    }
    j = skip_ws(s, j + 1);
    if s.get(j) != Some(&b')') {
        return false;
    }
    j = skip_ws(s, j + 1);
    s.get(j) == Some(&b')')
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

    const INCLUDE: &str = "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\n";

    /// A machine whose crate reads `OUT_DIR`, with a build-script output of
    /// `generated` there. Returns the key under that machine's own roots.
    fn out_dir_key(root: &Path, checkout: &str, source: &str, generated: &str) -> String {
        let m = machine(root, "cargo", checkout, source);
        let out = m.checkout.join("target/debug/build/dep-abc/out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("gen.rs"), generated).unwrap();
        out_dir_key_env(&m, &format!("OUT_DIR={}", out.display()))
    }

    fn out_dir_key_env(m: &Machine, env: &str) -> String {
        let crate::args::Verdict::Cacheable(p) = crate::args::parse(&m.args) else {
            panic!("not cacheable")
        };
        compute(
            &p,
            "rustc 1.99.1 (58cf8f9c3)",
            &m.dep,
            std::slice::from_ref(&m.input),
            &[env.to_string()],
            &m.rewrites(),
        )
        .expect("a key")
    }

    /// The same crate and the same build script output under two build
    /// directories is one key, and every change that matters is another.
    #[test]
    fn out_dir_is_keyed_by_content_so_a_second_worktree_hits() {
        let dir = std::env::temp_dir().join(format!("forge-rc-key-outdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let gen = "pub fn g() {}";
        let a = out_dir_key(&dir.join("a"), "wt/one", INCLUDE, gen);
        let b = out_dir_key(&dir.join("b"), "other/wt/two", INCLUDE, gen);
        assert_eq!(a, b, "same output under another build dir must hit");

        // Defeat: one changed byte of build script output.
        let c = out_dir_key(&dir.join("c"), "wt/three", INCLUDE, "pub fn h() {}");
        assert_ne!(a, c, "changed OUT_DIR content hit");

        // Defeat: an absolute path written into the output is not normalised.
        let p1 = out_dir_key(&dir.join("p1"), "wt/one", INCLUDE, "// /home/x/wt1");
        let p2 = out_dir_key(&dir.join("p2"), "wt/two", INCLUDE, "// /home/x/wt2");
        assert_ne!(p1, p2, "an embedded path in OUT_DIR content hit");

        // Defeat: an extra file in OUT_DIR changes the key.
        let m = machine(&dir.join("d"), "cargo", "wt/four", INCLUDE);
        let out = m.checkout.join("target/debug/build/dep-abc/out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("gen.rs"), gen).unwrap();
        let env = format!("OUT_DIR={}", out.display());
        let before = out_dir_key_env(&m, &env);
        std::fs::write(out.join("extra"), "x").unwrap();
        assert_ne!(before, out_dir_key_env(&m, &env), "an added file hit");

        // Defeat: another env var the crate reads still decides the key.
        let crate::args::Verdict::Cacheable(parsed) = crate::args::parse(&m.args) else {
            panic!()
        };
        let with = |extra: &str| {
            compute(
                &parsed,
                "rustc 1.99.1 (58cf8f9c3)",
                &m.dep,
                std::slice::from_ref(&m.input),
                &[env.clone(), extra.to_string()],
                &m.rewrites(),
            )
            .unwrap()
        };
        assert_ne!(with("FOO=1"), with("FOO=2"), "a changed env var hit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// When the OUT_DIR value could reach the output as data, or the path
    /// cannot be shown to be inside the build directory, the path stays in
    /// the key: a new location misses.
    #[test]
    fn out_dir_stays_path_keyed_when_the_value_could_be_data() {
        let dir = std::env::temp_dir().join(format!("forge-rc-key-outpath-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let gen = "pub fn g() {}";
        for source in [
            "pub const L: usize = env!(\"OUT_DIR\").len();\n",
            "pub const P: &str = env!(\"OUT_DIR\");\n",
            "pub const P: Option<&str> = option_env!(\"OUT_DIR\");\n",
            "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\npub const P: &str = env!(\"OUT_DIR\");\n",
            "include!(concat!(env!(\"OUT_DIR\"), \"/a\", \"b\"));\n",
            "// OUT_DIR is mentioned in a comment\n",
            "pub fn v() {}\n",
        ] {
            let a = out_dir_key(&dir.join("a"), "wt/one", source, gen);
            let b = out_dir_key(&dir.join("b"), "wt/two", source, gen);
            assert_ne!(a, b, "a path-dependent OUT_DIR hit for {source:?}");
        }
        // An OUT_DIR outside the build directory is never normalised.
        let m = machine(&dir.join("o"), "cargo", "wt/one", INCLUDE);
        let outside = dir.join("o/elsewhere/out");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("gen.rs"), gen).unwrap();
        let k1 = out_dir_key_env(&m, &format!("OUT_DIR={}", outside.display()));
        let outside2 = dir.join("o/elsewhere2/out");
        std::fs::create_dir_all(&outside2).unwrap();
        std::fs::write(outside2.join("gen.rs"), gen).unwrap();
        let k2 = out_dir_key_env(&m, &format!("OUT_DIR={}", outside2.display()));
        assert_ne!(k1, k2, "an OUT_DIR outside the build dir hit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_include_of_concat_env_out_dir_is_a_safe_use() {
        let ok = |s: &str| out_dir_uses(s.as_bytes());
        assert_eq!(ok("fn f() {}"), Uses::None);
        assert_eq!(
            ok("include!(concat!(env!(\"OUT_DIR\"), \"/p.rs\"));"),
            Uses::OnlyIncludes
        );
        assert_eq!(
            ok("include_str!( concat! (\n env!( \"OUT_DIR\" ) ,\n \"/p.txt\" ) )"),
            Uses::OnlyIncludes
        );
        assert_eq!(ok("env!(\"OUT_DIR\")"), Uses::Other);
        assert_eq!(ok("concat!(env!(\"OUT_DIR\"), \"/p\")"), Uses::Other);
        assert_eq!(ok("foo!(concat!(env!(\"OUT_DIR\"), \"/p\"))"), Uses::Other);
        assert_eq!(ok("x::env!(\"OUT_DIR\")"), Uses::Other);
        assert_eq!(ok("let OUT_DIR = 1;"), Uses::Other);
    }
}
