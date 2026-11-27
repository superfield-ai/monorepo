//! Test-only hooks of the group commit, for the kill test of
//! `tests/journal_group_process.rs` (feature `test-journal-group-hooks`, in no
//! default build). Each is off unless its environment variable is set.
//!
//! * `CCSD_TEST_JOURNAL_DURABLE_FILE=FILE`: after each fsync of appended
//!   records succeeds, and before any caller learns of it, FILE holds the
//!   journal offset that fsync made durable. A test cuts the journal there to
//!   lose what a power loss may lose.
//! * `CCSD_TEST_JOURNAL_STALL_FILE=FILE`: once FILE exists, the next group is
//!   written but its fsync never runs. FILE`.stalled` then holds the written
//!   offset. The test kills the process there.
//! * `CCSD_TEST_JOURNAL_ACK_FIRST=1`: the defeat run. A group-commit call
//!   answers before its fsync.
//! * `CCSD_TEST_JOURNAL_FAIL_FILE=FILE`: while FILE exists, every journal
//!   write fails and writes nothing (the kill test of
//!   `tests/fence_wire_process.rs`).
//! * `CCSD_TEST_NO_FENCE_REPLAY=1`: the defeat run of that test. A start
//!   writes no record of a step `fence.log` holds.

use std::path::{Path, PathBuf};

pub(crate) struct Hooks {
    durable_file: Option<PathBuf>,
    stall_file: Option<PathBuf>,
    pub(crate) ack_first: bool,
    fail_file: Option<PathBuf>,
}

/// The defeat run: a start does not replay `fence.log` into the journal.
pub(crate) fn fence_replay_off() -> bool {
    std::env::var_os("CCSD_TEST_NO_FENCE_REPLAY").is_some()
}

/// Replaces `path` with `offset`, never leaving it partly written.
fn publish(path: &Path, offset: u64) {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, offset.to_string()).expect("test hook: write");
    std::fs::rename(&tmp, path).expect("test hook: rename");
}

impl Hooks {
    pub(crate) fn from_env() -> Hooks {
        let path = |name| std::env::var_os(name).map(PathBuf::from);
        Hooks {
            durable_file: path("CCSD_TEST_JOURNAL_DURABLE_FILE"),
            stall_file: path("CCSD_TEST_JOURNAL_STALL_FILE"),
            ack_first: std::env::var_os("CCSD_TEST_JOURNAL_ACK_FIRST").is_some(),
            fail_file: path("CCSD_TEST_JOURNAL_FAIL_FILE"),
        }
    }

    pub(crate) fn appends_fail(&self) -> bool {
        self.fail_file.as_ref().is_some_and(|f| f.exists())
    }

    pub(crate) fn before_sync(&self, written: u64) {
        let Some(arm) = self.stall_file.as_ref().filter(|f| f.exists()) else {
            return;
        };
        let mut mark = arm.clone().into_os_string();
        mark.push(".stalled");
        publish(Path::new(&mark), written);
        loop {
            std::thread::park();
        }
    }

    pub(crate) fn after_sync(&self, durable: u64) {
        if let Some(f) = &self.durable_file {
            publish(f, durable);
        }
    }
}
