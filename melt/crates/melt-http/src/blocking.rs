//! Bounded blocking dispatch: run blocking work off the async executor, at most `limit` jobs at once,
//! with jobs that share a key run one at a time in submission order.
//!
//! A handler that calls blocking code (a database query, a long evaluation) hands it to [`Dispatch::run`]. The
//! async task waits without holding a runtime worker.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

/// Why a dispatched job produced no value.
#[derive(Debug, PartialEq, Eq)]
pub enum DispatchError {
    /// The job panicked. Its key stays usable.
    Panicked,
    /// The runtime shut down before the job finished.
    Cancelled,
}

impl fmt::Display for DispatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DispatchError::Panicked => write!(f, "the blocking job panicked"),
            DispatchError::Cancelled => write!(f, "the blocking job was cancelled"),
        }
    }
}

impl std::error::Error for DispatchError {}

type KeyLocks = Mutex<HashMap<String, Arc<AsyncMutex<()>>>>;

/// Cheap to clone. Clones share the limit and the key locks.
#[derive(Clone)]
pub struct Dispatch {
    permits: Arc<Semaphore>,
    keys: Arc<KeyLocks>,
}

impl Dispatch {
    /// `limit` is the most jobs running at once, across all keys. It must be at least 1.
    pub fn new(limit: usize) -> Dispatch {
        assert!(limit >= 1, "a dispatch limit of 0 would never run a job");
        Dispatch {
            permits: Arc::new(Semaphore::new(limit)),
            keys: Arc::default(),
        }
    }

    /// Run `job` on the blocking pool. Jobs on the same `key` never overlap and start in the order `run` was called.
    /// A job waiting for its key holds no permit, so a slow key cannot starve other keys.
    pub async fn run<T, F>(&self, key: &str, job: F) -> Result<T, DispatchError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let lock = self
            .keys
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(key.to_string())
            .or_default()
            .clone();
        let turn = lock.lock().await;
        let outcome = self.run_bounded(job).await;
        drop(turn);
        self.forget_idle(key, lock);
        outcome
    }

    async fn run_bounded<T, F>(&self, job: F) -> Result<T, DispatchError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| DispatchError::Cancelled)?;
        let joined = tokio::task::spawn_blocking(move || {
            let value = job();
            drop(permit);
            value
        })
        .await;
        joined.map_err(|e| {
            if e.is_panic() {
                DispatchError::Panicked
            } else {
                DispatchError::Cancelled
            }
        })
    }

    /// Drops a key's lock once nobody waits on it, so the map does not grow with every key ever seen.
    fn forget_idle(&self, key: &str, ours: Arc<AsyncMutex<()>>) {
        let mut keys = self.keys.lock().unwrap_or_else(|p| p.into_inner());
        // The map holds one reference and `ours` holds one. Any more is a waiter.
        if Arc::strong_count(&ours) == 2 {
            keys.remove(key);
        }
    }

    /// Keys with a lock right now: running or waiting. Zero when idle.
    pub fn active_keys(&self) -> usize {
        self.keys.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}
