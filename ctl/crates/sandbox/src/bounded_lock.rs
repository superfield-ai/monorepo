//! A lock wait that ends (`flowd-tenant-isolation-and-merge-lock-leak`).
//!
//! `flock` blocks for as long as any holder keeps the lock. One consumer's
//! stuck holder must not stall another consumer's run forever, so a node-wide
//! lock (the cpu-cap lock, the image prune gate) is taken by polling
//! `try_lock` up to a bound, then refused by naming the lock and the wait.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant};

/// How a lock is wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    Shared,
    Exclusive,
}

const POLL: Duration = Duration::from_millis(20);

/// Lock `file` in `mode`, polling for at most `wait`. A lock still held past
/// the bound is refused by name: `path` and the wait are in the message.
pub fn lock_bounded(
    file: &File,
    mode: LockMode,
    wait: Duration,
    path: &Path,
) -> Result<(), String> {
    let deadline = Instant::now() + wait;
    loop {
        let attempt = match mode {
            LockMode::Shared => file.try_lock_shared(),
            LockMode::Exclusive => file.try_lock(),
        };
        match attempt {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "{} is held by another process and was not released within {} s; \
                         refusing to wait on it any longer",
                        path.display(),
                        wait.as_secs_f64()
                    ));
                }
                std::thread::sleep(POLL);
            }
            Err(TryLockError::Error(e)) => {
                return Err(format!("cannot lock {}: {e}", path.display()));
            }
        }
    }
}
