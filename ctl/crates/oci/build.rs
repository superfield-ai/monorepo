//! Stamps the git commit into the registry server, so `forge-oci-serve --version`
//! names its build the way forgectl, workctl and flowd do. The same rule as
//! `crates/core/build.rs` (kept separate so the server links nothing of
//! forge-core): `FORGE_GIT_COMMIT_OVERRIDE` wins, else the short sha with
//! `-dirty` or `-unknown`, else `unknown`.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/refs");
    println!("cargo:rerun-if-env-changed=FORGE_GIT_COMMIT_OVERRIDE");
    println!("cargo:rustc-env=FORGE_GIT_COMMIT={}", describe());
}

fn describe() -> String {
    if let Ok(over) = std::env::var("FORGE_GIT_COMMIT_OVERRIDE") {
        if !over.is_empty() {
            return over;
        }
    }
    let Some(sha) = git(&["rev-parse", "--short", "HEAD"]) else {
        return "unknown".to_string();
    };
    match git(&["status", "--porcelain"]) {
        Some(s) if s.is_empty() => sha,
        Some(_) => format!("{sha}-dirty"),
        None => format!("{sha}-unknown"),
    }
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}
