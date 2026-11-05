//! Probe for melt-etl's `store` split (melt/docs/design/etl.md). melt-etl's test `no_store_probe` runs `cargo tree`
//! and `cargo test` on this crate. It is its own Cargo workspace and takes melt-etl with default features off, the
//! way a database-free worker does, so melt-pg, melt-cred, and melt-auth must not be in its tree.

use melt_etl::http::{HttpApiConfig, HttpApiSource, IdentitySource};
use melt_etl::{Config, Cursor, Fetched, Item, Source, SourceError, VecSource};

/// Lists every item a source has after `after`, the way a worker pages through a source.
pub fn list_all(
    source: &mut dyn Source,
    after: Cursor,
    page: usize,
) -> Result<Vec<Item>, SourceError> {
    let mut out = Vec::new();
    let mut at = after;
    loop {
        let batch = source.fetch_after(at, page)?;
        let Some(last) = batch.last() else {
            return Ok(out);
        };
        at = last.cursor();
        for f in batch {
            if let Fetched::Ok(item) = f {
                out.push(item);
            }
        }
    }
}

/// Builds an HTTP API source and checks a runner config against it, with no database in reach.
pub fn http_source(
    list_url: &str,
    max_overlap: i64,
    overlap: i64,
) -> Result<HttpApiSource, String> {
    let source = HttpApiSource::new(HttpApiConfig {
        max_overlap,
        ..HttpApiConfig::new("probe", list_url, IdentitySource::Fixed("v1".into()))
    })?;
    source.check_runner_config(&Config {
        overlap,
        ..Config::new("unused-without-store")
    })?;
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_lists_a_source_without_the_store() {
        let mut source = VecSource::numbered("probe", "v1", 7);
        let items = list_all(&mut source, Cursor::START, 3).unwrap();
        assert_eq!(items.len(), 7);
        assert_eq!(source.identity().unwrap(), "v1");
    }

    #[test]
    fn the_http_source_and_its_overlap_check_build_without_the_store() {
        let source = http_source("http://127.0.0.1/items", 5, 5).unwrap();
        assert_eq!(source.key(), "http:probe");
        let refused = http_source("http://127.0.0.1/items", 5, 6).unwrap_err();
        assert!(refused.contains("max_overlap"), "{refused}");
    }
}
