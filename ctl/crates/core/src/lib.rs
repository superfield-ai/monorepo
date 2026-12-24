pub mod access;
pub mod attempt_proof;
pub mod barrier;
// Hero Pass synthesis proposal (inert; see docs/prototypes/hero-pass/coverage.md).
pub mod batches;
pub mod bound;
pub mod build_cleanup;
pub mod build_logs;
pub mod build_output;
pub mod cache;
pub mod cache_budget;
pub mod capability_names;
pub mod ci_backend;
pub mod inherited_fds;
pub mod lanes;
// `{{steps.<id>.output}}` binding, shared with the parser and the harness.
pub use forge_flow_model::bindings;
pub mod ci_prefetch;
pub mod ci_profile;
pub mod ci_queue;
pub mod ci_trigger;
pub mod claim_ack;
pub mod claim_owner;
// The one condition evaluator now lives in `forge-flow-model`; this shim keeps
// the `crate::conditions::...` paths and the `pub use conditions::*` below.
mod conditions {
    pub use forge_flow_model::conditions::*;
}
pub mod ci_counts;
pub mod config;
mod config_keys;
mod config_layers;
mod config_sections;
mod dag;
mod db;
mod db_batch;
pub use db_batch::CI_REASONS as BATCH_MEMBER_CI_REASONS;
mod db_queue;
// Hero Pass synthesis proposal (inert; see docs/prototypes/hero-pass/coverage.md).
pub mod evidence;
pub mod evidence_reuse;
pub mod executor_trust;
pub mod exit;
pub mod flake_audit;
pub mod flow_run;
pub mod flowd_layout;
pub mod flowd_unit;
pub mod force_close;
// Hero Pass candidate of the forge plan (inert; see docs/prototypes/forge-hero-pass/README.md).
pub mod hosted_plan;
pub mod job_evidence_gate;
mod lease_batch;
pub mod measures;
pub mod migrate;
mod model;
pub mod node;
pub mod ownership;
pub mod package_selection;
pub mod pairing;
pub mod plan;
pub mod protocol;
pub mod rank;
pub mod receipt_key;
pub mod revocation;
pub mod revocation_net;
pub mod roster;
pub mod slot_custody;
pub mod stacking;
pub mod step;
pub mod target_sweep;
pub mod test_home;
pub mod trace_context;
mod types;
pub mod view;

pub use barrier::{Barrier, BarrierCondition, Gated, Gates};
pub use cache::CacheMount;
pub use conditions::*;
pub use dag::*;
pub use db::*;
pub use lease_batch::*;
pub use model::*;
pub use rank::OrderingKey;
pub use stacking::{
    ci_failed_at_head, dependency_stackable, fast_gate_dir, fast_gate_sha, feature_deps_stackable,
    open_dependencies, record_fast_gate, stack_depth, DEFAULT_STACK_DEPTH,
};
pub use step::{StepExecutor, StepRequest};
pub use types::*;
pub use view::*;

// --- Build identity ---

/// The git commit this binary was built from — short sha, suffixed `-dirty`
/// when the tree had uncommitted changes, or `unknown` outside a checkout.
/// Captured by `build.rs` at compile time.
pub const GIT_COMMIT: &str = env!("FORGE_GIT_COMMIT");

/// `flowd-stale-check-by-input-hash`: a fingerprint of every input the flowd
/// binary is built from (its workspace crates and their lockfile slice), or
/// empty when the build could not state it. Equal fingerprints mean the same
/// flowd code whatever the two build commits are.
pub const FLOWD_INPUTS: &str = env!("FORGE_FLOWD_INPUTS");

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

/// `flowd-stale-check-by-input-hash`: the fingerprint `build.rs` bakes into
/// [`FLOWD_INPUTS`], driven against scratch repositories shaped like this
/// workspace. Each "keeps" case is paired with the defeat run beside it.
#[cfg(test)]
#[path = "../build/flowd_inputs.rs"]
mod flowd_inputs;

#[cfg(test)]
mod flowd_inputs_tests {
    use crate::flowd_inputs::{flowd_inputs, workspace_root};
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const LOCK: &str = r#"version = 4

[[package]]
name = "clap"
version = "4.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "c1c1"

[[package]]
name = "forge-core"
version = "0.1.0"
dependencies = [
 "serde",
]

[[package]]
name = "forge-flowd"
version = "0.1.0"
dependencies = [
 "forge-core",
 "serde",
]

[[package]]
name = "forgectl"
version = "0.1.0"
dependencies = [
 "clap",
 "forge-flowd",
]

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "5e5e"
"#;

    fn git(repo: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn write(repo: &Path, rel: &str, text: &str) {
        let path = repo.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn commit(repo: &Path, msg: &str) {
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", msg]);
    }

    fn scratch_repo(tag: &str) -> PathBuf {
        let repo = std::env::temp_dir().join(format!("flowd-inputs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main", "."]);
        git(&repo, &["config", "user.email", "t@example.invalid"]);
        git(&repo, &["config", "user.name", "t"]);
        write(
            &repo,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n\n[package]\nname = \"forgectl\"\nversion = \"0.1.0\"\n",
        );
        write(&repo, "src/main.rs", "fn main() {}\n");
        write(
            &repo,
            "crates/flowd/Cargo.toml",
            "[package]\nname = \"forge-flowd\"\n",
        );
        write(&repo, "crates/flowd/src/lib.rs", "pub fn serve() {}\n");
        write(
            &repo,
            "crates/core/Cargo.toml",
            "[package]\nname = \"forge-core\"\n",
        );
        write(&repo, "crates/core/src/lib.rs", "pub fn core() {}\n");
        write(&repo, "Cargo.lock", LOCK);
        commit(&repo, "init");
        repo
    }

    fn stated(repo: &Path) -> Option<String> {
        flowd_inputs(repo).expect("the lockfile is there")
    }

    #[test]
    fn a_client_only_source_change_keeps_the_fingerprint_and_a_flowd_one_moves_it() {
        let repo = scratch_repo("source");
        let before = stated(&repo).expect("a clean checkout states it");
        write(
            &repo,
            "src/main.rs",
            "fn main() { println!(\"client\"); }\n",
        );
        commit(&repo, "client only");
        assert_eq!(stated(&repo).as_deref(), Some(before.as_str()));

        // Defeat run: the same kind of edit inside a crate flowd is built from.
        write(
            &repo,
            "crates/core/src/lib.rs",
            "pub fn core() { /* changed */ }\n",
        );
        commit(&repo, "flowd input");
        assert_ne!(stated(&repo).as_deref(), Some(before.as_str()));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn a_client_only_lock_change_keeps_the_fingerprint_and_a_flowd_one_moves_it() {
        let repo = scratch_repo("lock");
        let before = stated(&repo).unwrap();
        write(&repo, "Cargo.lock", &LOCK.replace("c1c1", "c2c2"));
        commit(&repo, "bump clap, client only");
        assert_eq!(stated(&repo).as_deref(), Some(before.as_str()));

        // Defeat run: a registry package in flowd's closure moves.
        write(
            &repo,
            "Cargo.lock",
            &LOCK.replace("c1c1", "c2c2").replace("5e5e", "5f5f"),
        );
        commit(&repo, "bump serde");
        assert_ne!(stated(&repo).as_deref(), Some(before.as_str()));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn uncommitted_flowd_inputs_cannot_be_stated() {
        let repo = scratch_repo("dirty");
        assert!(stated(&repo).is_some());
        write(
            &repo,
            "crates/flowd/src/lib.rs",
            "pub fn serve() { /* wip */ }\n",
        );
        assert_eq!(stated(&repo), None);
        // A dirty client crate says nothing about flowd.
        git(&repo, &["checkout", "--", "crates/flowd/src/lib.rs"]);
        write(&repo, "src/main.rs", "fn main() { /* wip */ }\n");
        assert!(stated(&repo).is_some());
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn the_workspace_is_the_nearest_one_above_the_crate() {
        let repo = scratch_repo("root");
        assert_eq!(workspace_root(&repo.join("crates/core")), Ok(repo.clone()));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn not_a_checkout_cannot_be_stated() {
        let dir = std::env::temp_dir().join(format!("flowd-inputs-none-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A `.git` file whose target cannot be seen, as in a confined CI container.
        write(&dir, ".git", "gitdir: /nonexistent/gitdir\n");
        write(&dir, "Cargo.lock", LOCK);
        write(&dir, "Cargo.toml", "[package]\nname = \"forge-flowd\"\n");
        assert_eq!(flowd_inputs(&dir), Ok(None));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// `forge-core-build-script-watches-real-paths`: what `build.rs` watches.
#[cfg(test)]
#[path = "../build/git_watch.rs"]
mod git_watch;
#[cfg(test)]
#[path = "../build/git_watch_tests.rs"]
mod git_watch_tests;
