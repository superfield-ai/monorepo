// The guard of a test this host cannot run, for a test with a row in ci/not-run-in-ci.tsv
// (docs/engineering-strategy.md, "Tests a hand run cannot run"). It says what ctl's
// `forge_test_skip::not_run_without!` says. It is written here because fastenv links no ctl crate
// (scripts/product-deps.toml).

/// Return from the calling test unless `met`, after printing `not run: <test>: needs <prerequisite>`.
/// In the CI lane, or with `FORGE_TEST_REQUIRE_PREREQS=1`, a missing prerequisite fails the test.
#[macro_export]
macro_rules! not_run_without {
    ($met:expr, $needs:expr) => {
        if !$met {
            use std::io::Write as _;
            let thread = std::thread::current();
            let line = format!(
                "not run: {}::{}: needs {}",
                env!("CARGO_CRATE_NAME"),
                thread.name().unwrap_or("<unnamed test thread>"),
                $needs
            );
            let required = std::env::var_os("FORGE_DOCKER_API_CHILD")
                .is_some_and(|v| !v.is_empty())
                || std::env::var("FORGE_TEST_REQUIRE_PREREQS").as_deref() == Ok("1");
            assert!(!required, "{line}");
            // The process's own stderr, which libtest does not capture.
            let _ = writeln!(std::io::stderr(), "{line}");
            // And in the run's skip log, as ctl's macro does, so the CI report lists the test as not
            // run (`self-skipping-tests-declared-everywhere`). The third column `hand` says that
            // ci/not-run-in-ci.tsv declares it.
            if let Some(log) = std::env::var_os("FORGE_TEST_SKIP_LOG") {
                let name = format!(
                    "{}::{}",
                    env!("CARGO_CRATE_NAME"),
                    thread.name().unwrap_or("<unnamed test thread>")
                );
                let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
                let row = format!("{}\tneeds {}\thand\n", clean(&name), clean(&$needs.to_string()));
                let _ = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log)
                    .and_then(|mut f| f.write_all(row.as_bytes()));
            }
            return;
        }
    };
}
