//! `workctl-parking` at the process-supervision layer: a durable record of a
//! vendor refusal, so the *next* supervisor run of the identical command
//! line waits out a bounded backoff instead of re-asking a question whose
//! answer has not changed.
//!
//! This mirrors `workctl/src/parking_store.rs` (same reason enum, same
//! fingerprint function) without sharing code: `workctl` no longer depends
//! on this crate and this crate must not depend on `workctl`, so the two
//! layers each keep a small copy of the contract rather than re-coupling the
//! binaries over it. Keep the two [`ParkReason`] enums identical.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// Why a run was parked. Identical, variant for variant, to
/// `workctl::parking_store::ParkReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ParkReason {
    Busy,
    PolicyDenied,
    InvalidSpec,
    Spin,
    VendorExhausted,
    Unknown,
}

/// The exit code a refusing vendor used, typed. `EXIT_CAPABILITY` is the one
/// code that names its cause; a bare `EXIT_REFUSED` could be a dirty trunk,
/// a merge conflict, or anything else the vendor checked, so it is `Unknown`.
pub fn reason_for_exit(code: i32) -> ParkReason {
    if code == forge_core::exit::EXIT_CAPABILITY {
        ParkReason::PolicyDenied
    } else {
        ParkReason::Unknown
    }
}

/// First wait after a refusal, in seconds; doubles per renewal of the same
/// fingerprint up to [`MAX_BACKOFF_SECS`].
pub const BASE_BACKOFF_SECS: u64 = 60;
/// The bound on how long an unchanged refusal waits between probes: fifteen
/// minutes, matching `workctl run`'s own default park probe.
pub const MAX_BACKOFF_SECS: u64 = 15 * 60;

/// One parked refusal. There is at most one per parking file: a supervisor
/// supervises one command line, so one record describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParkedRefusal {
    pub fingerprint: String,
    pub reason: ParkReason,
    /// Consecutive parks of this same fingerprint.
    pub attempts: u32,
    pub first_parked_at: u64,
    pub last_attempt_at: u64,
    /// Unix time before which `Supervisor::run` will not spawn this
    /// fingerprint again.
    pub retry_after: u64,
    /// What was observed: the binary and the exit code it used.
    pub evidence: String,
}

impl ParkedRefusal {
    pub fn load(path: &Path) -> Result<Option<ParkedRefusal>, String> {
        match std::fs::read_to_string(path) {
            Ok(text) if text.trim().is_empty() => Ok(None),
            Ok(text) => serde_json::from_str(&text)
                .map(Some)
                .map_err(|e| format!("could not parse {}: {}", path.display(), e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("could not read {}: {}", path.display(), e)),
        }
    }

    /// Write (or renew) the record. The same fingerprint renews in place —
    /// attempts incremented, backoff doubled up to the cap, jittered
    /// deterministically from the fingerprint so repeated supervisors do not
    /// all wake at once; a different fingerprint starts fresh.
    pub fn park(
        path: &Path,
        fingerprint: String,
        reason: ParkReason,
        now: u64,
        evidence: String,
    ) -> Result<ParkedRefusal, String> {
        let previous = Self::load(path)?.filter(|r| r.fingerprint == fingerprint);
        let attempts = previous
            .as_ref()
            .map(|r| r.attempts.saturating_add(1))
            .unwrap_or(1);
        let first_parked_at = previous.map(|r| r.first_parked_at).unwrap_or(now);
        let shift = attempts.saturating_sub(1).min(63);
        let full = BASE_BACKOFF_SECS
            .saturating_mul(1u64 << shift)
            .min(MAX_BACKOFF_SECS);
        let jitter = fnv1a(&[fingerprint.as_str(), &attempts.to_string()]) % (full / 2 + 1);
        let record = ParkedRefusal {
            fingerprint,
            reason,
            attempts,
            first_parked_at,
            last_attempt_at: now,
            retry_after: now.saturating_add(full - jitter),
            evidence,
        };
        write_atomically(
            path,
            &serde_json::to_string_pretty(&record).map_err(|e| e.to_string())?,
        )?;
        Ok(record)
    }

    /// Remove the record: the vendor ran successfully.
    pub fn clear(path: &Path) -> Result<(), String> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("could not remove {}: {}", path.display(), e)),
        }
    }
}

fn write_atomically(path: &Path, body: &str) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {}", parent.display(), e))?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(format!(".tmp.{}", std::process::id()));
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, body).map_err(|e| format!("could not write {}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("could not publish {}: {}", path.display(), e))
}

/// Same FNV-1a-over-length-prefixed-parts digest as
/// `workctl::parking_store::fingerprint`, so the two layers' fingerprints
/// read alike in logs. Stable across Rust versions, unlike `DefaultHasher`.
pub fn fingerprint(parts: &[&str]) -> String {
    format!("{:016x}", fnv1a(parts))
}

fn fnv1a(parts: &[&str]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    let mut feed = |bytes: &[u8]| {
        for b in bytes {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(PRIME);
        }
    };
    for part in parts {
        feed(&(part.len() as u64).to_le_bytes());
        feed(part.as_bytes());
    }
    hash
}

/// Current unix time in seconds.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
