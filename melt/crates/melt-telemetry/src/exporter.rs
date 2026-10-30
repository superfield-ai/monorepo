//! The buffered exporter on `melt-pg`. The queue and writer thread live in `anomaly::exporter`.
//!
//! The disable guard builds no store and no thread, so it writes zero rows (OBS-D-004).

use crate::store::Store;
use anomaly::exporter as inner;
use anomaly::model::Row;
use melt_core::Config;
use std::ops::Deref;
use std::time::Duration;

pub use anomaly::exporter::Exporter as OtlpExporter;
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

/// An exporter that posts OTLP JSON to the receiver at `endpoint`, authenticated by the bearer `token`.
///
/// `endpoint` is the receiver's base URL, such as `https://platform.example/v1/telemetry`. The signal paths are
/// appended. The token goes in the `Authorization` header and nowhere else. A plain `http://` endpoint is accepted
/// only for a loopback host, so a token never crosses a network in the clear. The exporter only queues, so a
/// receiver that is down or slow never delays the caller. Its failures are counted in [`Stats`].
pub fn to_otlp(
    endpoint: &str,
    token: &str,
    cfg: ExporterConfig,
) -> Result<OtlpExporter, String> {
    if !endpoint_is_safe(endpoint) {
        return Err(format!(
            "{endpoint}: a plain http endpoint is accepted only for a loopback host, so a token never crosses a network in the clear"
        ));
    }
    if token.is_empty() || token.contains(['\r', '\n', '\0']) {
        return Err("the OTLP token must be one non-empty line".into());
    }
    let mut http = anomaly::otlp::OtlpHttpConfig::new(endpoint);
    http.headers
        .push(("Authorization".into(), format!("Bearer {token}")));
    Ok(OtlpExporter::start_with(
        anomaly::otlp::OtlpHttp::new(http)?,
        cfg,
    ))
}

/// Whether `endpoint` may carry a bearer token: https, or http to a loopback host.
pub fn endpoint_is_safe(endpoint: &str) -> bool {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, h)| h);
    let host = if let Some(v6) = host.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        host.split(':').next().unwrap_or("")
    };
    match scheme {
        "https" => !host.is_empty(),
        "http" => matches!(host, "localhost" | "127.0.0.1" | "::1"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::endpoint_is_safe;

    #[test]
    fn a_token_goes_only_over_https_or_loopback() {
        assert!(endpoint_is_safe("https://platform.example/v1/telemetry"));
        assert!(endpoint_is_safe("http://127.0.0.1:4318/v1/telemetry"));
        assert!(endpoint_is_safe("http://localhost/v1"));
        assert!(endpoint_is_safe("http://[::1]:80"));
        assert!(!endpoint_is_safe("http://platform.example/v1/telemetry"));
        assert!(!endpoint_is_safe("http://127.0.0.1.evil.example/"));
        assert!(!endpoint_is_safe("http://user@evil.example:80/"));
        assert!(!endpoint_is_safe("ftp://localhost"));
        assert!(!endpoint_is_safe("localhost:4318"));
    }
}
