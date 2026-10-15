pub mod access;
pub mod adopt;
pub mod barrier;
pub mod bound;
pub mod build_cleanup;
pub mod cache;
pub mod cache_budget;
pub mod capability_names;
pub mod ci_backend;
pub mod ci_prefetch;
pub mod ci_profile;
pub mod ci_queue;
pub mod claim_ack;
pub mod claim_owner;
// The one condition evaluator now lives in `forge-flow-model`; this shim keeps
// the `crate::conditions::...` paths and the `pub use conditions::*` below.
mod conditions {
    pub use forge_flow_model::conditions::*;
}
pub mod config;
mod config_keys;
mod config_layers;
mod config_sections;
mod dag;
mod db;
pub mod executor_trust;
pub mod exit;
pub mod flowd_layout;
pub mod flowd_unit;
pub mod job_evidence_gate;
mod lease_batch;
pub mod migrate;
mod model;
pub mod node;
pub mod ownership;
pub mod pairing;
pub mod plan;
pub mod protocol;
pub mod rank;
pub mod revocation;
pub mod revocation_net;
pub mod roster;
pub mod slot_custody;
pub mod step;
pub mod target_sweep;
pub mod test_home;
mod types;

pub use barrier::{Barrier, BarrierCondition, Gated, Gates};
pub use cache::CacheMount;
pub use conditions::*;
pub use dag::*;
pub use db::*;
pub use lease_batch::*;
pub use model::*;
pub use rank::OrderingKey;
pub use step::{StepExecutor, StepRequest};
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

/// Whether `line` is one of these banners, whoever printed it.
///
/// The banner goes to stderr on every invocation, which makes "stderr is
/// empty" useless as a test for "the tool said nothing about why it failed":
/// `workctl` builds its report of a failed forge subprocess out of that
/// stream, and without this it reported the forge's version string as the
/// reason the merge did not happen. Matching on the suffix rather than on the
/// whole line is deliberate — `--forge` may name an older build with a
/// different version and a different commit, and it is still a banner.
pub fn is_version_banner(line: &str) -> bool {
    line.trim_end().ends_with("· by superfield.co")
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

    /// Every banner this project prints is recognisable as one, including a
    /// banner from a build with a different version — that is the case
    /// `workctl` has to strip out of a `--forge` subprocess's stderr before
    /// deciding what the forge said about a refusal.
    #[test]
    fn a_banner_is_recognised_whatever_build_printed_it() {
        assert!(is_version_banner(&version_line("forgectl", "0.1.0")));
        assert!(is_version_banner(&version_line("workctl", "9.9.9")));
        assert!(is_version_banner(
            "forgectl 0.0.1 (deadbee) \u{b7} by superfield.co\n"
        ));
        assert!(!is_version_banner(
            "auth: NOT ready \u{2014} checks-not-green"
        ));
        assert!(!is_version_banner(""));
    }
}
