//! `forge-rustc-cache stats`: what the store holds and what it has done.

use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub hits: u64,
    pub misses: u64,
    pub hit_bytes: u64,
    pub stored_bytes: u64,
    pub passthrough: BTreeMap<String, u64>,
}

/// Fold `events.log` lines (`kind\tdetail\tbytes`).
pub fn counts(log: &str) -> Counts {
    let mut c = Counts::default();
    for line in log.lines() {
        let mut f = line.split('\t');
        let (kind, detail, bytes) = (f.next(), f.next(), f.next());
        let bytes: u64 = bytes.and_then(|b| b.parse().ok()).unwrap_or(0);
        match kind {
            Some("hit") => {
                c.hits += 1;
                c.hit_bytes += bytes;
            }
            Some("miss") => {
                c.misses += 1;
                c.stored_bytes += bytes;
            }
            Some("pass") => {
                *c.passthrough
                    .entry(detail.unwrap_or("?").to_string())
                    .or_insert(0) += 1;
            }
            _ => {}
        }
    }
    c
}

/// `superfield-shared-compile-cache`: the same fold per build (the fourth
/// field, the cargo pid), most recent build last. Lines without one are a
/// single group named `-`.
pub fn builds(log: &str) -> Vec<(String, Counts)> {
    let mut order: Vec<String> = Vec::new();
    let mut lines: BTreeMap<String, String> = BTreeMap::new();
    for line in log.lines() {
        let id = line.split('\t').nth(3).unwrap_or("-").to_string();
        if let Some(i) = order.iter().position(|o| *o == id) {
            order.remove(i);
        }
        order.push(id.clone());
        let text = lines.entry(id).or_default();
        text.push_str(line);
        text.push('\n');
    }
    order
        .into_iter()
        .map(|id| {
            let c = counts(&lines[&id]);
            (id, c)
        })
        .collect()
}

fn tree_bytes(dir: &Path) -> (u64, u64) {
    let (mut bytes, mut entries) = (0, 0);
    let Ok(rd) = std::fs::read_dir(dir.join("entries")) else {
        return (0, 0);
    };
    for shard in rd.flatten() {
        let Ok(rd) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for entry in rd.flatten() {
            entries += 1;
            if let Ok(files) = std::fs::read_dir(entry.path()) {
                bytes += files
                    .flatten()
                    .filter_map(|f| f.metadata().ok())
                    .map(|m| m.len())
                    .sum::<u64>();
            }
        }
    }
    (bytes, entries)
}

/// The report: one `key value` line each, easy to read and to parse.
pub fn report(dir: &Path) -> String {
    let log = std::fs::read_to_string(crate::run::events_path(dir)).unwrap_or_default();
    let c = counts(&log);
    let (bytes, entries) = tree_bytes(dir);
    let mut out = String::new();
    out.push_str(&format!("rustc_cache_entries {entries}\n"));
    out.push_str(&format!("rustc_cache_store_bytes {bytes}\n"));
    out.push_str(&format!("rustc_cache_hits {}\n", c.hits));
    out.push_str(&format!("rustc_cache_misses {}\n", c.misses));
    out.push_str(&format!("rustc_cache_hit_bytes {}\n", c.hit_bytes));
    out.push_str(&format!("rustc_cache_stored_bytes {}\n", c.stored_bytes));
    for (reason, n) in &c.passthrough {
        out.push_str(&format!("rustc_cache_passthrough {reason} {n}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_fold_into_counts_and_reasons() {
        let c = counts("hit\ta\t10\nmiss\tb\t30\nmiss\tc\t5\npass\ttest-harness\t-\npass\ttest-harness\t-\npass\tquery\t-\n");
        assert_eq!(
            (c.hits, c.misses, c.hit_bytes, c.stored_bytes),
            (1, 2, 10, 35)
        );
        assert_eq!(c.passthrough["test-harness"], 2);
        assert_eq!(c.passthrough["query"], 1);
    }

    #[test]
    fn builds_group_by_cargo_pid_most_recent_last() {
        let b = builds("miss\ta\t1\t10\nhit\tb\t2\t20\nhit\tc\t3\t10\nhit\td\t4\t20\n");
        assert_eq!(b.len(), 2);
        assert_eq!((b[0].0.as_str(), b[0].1.hits, b[0].1.misses), ("10", 1, 1));
        assert_eq!((b[1].0.as_str(), b[1].1.hits, b[1].1.misses), ("20", 2, 0));
    }
}
