//! `forge-rustc-cache stats`: what the store holds and what it has done.

use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub hits: u64,
    /// The hits served from the read-only store (`FORGE_RUSTC_CACHE_READ_ONLY_DIR`).
    pub read_only_hits: u64,
    pub misses: u64,
    pub hit_bytes: u64,
    pub stored_bytes: u64,
    /// Files restored per method across the hits (the `restore` event field).
    pub restored: crate::store::RestoreCounts,
    pub passthrough: BTreeMap<String, u64>,
    /// `restore-failed` passthroughs by failure kind (the sixth field:
    /// `writable`, `not-found`, `invalid`, `io`; `unknown` for a line written
    /// before the field existed).
    pub restore_failed: BTreeMap<String, u64>,
}

/// Fold `events.log` lines (`kind\tdetail\tbytes[\tbuild[\tsource]]`).
pub fn counts(log: &str) -> Counts {
    let mut c = Counts::default();
    for line in log.lines() {
        let mut f = line.split('\t');
        let (kind, detail, bytes) = (f.next(), f.next(), f.next());
        let source = f.nth(1);
        let restore = f.next();
        let bytes: u64 = bytes.and_then(|b| b.parse().ok()).unwrap_or(0);
        match kind {
            Some("hit") => {
                c.hits += 1;
                c.hit_bytes += bytes;
                if let Some(r) = restore {
                    let r = crate::store::RestoreCounts::parse(r);
                    c.restored.reflink += r.reflink;
                    c.restored.hardlink += r.hardlink;
                    c.restored.copy += r.copy;
                }
                if source == Some(crate::run::READ_ONLY_SOURCE) {
                    c.read_only_hits += 1;
                }
            }
            Some("miss") => {
                c.misses += 1;
                c.stored_bytes += bytes;
            }
            Some("pass") => {
                *c.passthrough
                    .entry(detail.unwrap_or("?").to_string())
                    .or_insert(0) += 1;
                if detail == Some("restore-failed") {
                    *c.restore_failed
                        .entry(restore.unwrap_or("unknown").to_string())
                        .or_insert(0) += 1;
                }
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
    out.push_str(&format!(
        "rustc_cache_read_only_hits {}\n",
        c.read_only_hits
    ));
    out.push_str(&format!("rustc_cache_misses {}\n", c.misses));
    out.push_str(&format!(
        "rustc_cache_restored_reflink {}\n",
        c.restored.reflink
    ));
    out.push_str(&format!(
        "rustc_cache_restored_hardlink {}\n",
        c.restored.hardlink
    ));
    out.push_str(&format!("rustc_cache_restored_copy {}\n", c.restored.copy));
    out.push_str(&format!("rustc_cache_hit_bytes {}\n", c.hit_bytes));
    out.push_str(&format!("rustc_cache_stored_bytes {}\n", c.stored_bytes));
    for (reason, n) in &c.passthrough {
        out.push_str(&format!("rustc_cache_passthrough {reason} {n}\n"));
    }
    for (kind, n) in &c.restore_failed {
        out.push_str(&format!("rustc_cache_restore_failed {kind} {n}\n"));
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
        assert_eq!(c.read_only_hits, 0);
    }

    #[test]
    fn a_hit_from_the_read_only_store_is_counted_as_one() {
        let c = counts("hit\ta\t10\t7\tread-only\nhit\tb\t5\t7\nmiss\tc\t1\t7\n");
        assert_eq!((c.hits, c.read_only_hits, c.misses), (2, 1, 1));
    }

    #[test]
    fn hits_report_how_they_were_restored() {
        let c = counts(
            "hit\ta\t10\t7\t-\treflink=0,hardlink=3,copy=1\nhit\tb\t5\t7\tread-only\treflink=2,hardlink=0,copy=0\n",
        );
        assert_eq!(
            (c.restored.reflink, c.restored.hardlink, c.restored.copy),
            (2, 3, 1)
        );
        assert_eq!(c.read_only_hits, 1);
    }

    #[test]
    fn restore_failures_are_counted_by_kind() {
        let c = counts(
            "pass\trestore-failed\ta\t7\tread-only\twritable\n\
             pass\trestore-failed\tb\t7\t-\twritable\n\
             pass\trestore-failed\tc\t7\t-\tnot-found\n\
             pass\trestore-failed\td\t7\n\
             pass\tquery\t-\t7\n",
        );
        assert_eq!(c.passthrough["restore-failed"], 4);
        assert_eq!(c.restore_failed["writable"], 2);
        assert_eq!(c.restore_failed["not-found"], 1);
        assert_eq!(c.restore_failed["unknown"], 1);
        assert_eq!(c.restore_failed.len(), 3);
        assert_eq!(c.hits + c.read_only_hits, 0);
    }

    #[test]
    fn builds_group_by_cargo_pid_most_recent_last() {
        let b = builds("miss\ta\t1\t10\nhit\tb\t2\t20\nhit\tc\t3\t10\nhit\td\t4\t20\n");
        assert_eq!(b.len(), 2);
        assert_eq!((b[0].0.as_str(), b[0].1.hits, b[0].1.misses), ("10", 1, 1));
        assert_eq!((b[1].0.as_str(), b[1].1.hits, b[1].1.misses), ("20", 2, 0));
    }
}
