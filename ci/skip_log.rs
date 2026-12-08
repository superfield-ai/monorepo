// The skip log for a test in a product that links neither ctl's forge-test-skip nor fastenv: sharp,
// cdp-runner and wham-cdp include this one file with `#[path = "..."] mod skip_log;`
// (`self-skipping-tests-declared-everywhere`). It says what fastenv::conformance::record_skip and
// forge_test_skip::skipping! say: it prints `not run: <crate>::<test>: <reason>` on stderr, and it appends
// `<crate>::<test>\t<reason>` to the file FORGE_TEST_SKIP_LOG names, because libtest discards a passing test's
// output and the CI report reads the file (ci/skips.sh). Each name needs a row in ci/skips.tsv.
// ci/skip-sites-check.sh refuses a hand-written `not run` line in these crates' tests.

#![allow(dead_code)]

use std::io::Write as _;

/// Record that the calling test returns early, with the prerequisite it lacks.
pub fn record_skip(krate: &str, reason: &str) {
    let name = match std::thread::current().name() {
        Some(n) if n != "main" => format!("{krate}::{n}"),
        _ => format!("{krate}::<unnamed test thread>"),
    };
    eprintln!("not run: {name}: {reason}");
    let Some(log) = std::env::var_os("FORGE_TEST_SKIP_LOG") else {
        return;
    };
    let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    let line = format!("{}\t{}\n", clean(&name), clean(reason));
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = written {
        eprintln!(
            "cannot record the skip in {}: {e}",
            std::path::Path::new(&log).display()
        );
    }
}
