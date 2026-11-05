//! The runner's settings, and the id escaping every adapter shares. Neither touches a database.
//!
//! This module builds with the `store` feature off, so a database-free worker can hold a `Config` and ask a source
//! whether it accepts it (`http::HttpApiSource::check_runner_config`) without melt-pg in its tree. The runner that
//! reads a `Config` (`runner::Runner`) needs `store`. `runner` re-exports these names, so `melt_etl::runner::Config`
//! still works.

use std::time::Duration;

/// Limits on one run, so it cannot run away (ETL-T-008, ETL-D-012). Any limit ends the run cleanly after a commit.
#[derive(Debug, Clone, Copy, Default)]
pub struct Budget {
    pub max_items: Option<u64>,
    pub max_duration: Option<Duration>,
    /// Checked between batches, so a run may pass it by up to one batch.
    pub max_bytes: Option<u64>,
}

/// What to do with an item that cannot be read (ETL-D-006).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoisonPolicy {
    /// Record it, move past it, and keep going.
    Quarantine,
    /// Stop the stream at it. The cursor stays just before it until an operator decides.
    Halt,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub batch: usize,
    /// Re-read this many positions behind the committed cursor every run. Duplicates are absorbed by the sink (ETL-D-005).
    pub overlap: i64,
    pub budget: Budget,
    pub poison: PoisonPolicy,
    /// The KMS key id that encrypts landed payloads (ETL-C-010).
    pub kms_key_id: String,
}

impl Config {
    pub fn new(kms_key_id: &str) -> Config {
        Config {
            batch: 100,
            overlap: 0,
            budget: Budget::default(),
            poison: PoisonPolicy::Quarantine,
            kms_key_id: kms_key_id.into(),
        }
    }
}

pub(crate) fn escape_component(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace(':', "%3A")
        .replace('|', "%7C")
}
