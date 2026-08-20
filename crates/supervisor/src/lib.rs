//! Superfield auto-supervisor: manages the forge auto-loop as a supervised daemon.
//!
//! Spawns `forgectl auto-loop` (or tick) as a subprocess, monitors for crashes
//! with exponential backoff restart, enforces resource quotas, and supports
//! swapping the vendor binary.
//!
//! This is a stub for future implementation.

use serde::{Deserialize, Serialize};

/// Configuration for the supervisor daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorConfig {
    /// How many times to restart the vendor before giving up.
    pub max_restarts: u32,
    /// Initial backoff in seconds; doubles after each restart.
    pub initial_backoff_secs: u64,
    /// Maximum backoff cap in seconds.
    pub max_backoff_secs: u64,
    /// Wall-clock timeout for each tick iteration (seconds).
    pub tick_timeout_secs: u64,
    /// Maximum memory budget for the supervised process (bytes).
    pub memory_limit_bytes: Option<u64>,
    /// The vendor binary to run (default: "forgectl").
    pub vendor_binary: String,
    /// Arguments to pass to the vendor binary (default: ["auto-loop", "--max", "0"]).
    pub vendor_args: Vec<String>,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            max_restarts: 5,
            initial_backoff_secs: 2,
            max_backoff_secs: 300,
            tick_timeout_secs: 600,
            memory_limit_bytes: None,
            vendor_binary: "forgectl".to_string(),
            vendor_args: vec!["auto-loop".to_string(), "--max".to_string(), "0".to_string()],
        }
    }
}

/// Status of the supervised process.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorStatus {
    pub running: bool,
    pub restart_count: u32,
    pub current_backoff_secs: u64,
    pub uptime_secs: u64,
}

// TODO: implement process spawning, monitoring, restart logic
