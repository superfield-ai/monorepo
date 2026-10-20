//! `ci-host-store-keys-match-paths`: one compile keyed the same wherever
//! CARGO_HOME, the checkout and the build directory sit.
//!
//! Measured 2026-10-20 (`ci-host-store-hits-proven`): a CI run reading the
//! host's store restored only the dependencies whose absolute path was the
//! same on both sides. Registry crates live under `~/.cargo` on the host and
//! under the image's own CARGO_HOME in CI; a workspace member compiles with
//! the checkout as rustc's working directory on the host and `/workspace` in
//! CI. Every one of those keys differed, so almost nothing a host build
//! compiled was reused.
//!
//! A key may not depend on *where* those roots sit; it must still depend on
//! everything rustc reads. So each root gets a token that stands for it in
//! the key, and the same substitution goes to rustc as a
//! `--remap-path-prefix`. That second half is what keeps the output correct
//! for whichever side restores it: the paths rustc embeds in debuginfo and
//! in `file!()` become the tokens — identical on both sides — instead of one
//! machine's absolute paths. Measured 2026-10-20: with the mappings, one
//! fixture's `libitoa` and its workspace library are byte-identical across
//! two CARGO_HOMEs and two checkout paths; without them both differ.
//!
//! What is deliberately *not* normalised is the value of an environment
//! variable the compilation read (`depinfo`'s `env-dep` lines) and of
//! `--env-set`: those reach the output as literals through `env!`, so a key
//! that ignored where they point would hand the restoring side the other
//! side's path. Such a crate keeps a path-dependent key and simply misses.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Stands for CARGO_HOME: where cargo unpacks dependency sources.
pub const CARGO: &str = "/forge/cargo";
/// Stands for rustc's working directory, which cargo sets to the workspace
/// root for a workspace member.
pub const WORKSPACE: &str = "/forge/workspace";
/// Stands for the build directory (`CARGO_TARGET_DIR`), which holds the
/// sources build scripts generate.
pub const TARGET: &str = "/forge/target";

/// `FORGE_RUSTC_CACHE_REMAP=0` keeps the raw paths: keys exactly as this
/// wrapper computed them before normalisation existed, and not one argument
/// added to rustc.
pub const REMAP_ENV: &str = "FORGE_RUSTC_CACHE_REMAP";

/// Hashed into every key the rules apply to, so a wrapper with one set of
/// rules never reads an entry keyed under another. Bump it when the rules
/// change; `FORGE_RUSTC_CACHE_REMAP=0` keys carry no such field at all.
pub const RULES: &str = "cargo-home,target-dir,cwd/v1";

/// Whether paths are normalised at all.
pub fn enabled() -> bool {
    std::env::var_os(REMAP_ENV).is_none_or(|v| v != "0")
}

/// The roots the environment names, as opposed to the ones an invocation's
/// own paths reveal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Roots {
    pub cargo_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub target_dir: Option<PathBuf>,
}

impl Roots {
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var_os(k).map(PathBuf::from);
        Roots {
            cargo_home: var("CARGO_HOME"),
            home: var("HOME"),
            target_dir: var("CARGO_TARGET_DIR"),
        }
    }
}

/// The prefix substitutions for one invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rewrites {
    /// Real prefix to token, longest prefix first: what the key hashes and
    /// what rustc is told.
    rules: Vec<(String, &'static str)>,
    /// Token to the prefix *this* side uses for it, one entry per token, in
    /// the order the roots were detected rather than by length — the root an
    /// invocation's own paths revealed is the one a restored file belongs to.
    back: Vec<(&'static str, String)>,
}

impl Rewrites {
    /// The rules for one invocation: every root it could name.
    pub fn detect(cwd: &Path, out_dir: &Path, input: &str, roots: &Roots) -> Rewrites {
        let cwd_text = cwd.to_string_lossy().into_owned();
        let mut rules: Vec<(String, &'static str)> = Vec::new();
        // The dependency sources: what this invocation's own paths say
        // CARGO_HOME is, then what the environment says, then the default.
        add(&mut rules, cargo_home_of(&cwd_text), CARGO);
        add(&mut rules, cargo_home_of(input), CARGO);
        add(&mut rules, roots.cargo_home.as_deref(), CARGO);
        add(
            &mut rules,
            roots.home.as_ref().map(|h| h.join(".cargo")).as_deref(),
            CARGO,
        );
        // The build directory: a generated source under `OUT_DIR` is an
        // input like any other, and `--out-dir` sits two levels below it.
        add(&mut rules, roots.target_dir.as_deref(), TARGET);
        add(&mut rules, out_dir.parent().and_then(Path::parent), TARGET);
        // The checkout: rustc's working directory, unless that is inside a
        // root already named — a registry crate compiles with its own
        // directory under CARGO_HOME as cwd.
        if !rules.iter().any(|(p, _)| under(&cwd_text, p)) {
            add(&mut rules, Some(cwd), WORKSPACE);
        }
        let mut back: Vec<(&'static str, String)> = Vec::new();
        for (from, to) in &rules {
            if !back.iter().any(|(t, _)| t == to) {
                back.push((to, from.clone()));
            }
        }
        // Longest root first, so the build directory inside a checkout is
        // rewritten before the checkout itself.
        rules.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        Rewrites { rules, back }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Every known root in `text` replaced by its token.
    pub fn normalise(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (from, to) in &self.rules {
            if out.contains(from.as_str()) {
                out = out.replace(from.as_str(), to);
            }
        }
        out
    }

    /// The reverse: a stored path turned into this side's own, for the files
    /// and the diagnostics a restore hands back to cargo.
    pub fn localise(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (token, to) in &self.back {
            if out.contains(token) {
                out = out.replace(token, to.as_str());
            }
        }
        out
    }

    /// The arguments that make rustc embed the tokens the key is computed
    /// with. rustc applies the *last* matching mapping, so the most specific
    /// root goes last.
    pub fn remap_args(&self) -> Vec<OsString> {
        self.rules
            .iter()
            .rev()
            .map(|(from, to)| OsString::from(format!("--remap-path-prefix={from}={to}")))
            .collect()
    }

    /// The rules, longest root first. For tests and `cache status`.
    pub fn rules(&self) -> &[(String, &'static str)] {
        &self.rules
    }
}

fn add(rules: &mut Vec<(String, &'static str)>, root: Option<&Path>, token: &'static str) {
    let Some(text) = root.and_then(Path::to_str) else {
        return;
    };
    let text = text.trim_end_matches('/');
    // A relative root would match everywhere, and `/` is every path's
    // prefix: neither says where anything sits.
    if !text.starts_with('/') || text.len() < 2 {
        return;
    }
    if rules.iter().any(|(p, _)| p == text) {
        return;
    }
    rules.push((text.to_string(), token));
}

/// `text` is `prefix` or sits inside it.
fn under(text: &str, prefix: &str) -> bool {
    text == prefix || text.starts_with(&format!("{prefix}/"))
}

/// The CARGO_HOME a cargo-managed source path sits under: these are the only
/// layouts cargo unpacks dependency sources into, so the path itself says
/// where that root is without asking the environment. The shortest answer
/// wins, for a vendored tree that sits inside another cargo home.
fn cargo_home_of(path: &str) -> Option<&Path> {
    [
        "/registry/src/",
        "/registry/cache/",
        "/registry/index/",
        "/git/checkouts/",
        "/git/db/",
    ]
    .iter()
    .filter_map(|m| path.find(m).map(|i| &path[..i]))
    .min_by_key(|p| p.len())
    .map(Path::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(cargo: &str, home: &str, target: Option<&str>) -> Roots {
        Roots {
            cargo_home: Some(PathBuf::from(cargo)),
            home: Some(PathBuf::from(home)),
            target_dir: target.map(PathBuf::from),
        }
    }

    /// The host and the image: a registry crate's own directory is its cwd,
    /// and the one under `~/.cargo` keys exactly like the one under the
    /// image's cargo home.
    #[test]
    fn a_registry_crate_keys_the_same_under_two_cargo_homes() {
        let host_dep = "/home/u/.cargo/registry/src/idx/itoa-1.0.18";
        let host = Rewrites::detect(
            Path::new(host_dep),
            Path::new("/home/u/wt/target/debug/deps"),
            &format!("{host_dep}/src/lib.rs"),
            &roots("/home/u/.cargo", "/home/u", None),
        );
        let ci_dep = "/usr/local/cargo/registry/src/idx/itoa-1.0.18";
        let ci = Rewrites::detect(
            Path::new(ci_dep),
            Path::new("/workspace/target/debug/deps"),
            &format!("{ci_dep}/src/lib.rs"),
            &roots("/usr/local/cargo", "/root", Some("/workspace/target")),
        );
        assert_eq!(
            host.normalise(&format!("{host_dep}/src/lib.rs")),
            ci.normalise(&format!("{ci_dep}/src/lib.rs"))
        );
        assert_eq!(
            host.normalise(host_dep),
            "/forge/cargo/registry/src/idx/itoa-1.0.18"
        );
        // A registry crate's cwd is inside CARGO_HOME, so it never also
        // becomes the workspace.
        assert!(!host.normalise(host_dep).contains(WORKSPACE));
        // Each side turns the token back into its own root.
        assert_eq!(
            ci.localise("/forge/cargo/registry/src/idx/itoa-1.0.18/src/lib.rs"),
            format!("{ci_dep}/src/lib.rs")
        );
    }

    /// The checkout: two worktrees, and the CI mount, all compile a member
    /// with the workspace root as cwd.
    #[test]
    fn two_checkouts_and_the_ci_mount_key_the_same() {
        let one = Rewrites::detect(
            Path::new("/home/u/wt/repo-a"),
            Path::new("/home/u/wt/repo-a/target/debug/deps"),
            "crates/x/src/lib.rs",
            &roots("/home/u/.cargo", "/home/u", None),
        );
        let two = Rewrites::detect(
            Path::new("/home/u/wt/repo-b"),
            Path::new("/home/u/wt/repo-b/target/debug/deps"),
            "crates/x/src/lib.rs",
            &roots("/home/u/.cargo", "/home/u", None),
        );
        let ci = Rewrites::detect(
            Path::new("/workspace"),
            Path::new("/workspace/target/debug/deps"),
            "crates/x/src/lib.rs",
            &roots("/usr/local/cargo", "/root", Some("/workspace/target")),
        );
        assert_eq!(one.normalise("/home/u/wt/repo-a"), WORKSPACE);
        assert_eq!(two.normalise("/home/u/wt/repo-b"), WORKSPACE);
        assert_eq!(ci.normalise("/workspace"), WORKSPACE);
        // The build directory inside the checkout wins over the checkout, so
        // a generated source keys the same on both sides too.
        assert_eq!(
            one.normalise("/home/u/wt/repo-a/target/debug/build/dep-1/out/gen.rs"),
            ci.normalise("/workspace/target/debug/build/dep-1/out/gen.rs")
        );
        assert_eq!(
            one.normalise("/home/u/wt/repo-a/target/debug/build/dep-1/out/gen.rs"),
            "/forge/target/debug/build/dep-1/out/gen.rs"
        );
    }

    #[test]
    fn rustc_gets_the_most_specific_mapping_last_and_unknown_paths_are_untouched() {
        let rw = Rewrites::detect(
            Path::new("/home/u/wt/repo"),
            Path::new("/home/u/wt/repo/target/debug/deps"),
            "src/lib.rs",
            &roots("/home/u/.cargo", "/home/u", None),
        );
        let args: Vec<String> = rw
            .remap_args()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = |needle: &str| args.iter().position(|a| a.contains(needle)).unwrap();
        assert!(
            at("/home/u/wt/repo/target=") > at("/home/u/wt/repo="),
            "{args:?}"
        );
        assert!(args.iter().all(|a| a.starts_with("--remap-path-prefix=")));
        // Nothing else moves: a path under no known root keys as it is.
        assert_eq!(rw.normalise("/opt/elsewhere/a.rs"), "/opt/elsewhere/a.rs");
        assert_eq!(rw.localise("/opt/elsewhere/a.rs"), "/opt/elsewhere/a.rs");
    }

    #[test]
    fn a_root_that_names_nowhere_is_not_a_rule() {
        let rw = Rewrites::detect(
            Path::new("relative"),
            Path::new("relative/t/d/deps"),
            "src/lib.rs",
            &Roots {
                cargo_home: Some(PathBuf::from("also/relative")),
                home: Some(PathBuf::from("still/relative")),
                target_dir: None,
            },
        );
        assert!(rw.is_empty(), "{:?}", rw.rules());
        assert_eq!(rw.normalise("/home/u/x"), "/home/u/x");
        // `/` is every path's prefix, so it says nothing about where
        // anything sits and is never a rule either.
        let root_only = Rewrites::detect(
            Path::new("/"),
            Path::new("/"),
            "src/lib.rs",
            &Roots {
                cargo_home: Some(PathBuf::from("/")),
                home: None,
                target_dir: Some(PathBuf::from("/")),
            },
        );
        assert!(root_only.is_empty(), "{:?}", root_only.rules());
    }

    #[test]
    fn a_vendored_tree_inside_a_cargo_home_resolves_to_the_outer_root() {
        assert_eq!(
            cargo_home_of("/home/u/.cargo/registry/src/idx/a-1.0/vendor/b/registry/src/x"),
            Some(Path::new("/home/u/.cargo"))
        );
        assert_eq!(
            cargo_home_of("/home/u/.cargo/git/checkouts/repo-1/abc/src/lib.rs"),
            Some(Path::new("/home/u/.cargo"))
        );
        assert_eq!(cargo_home_of("/home/u/wt/repo/src/lib.rs"), None);
    }
}
