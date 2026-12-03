//! What the process tests of this crate share.

use std::time::Duration;

/// How long a process test waits for a program it started (`ccsd`, the seal
/// service, a broker) to say it listens. `ccsd` writes and syncs its store
/// before it listens, and on a stalled disk one such operation has taken over
/// 10 seconds (`ccsd/docs/testing-design.md`, "Time bounds under disk
/// stall"). This is a hang guard of the tests, not a product bound: a program
/// that exits is reported at once, and one that never listens still fails its
/// test by name.
pub const LISTEN_WAIT: Duration = Duration::from_secs(120);
