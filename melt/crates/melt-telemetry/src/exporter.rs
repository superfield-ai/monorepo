//! The buffered exporter on `melt-pg`. The queue and writer thread live in `anomaly::exporter`.
//!
//! The disable guard builds no store and no thread, so it writes zero rows (OBS-D-004).

use crate::store::Store;
use anomaly::exporter as inner;
use anomaly::model::Row;
use melt_core::Config;
use std::ops::Deref;
use std::time::Duration;

pub use anomaly::exporter::{Delivery, ExporterConfig, Sink, Stats};

/// Set to any non-empty value to turn telemetry off.
pub const DISABLE_KEY: &str = "MELT_TELEMETRY_DISABLED";

pub struct Exporter(inner::Exporter);

impl Exporter {
    pub fn start(store: Store, cfg: ExporterConfig) -> Exporter {
        Exporter(inner::Exporter::start(store.inner, cfg))
    }

    /// An exporter that accepts and discards everything. No store, no thread.
    pub fn disabled() -> Exporter {
        Exporter(inner::Exporter::disabled())
    }

    /// Honour the disable guard. The store is only built when telemetry is on.
    pub fn from_config(
        config: &Config,
        store: impl FnOnce() -> Store,
        cfg: ExporterConfig,
    ) -> Exporter {
        match config.require(DISABLE_KEY) {
            Ok(_) => Exporter::disabled(),
            Err(_) => Exporter::start(store(), cfg),
        }
    }

    /// Queue a row. Never blocks on the database.
    pub fn submit(&self, row: Row) -> bool {
        self.0.submit(row)
    }

    /// Write everything queued now, waiting up to `wait`. Returns true if the queue drained.
    pub fn flush(&self, wait: Duration) -> bool {
        self.0.flush(wait)
    }

    /// Stop accepting rows, write what is queued, and join the writer.
    pub fn shutdown(self) {
        self.0.shutdown()
    }
}

impl Deref for Exporter {
    type Target = inner::Exporter;

    fn deref(&self) -> &inner::Exporter {
        &self.0
    }
}

impl anomaly::bridge::RowSink for Exporter {
    fn submit(&self, row: Row) -> bool {
        Exporter::submit(self, row)
    }
}
