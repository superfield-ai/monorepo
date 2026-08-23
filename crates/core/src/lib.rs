mod conditions;
pub mod config;
mod dag;
mod db;
pub mod exit;
mod model;
pub mod plan;
mod types;

pub use conditions::*;
pub use dag::*;
pub use db::*;
pub use model::*;
pub use types::*;

// --- Build identity ---

/// The git commit this binary was built from — short sha, suffixed `-dirty`
/// when the tree had uncommitted changes, or `unknown` outside a checkout.
/// Captured by `build.rs` at compile time.
pub const GIT_COMMIT: &str = env!("FORGE_GIT_COMMIT");

/// One line identifying the running build, for `--version` and for the banner
/// every invocation prints.
///
/// **Callers must print this to stderr, never stdout.** Several consumers
/// parse stdout: the plugin's Stop hook captures `check-clean`'s output,
/// `export` is redirected into a file, and scripts capture
/// `show-default-branch`. A banner on stdout silently corrupts all three.
pub fn version_line(binary: &str, version: &str) -> String {
    format!("{} {} ({}) · by superfield.co", binary, version, GIT_COMMIT)
}

/// The same identity without the leading binary name, as a `&'static str`,
/// for clap's `version` — clap renders it as `{name} {version}`, so including
/// the name here would print it twice.
///
/// Leaked deliberately, once: the string lives as long as the process would
/// anyway, and the alternative — a build script in every binary crate —
/// duplicates the git plumbing this module exists to share.
pub fn version_static(version: &str) -> &'static str {
    use std::sync::OnceLock;
    static CELL: OnceLock<&'static str> = OnceLock::new();
    CELL.get_or_init(|| {
        Box::leak(format!("{} ({}) · by superfield.co", version, GIT_COMMIT).into_boxed_str())
    })
}

/// Print [`version_line`] to stderr, at most once per process.
///
/// Once-per-process is what keeps the interactive shell from repeating it
/// before every REPL line while still showing it at startup.
/// Skipped for `--version` and `--help`, which print their own identity on
/// stdout — emitting the banner too would show it twice in a terminal, on two
/// different streams, which reads as a bug.
pub fn print_version_banner(binary: &str, version: &str) {
    use std::sync::Once;
    if std::env::args()
        .skip(1)
        .any(|a| matches!(a.as_str(), "--version" | "-V" | "--help" | "-h"))
    {
        return;
    }
    static ONCE: Once = Once::new();
    ONCE.call_once(|| eprintln!("{}", version_line(binary, version)));
}

#[cfg(test)]
mod build_identity_tests {
    use super::*;

    #[test]
    fn version_line_carries_name_version_commit_and_attribution() {
        let line = version_line("forgectl", "1.2.3");
        assert!(line.starts_with("forgectl 1.2.3 ("), "{}", line);
        assert!(line.contains("by superfield.co"), "{}", line);
        assert_eq!(line.lines().count(), 1, "must be a single line: {}", line);
    }

    /// A commit that could not be determined must render, not panic — the
    /// build script emits `unknown` outside a checkout and that path has to
    /// survive to runtime.
    #[test]
    fn commit_is_always_a_renderable_string() {
        assert!(!GIT_COMMIT.is_empty());
        assert!(version_line("x", "0").contains(GIT_COMMIT));
    }
}
