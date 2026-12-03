//! Test-only measurement of CCSD's fixed time bounds
//! (`ccsd/docs/testing-design.md`, "Time bounds under disk stall").
//!
//! With the `test-bound-timing` feature, each bounded operation appends one
//! line to [`LOG`] when that file already exists:
//! `UNIX_MS BOUND PROGRAM OP ELAPSED_US ok|err`. A file switches it on, not an
//! environment variable, because the process tests start `ccsd`, `ccsd-ctl`
//! and the seal service with an empty environment. The default path is on a
//! memory file system, so a line costs no disk write on the stalled disk.
//! No default build has the feature, and without it [`record`] does nothing.

use std::fmt::Display;
use std::time::Instant;

/// The measurement file. `ccsd/crates/core/scripts/disk-stall-measure.sh` creates it.
pub const LOG: &str = "/dev/shm/ccsd-bound-timing.log";

/// Records that `op` of `bound`, begun at `started`, ended now.
#[cfg(feature = "test-bound-timing")]
pub fn record(bound: &str, op: impl Display, started: Instant, ok: bool) {
    use std::io::Write;
    let elapsed = started.elapsed();
    let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(LOG) else {
        return;
    };
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let program = std::env::args_os()
        .next()
        .and_then(|a| {
            std::path::PathBuf::from(a)
                .file_name()
                .map(|n| n.to_owned())
        })
        .map_or_else(|| "?".into(), |n| n.to_string_lossy().into_owned());
    // One write call per line, so lines of concurrent processes do not mix.
    let line = format!(
        "{at} {bound} {program} {op} {} {}\n",
        elapsed.as_micros(),
        if ok { "ok" } else { "err" }
    );
    let _ = f.write_all(line.as_bytes());
}

/// Does nothing without the `test-bound-timing` feature.
#[cfg(not(feature = "test-bound-timing"))]
pub fn record(_bound: &str, _op: impl Display, _started: Instant, _ok: bool) {}
