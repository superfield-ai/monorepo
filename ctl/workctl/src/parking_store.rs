//! Durable parking records: *why* a feature is waiting, and *what* would let
//! it be tried again.
//!
//! Before `workctl-parking`, `workctl run` kept everything about a refused or
//! busy feature in process memory (`RetryState`, `needs_operator`), so a
//! restart forgot it and immediately re-ran the same refusal from attempt
//! zero, and even within one process nothing distinguished "the forge is busy,
//! try again shortly" from "flowd denied this and will keep denying it until
//! an operator changes the policy". This store is the durable record of that
//! distinction, sitting beside the plan store as `<db-path>.parking-store.json`
//! — the same sibling-path convention `execution_store.rs` uses, locked and
//! written with the same primitives (`acquire_lock`/`read_records`/
//! `write_records`, shared from that module) so the two cannot drift apart in
//! how they serialize concurrent writers.
//!
//! ## The contract, in one paragraph
//!
//! A [`ParkedRecord`] names the feature and execution, a typed
//! [`ParkReason`], a **causal fingerprint** (a hash of the refusal's inputs —
//! see [`fingerprint`]), the last attempt time, the [`RetryPolicy`] that
//! governs when it may be retried, and an evidence link (a log path or
//! operation id). Selection asks [`ParkedRecord::resume_trigger`] with the
//! fingerprint the *current* inputs would produce: a changed fingerprint
//! resumes at once (the thing that caused the refusal moved), an unchanged one
//! waits for the policy's own clock — a bounded jittered backoff for `Busy`, a
//! long periodic probe for everything else. The probe is what covers a missed
//! notification: workctl cannot observe every input (flowd's policy file is
//! not readable from here), so an unchanged fingerprint is still re-tried
//! eventually, bounded, never in a tight loop.

use crate::execution_store::{acquire_lock, read_records, write_records};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Why a feature was parked. Each variant maps to exactly one
/// [`RetryPolicy`] shape through [`ParkReason::default_policy`]; the mapping
/// is the acceptance criterion, spelled out rather than configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ParkReason {
    /// Something transient holds the feature: another process's claim, the
    /// forge binary briefly unreachable. Bounded jittered backoff.
    Busy,
    /// flowd (or the forge on its behalf) denied the action under the
    /// current policy/grants. Waits for a policy revision.
    PolicyDenied,
    /// The spec itself is unactionable (gone from the plan, draft, invalid).
    /// Waits for a spec revision.
    InvalidSpec,
    /// Attempts complete but change nothing the forge can observe. Waits for
    /// changed inputs or an operator.
    Spin,
    /// The vendor ran out of quota/rate budget. Bounded backoff, longer than
    /// `Busy`'s.
    VendorExhausted,
    /// `forgectl merge-feature` exited non-zero and said why: a gate the
    /// forge holds shut, not a vendor or policy problem. Waits for changed
    /// inputs (a re-sync, a new head) or an operator.
    MergeRefused,
    /// A refusal this harness could not classify. Treated like `Spin`: a
    /// changed fingerprint or a slow probe.
    Unknown,
}

impl ParkReason {
    /// Stable short name, used both for printing and as a fingerprint input.
    pub fn as_str(self) -> &'static str {
        match self {
            ParkReason::Busy => "busy",
            ParkReason::PolicyDenied => "policy-denied",
            ParkReason::InvalidSpec => "invalid-spec",
            ParkReason::Spin => "spin",
            ParkReason::VendorExhausted => "vendor-exhausted",
            ParkReason::MergeRefused => "merge-refused",
            ParkReason::Unknown => "unknown",
        }
    }

    /// Every reason an operator may name, in the order `workctl unpark
    /// --reason`'s own error lists them.
    pub const ALL: [ParkReason; 7] = [
        ParkReason::Busy,
        ParkReason::PolicyDenied,
        ParkReason::InvalidSpec,
        ParkReason::Spin,
        ParkReason::VendorExhausted,
        ParkReason::MergeRefused,
        ParkReason::Unknown,
    ];

    /// The reverse of [`ParkReason::as_str`], for `workctl unpark --reason`.
    /// The error lists every accepted name: an operator reaching for this
    /// command is recovering from something, and guessing at a spelling is
    /// how the 22 October recovery broke the files a second time.
    pub fn parse(text: &str) -> Result<ParkReason, String> {
        ParkReason::ALL
            .iter()
            .copied()
            .find(|r| r.as_str() == text)
            .ok_or_else(|| {
                let names: Vec<&str> = ParkReason::ALL.iter().map(|r| r.as_str()).collect();
                format!("unknown park reason {:?}. One of: {}", text, names.join(", "))
            })
    }

    /// The retry policy each reason gets. `base_secs` scales the `Busy`
    /// backoff (callers pass their idle cadence) and `probe_secs` is the slow
    /// periodic re-check every waiting variant falls back to.
    pub fn default_policy(self, base_secs: u64, probe_secs: u64) -> RetryPolicy {
        let base = base_secs.max(1);
        let probe = probe_secs.max(1);
        match self {
            ParkReason::Busy => RetryPolicy::Backoff {
                base_secs: base,
                cap_secs: base.saturating_mul(16).min(probe.max(base)),
            },
            ParkReason::VendorExhausted => RetryPolicy::Backoff {
                base_secs: base.saturating_mul(4),
                cap_secs: probe.max(base.saturating_mul(4)),
            },
            ParkReason::PolicyDenied => RetryPolicy::AwaitPolicyRevision { probe_secs: probe },
            ParkReason::InvalidSpec => RetryPolicy::AwaitSpecRevision { probe_secs: probe },
            ParkReason::Spin | ParkReason::MergeRefused | ParkReason::Unknown => RetryPolicy::AwaitInputsOrOperator { probe_secs: probe },
        }
    }
}

/// When a parked feature may be tried again. Every variant is bounded: none
/// of them means "never".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RetryPolicy {
    /// `base_secs * 2^(attempts-1)`, capped at `cap_secs`, with deterministic
    /// jitter in `[delay/2, delay]` — see [`ParkedRecord::retry_after`].
    Backoff { base_secs: u64, cap_secs: u64 },
    /// Resume when the policy fingerprint changes; otherwise probe every
    /// `probe_secs`.
    AwaitPolicyRevision { probe_secs: u64 },
    /// Resume when the spec fingerprint changes; otherwise probe every
    /// `probe_secs`.
    AwaitSpecRevision { probe_secs: u64 },
    /// Resume when the observable inputs change (or an operator releases the
    /// record); otherwise probe every `probe_secs`.
    AwaitInputsOrOperator { probe_secs: u64 },
    /// Resume no earlier than a known clock time, and past it probe every
    /// `probe_secs` in case that time was wrong.
    ///
    /// Nothing writes this any more: it was how `workctl run` parked a
    /// feature in front of an exhausted vendor policy until
    /// `ctl-vendor-breaker-operator-controls` made the loop pause instead of
    /// parking anything (see `continuous.rs`). Kept because records written
    /// by older builds are still on disk and must still read back, and still
    /// come back when they say they will.
    NotBefore { at_secs: u64, probe_secs: u64 },
}

/// What let a parked feature back into selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeTrigger {
    /// The current inputs no longer fingerprint the same as the refusal did.
    InputsChanged,
    /// A `Busy`/`VendorExhausted` backoff ran out.
    BackoffElapsed,
    /// The slow periodic probe is due, inputs unchanged — a bounded re-check
    /// for a notification this harness may have missed.
    ProbeDue,
}

/// One parked feature's durable state, keyed by feature id in
/// [`ParkingStore`]'s file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParkedRecord {
    pub feature_id: String,
    /// The execution that hit the refusal, when one existed (`None` for a
    /// refusal that happened before any execution started, e.g. a claim lost
    /// to another process).
    pub exec_id: Option<String>,
    pub reason: ParkReason,
    /// Hash of the refusal's causal inputs — see [`fingerprint`]. Two parks
    /// with the same fingerprint are the same refusal.
    pub fingerprint: String,
    /// How many times this same fingerprint has been parked in a row. Drives
    /// the backoff exponent; reset by a changed fingerprint.
    pub attempts: u32,
    pub first_parked_at: u64,
    pub last_attempt_at: u64,
    pub retry_policy: RetryPolicy,
    /// Where to look: a log path, an operation id, or the refusal text when
    /// nothing better exists.
    pub evidence: Option<String>,
}

impl ParkedRecord {
    /// The earliest time the policy's own clock allows a retry, ignoring any
    /// fingerprint change. Jitter is derived from the fingerprint and attempt
    /// count rather than a RNG so a record reads the same from every process
    /// and every test — the point of jitter here is to de-synchronize many
    /// parked features from one another, which a per-record hash does.
    pub fn retry_after(&self) -> u64 {
        match self.retry_policy {
            RetryPolicy::Backoff { base_secs, cap_secs } => {
                let shift = self.attempts.saturating_sub(1).min(63);
                let full = base_secs.saturating_mul(1u64 << shift).min(cap_secs.max(base_secs));
                let jitter_span = full / 2;
                let jitter = if jitter_span == 0 {
                    0
                } else {
                    fnv1a(&[self.fingerprint.as_str(), &self.attempts.to_string()]) % (jitter_span + 1)
                };
                self.last_attempt_at.saturating_add(full - jitter)
            }
            RetryPolicy::AwaitPolicyRevision { probe_secs }
            | RetryPolicy::AwaitSpecRevision { probe_secs }
            | RetryPolicy::AwaitInputsOrOperator { probe_secs } => self.last_attempt_at.saturating_add(probe_secs),
            RetryPolicy::NotBefore { at_secs, probe_secs } => {
                if at_secs > self.last_attempt_at {
                    at_secs
                } else {
                    self.last_attempt_at.saturating_add(probe_secs)
                }
            }
        }
    }

    /// Whether this feature may be selected at `now`, given the fingerprint
    /// its current inputs produce, and why. `None` means still parked.
    pub fn resume_trigger(&self, now: u64, current_fingerprint: &str) -> Option<ResumeTrigger> {
        if current_fingerprint != self.fingerprint {
            return Some(ResumeTrigger::InputsChanged);
        }
        if now < self.retry_after() {
            return None;
        }
        Some(match self.retry_policy {
            RetryPolicy::Backoff { .. } | RetryPolicy::NotBefore { .. } => ResumeTrigger::BackoffElapsed,
            _ => ResumeTrigger::ProbeDue,
        })
    }
}

/// Handle to the parking store for one plan store path. Cheap to construct,
/// like `ExecutionStore`.
pub struct ParkingStore {
    data_path: PathBuf,
    lock_path: PathBuf,
}

impl ParkingStore {
    pub fn at(db_path: &Path) -> Self {
        let mut data = db_path.as_os_str().to_os_string();
        data.push(".parking-store.json");
        let mut lock = db_path.as_os_str().to_os_string();
        lock.push(".parking-store.lock");
        ParkingStore {
            data_path: PathBuf::from(data),
            lock_path: PathBuf::from(lock),
        }
    }

    /// Park `feature_id`. An existing record with the *same* fingerprint is
    /// renewed in place — attempts incremented, `last_attempt_at` moved,
    /// `first_parked_at` kept — so its backoff grows instead of restarting; a
    /// different fingerprint (or no record) starts fresh at attempt 1. Returns
    /// the record as written.
    #[allow(clippy::too_many_arguments)]
    pub fn park(
        &self,
        feature_id: &str,
        exec_id: Option<String>,
        reason: ParkReason,
        fingerprint: String,
        now: u64,
        retry_policy: RetryPolicy,
        evidence: Option<String>,
    ) -> Result<ParkedRecord, String> {
        self.with_locked(|records| {
            let renewed = records
                .get(feature_id)
                .filter(|r| r.fingerprint == fingerprint && r.reason == reason)
                .map(|r| (r.attempts.saturating_add(1), r.first_parked_at));
            let (attempts, first_parked_at) = renewed.unwrap_or((1, now));
            let record = ParkedRecord {
                feature_id: feature_id.to_string(),
                exec_id,
                reason,
                fingerprint,
                attempts,
                first_parked_at,
                last_attempt_at: now,
                retry_policy,
                evidence,
            };
            records.insert(feature_id.to_string(), record.clone());
            record
        })
    }

    /// Where the records live — the evidence link an operator opens.
    pub fn data_path(&self) -> &Path {
        &self.data_path
    }

    /// Drop the record: the feature progressed, or an operator released it.
    pub fn release(&self, feature_id: &str) -> Result<bool, String> {
        self.with_locked(|records| records.remove(feature_id).is_some())
    }

    /// Drop every record parked for `reason` — `workctl unpark --reason`.
    /// Returns the records it released, so the command can name each one.
    ///
    /// One lock for the whole sweep: a vendor outage parks features one at a
    /// time, and releasing them one command at a time is what made the 22
    /// October recovery twelve hand-edits long.
    pub fn release_reason(&self, reason: ParkReason) -> Result<Vec<ParkedRecord>, String> {
        self.with_locked(|records| {
            let hit: Vec<ParkedRecord> = records.values().filter(|r| r.reason == reason).cloned().collect();
            for record in &hit {
                records.remove(&record.feature_id);
            }
            hit
        })
    }

    pub fn get(&self, feature_id: &str) -> Result<Option<ParkedRecord>, String> {
        self.read_locked(|records| records.get(feature_id).cloned())
    }

    /// Every parked record, by feature id.
    pub fn all(&self) -> Result<Vec<ParkedRecord>, String> {
        self.read_locked(|records| {
            let mut out: Vec<ParkedRecord> = records.values().cloned().collect();
            out.sort_by(|a, b| a.feature_id.cmp(&b.feature_id));
            out
        })
    }

    fn with_locked<T>(&self, f: impl FnOnce(&mut HashMap<String, ParkedRecord>) -> T) -> Result<T, String> {
        let _guard = acquire_lock(&self.lock_path)?;
        let mut records = read_records(&self.data_path)?;
        let result = f(&mut records);
        write_records(&self.data_path, &records)?;
        Ok(result)
    }

    /// Read under the lock without writing the file back, for the questions —
    /// `get`, `all` — that only ask. The loop asks once per cycle per
    /// candidate, and an operator asks whenever something looks stuck;
    /// neither should be able to rewrite the record it is reading.
    fn read_locked<T>(&self, f: impl FnOnce(&HashMap<String, ParkedRecord>) -> T) -> Result<T, String> {
        let _guard = acquire_lock(&self.lock_path)?;
        let records: HashMap<String, ParkedRecord> = read_records(&self.data_path)?;
        Ok(f(&records))
    }
}

/// The causal fingerprint of a refusal: a stable hash over its inputs, as
/// hex. FNV-1a rather than `DefaultHasher` because the record is durable and
/// read back by later builds — `DefaultHasher`'s algorithm is explicitly not
/// stable across Rust versions, and a silently different hash after an
/// upgrade would read as "inputs changed" and retry every parked refusal at
/// once. Parts are length-prefixed so `["ab","c"]` and `["a","bc"]` differ.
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

#[cfg(test)]
mod tests {
    include!("tests/parking_store.rs");
}
