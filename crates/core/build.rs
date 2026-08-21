//! Captures the git commit this binary is built from, so every invocation can
//! say which build it is.
//!
//! Lives in `forge-core` rather than in each binary's own build script so the
//! two binaries report the same thing from one implementation. The crate's
//! zero-subprocess rule (see `forge_core_never_spawns_a_process_outside_its_own_tests`)
//! is about `src/` — a build script is not part of the library and does not
//! run at runtime.

use std::process::Command;

fn main() {
    // Without this, the recorded commit is whatever it was when the crate was
    // last compiled for some other reason — which is worse than no commit at
    // all, because it looks authoritative.
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/refs");

    println!("cargo:rustc-env=FORGE_GIT_COMMIT={}", describe_commit());
}

/// Short commit, suffixed `-dirty` when the tree had uncommitted changes, or
/// `unknown` when this is not a checkout (a published crate, a tarball) or git
/// is unavailable. Never fails the build: a missing commit is a cosmetic loss,
/// not a reason to be unable to compile.
fn describe_commit() -> String {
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
