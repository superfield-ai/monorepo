//! Captures the git commit this binary is built from, so every invocation can
//! say which build it is.
//!
//! Lives in `forge-core` rather than in each binary's own build script so the
//! two binaries report the same thing from one implementation. The crate's
//! zero-subprocess rule (see `forge_core_never_spawns_a_process_outside_its_own_tests`)
//! is about `src/` — a build script is not part of the library and does not
//! run at runtime.

use std::process::Command;

#[path = "build/flowd_inputs.rs"]
mod flowd_inputs;
#[path = "build/git_watch.rs"]
mod git_watch;

/// Set by a caller that already knows the real commit from *outside* this
/// build — a confined CI container, whose bind-mounted worktree carries a
/// `.git` file pointing at a gitdir the container cannot see, so the `git`
/// calls below fail there even though `git` itself is installed (verified:
/// `git rev-parse` inside such a container exits with "fatal: not a git
/// repository", pointing at the host-side gitdir path baked into the
/// worktree's `.git` file). The value is computed the same way — `git
/// rev-parse --short` + `git status --porcelain`, formatted identically —
/// just run where git can actually reach the repository
/// (`forge_git::git_describe_short_in` / `git_rev_parse_short_in`, called
/// from `forge_workflow::run_ci` and `forge_ci::exec::ci_exec` before the
/// container starts). `tests/binary_version_stamp.rs` reads the same
/// variable for the same reason, so the built binary and the test that
/// checks it agree on where the answer came from.
const OVERRIDE_VAR: &str = "FORGE_GIT_COMMIT_OVERRIDE";

fn main() {
    // Without this, the recorded commit is whatever it was when the crate was
    // last compiled for some other reason — which is worse than no commit at
    // all, because it looks authoritative. The `-dirty` suffix is as of the
    // last run: an uncommitted edit alone does not rerun this script.
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for path in git_watch::watched_paths(manifest_dir) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!("cargo:rerun-if-env-changed={}", OVERRIDE_VAR);

    println!("cargo:rustc-env=FORGE_GIT_COMMIT={}", describe_commit());

    // `flowd-stale-check-by-input-hash`: empty when it cannot be stated
    // (not a checkout, uncommitted flowd inputs), which the stale check reads
    // as "compare commits instead". A missing workspace lockfile fails the
    // build by name: it means the path here is wrong.
    let inputs = flowd_inputs::workspace_root(manifest_dir)
        .and_then(|root| flowd_inputs::flowd_inputs(&root))
        .unwrap_or_else(|refusal| panic!("{refusal}"));
    println!(
        "cargo:rustc-env=FORGE_FLOWD_INPUTS={}",
        inputs.unwrap_or_default()
    );
}

/// Short commit, suffixed `-dirty` when the tree had uncommitted changes, or
/// `unknown` when this is not a checkout (a published crate, a tarball), git
/// is unavailable, and no [`OVERRIDE_VAR`] was supplied either. Never fails
/// the build: a missing commit is a cosmetic loss, not a reason to be unable
/// to compile.
fn describe_commit() -> String {
    if let Ok(over) = std::env::var(OVERRIDE_VAR) {
        if !over.is_empty() {
            return over;
        }
    }
    let Some(sha) = git(&["rev-parse", "--short", "HEAD"]) else {
        return "unknown".to_string();
    };
    // An empty porcelain listing means clean. A *failed* status call is not
    // evidence of cleanliness, so it is treated as unknown rather than clean —
    // claiming a build is clean when it might not be defeats the point.
    match git(&["status", "--porcelain"]) {
        Some(s) if s.is_empty() => sha,
        Some(_) => format!("{}-dirty", sha),
        None => format!("{}-unknown", sha),
    }
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}
