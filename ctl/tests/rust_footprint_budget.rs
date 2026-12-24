//! `rust-footprint-benchmarks`: what a small Rust program costs a customer's
//! disk, guarded. Builds and tests the hello-world and CLI fixtures under the
//! superfield defaults (`scripts/rust-footprint.sh`) and fails when either
//! exceeds its budget by more than 10 percent, so a profile, toolchain or
//! dependency change that bloats the common small program is caught here
//! rather than by a customer who has never met a compiled language and takes
//! a multi-hundred-megabyte `target/` for a broken machine.
//!
//! The budgets are the measured footprint on the committed toolchain plus
//! headroom (docs/technical/rust-footprint.md has the table). The test also
//! builds the same fixtures under plain cargo defaults and requires them to
//! exceed the budget, which keeps the budget honest: if plain cargo ever got
//! as small as our defaults, the budget would stop proving anything and this
//! fails to say so.
//!
//! Needs the network once per fixture for `cargo fetch`; skipped (with a
//! message) when it cannot reach it, never silently passed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Allowed overshoot of a budget before the test fails.
const TOLERANCE: f64 = 0.10;

/// (fixture, budget in bytes): total of target plus cargo home after a cold
/// build and test. Measured on rustc 1.98.1, x86_64 linux, ext4.
const BUDGETS: &[(&str, u64)] = &[("hello", 10 * 1024 * 1024), ("cli", 125 * 1024 * 1024)];

fn root() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak()).to_path_buf()
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "forgectl-rust-footprint-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run the script; `None` when it reports the network is unavailable.
fn measure(fixture: &str, mode: &str, scratch: &Path) -> Option<HashMap<String, String>> {
    let out = Command::new("sh")
        .arg(root().join("scripts/rust-footprint.sh"))
        .args([fixture, mode])
        .arg(scratch)
        .output()
        .expect("sh runs the footprint script");
    if out.status.code() == Some(3) {
        forge_test_skip::skipping!(
            "{fixture}/{mode}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        return None;
    }
    assert!(
        out.status.success(),
        "footprint script failed for {fixture}/{mode}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

fn total(m: &HashMap<String, String>) -> u64 {
    m["total_bytes"].parse().expect("total_bytes is a number")
}

#[test]
fn small_programs_stay_within_their_footprint_budget_and_plain_cargo_does_not() {
    let dir = scratch("budget");
    for (fixture, budget) in BUDGETS {
        let Some(ours) = measure(fixture, "superfield", &dir) else {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        let limit = (*budget as f64 * (1.0 + TOLERANCE)) as u64;
        assert!(
            total(&ours) <= limit,
            "{fixture} under the superfield defaults used {} bytes, over its budget of {budget} \
             (+{}% tolerance = {limit}); the table in docs/technical/rust-footprint.md says what \
             each default should be buying",
            total(&ours),
            (TOLERANCE * 100.0) as u32
        );
        let Some(plain) = measure(fixture, "plain", &dir) else {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        };
        assert!(
            total(&plain) > limit,
            "{fixture} under plain cargo defaults used only {} bytes, no more than the budget's \
             limit of {limit}: the budget no longer distinguishes our defaults from cargo's and \
             must be tightened",
            total(&plain)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
