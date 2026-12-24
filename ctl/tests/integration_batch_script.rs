//! `integration-batch-script-uses-forgectl-batch`: the monorepo's batch script,
//! `scripts/integration-batch.sh`, run against the forgectl this crate builds.
//! The script's self-test, `tests/integration-batch-selftest.sh`, runs in real
//! mode: a scratch repo and plan store, a scratch flowd that allows
//! `merge-feature`, and a `forgectl` wrapper first on `PATH` that fails the run
//! on `force-close` or `adopt-merged`. The script and the batch commands are
//! tested together here, in the ctl lane.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::support::lib_helpers::start_scratch_flowd_granting;

fn selftest() -> PathBuf {
    Path::new(&*std::env::var("CARGO_MANIFEST_DIR").unwrap().leak())
        .parent()
        .expect("ctl sits in the monorepo")
        .join("tests/integration-batch-selftest.sh")
}

fn run_real(forgectl: &Path, socket: &Path) -> Output {
    Command::new("bash")
        .arg(selftest())
        .env("INTEGRATION_SELFTEST_REAL", "1")
        .env("INTEGRATION_FORGECTL", forgectl)
        .env("FLOWD_SOCKET", socket)
        .env_remove("FORGECTL_DB")
        .env_remove("FORGECTL_AGENT")
        .output()
        .expect("bash runs")
}

fn said(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn the_batch_script_composes_records_and_lands_through_the_built_forgectl() {
    let (socket, _log) = start_scratch_flowd_granting(&["merge-feature"], None);
    let o = run_real(
        Path::new(&*std::env::var("CARGO_BIN_EXE_forgectl").unwrap().leak()),
        &socket,
    );
    assert!(o.status.success(), "the self-test failed: {}", said(&o));
    assert!(
        said(&o).contains("integration-batch-selftest: ok (real:"),
        "the self-test did not run in real mode: {}",
        said(&o)
    );

    // Defeat run: real mode with no forgectl build fails by name, never skips.
    let missing = std::env::temp_dir().join("integration-batch-no-such-forgectl");
    let o = run_real(&missing, &socket);
    assert!(
        !o.status.success(),
        "real mode ran with no forgectl: {}",
        said(&o)
    );
    assert!(
        said(&o).contains("is not an executable forgectl build"),
        "real mode with no forgectl did not fail by name: {}",
        said(&o)
    );
}
