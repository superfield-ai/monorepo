//! `superfield-shared-compile-cache`: the store's size budget and its
//! least-recently-used eviction (docs/technical/rustc-cache.md).
//!
//! Insertion makes an entry visible by renaming a whole directory into
//! `entries/`; eviction is the same move backwards. An entry is renamed out
//! of `entries/` into `tmp/` before anything inside it is deleted, so a
//! concurrent reader sees a complete entry or none. A reader that found the
//! entry just before it moved fails its restore and compiles for real.
//!
//! The wrapper runs [`maybe_evict`] after a store: at most once per
//! [`EVICT_INTERVAL_SECS`], and only in the one process that wins
//! [`LOCK_FILE`]. Every other process skips, so no build ever waits.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const BUDGET_ENV: &str = "FORGE_RUSTC_CACHE_BUDGET";
pub const BUDGET_FILE: &str = "budget";
pub const DEFAULT_BUDGET: u64 = 32 << 30;
pub const LOCK_FILE: &str = "evict.lock";
pub const STAMP_FILE: &str = "evict.stamp";
pub const EVICT_INTERVAL_SECS: u64 = 60;
/// A lock this old belongs to an evictor that died.
pub const STALE_LOCK_SECS: u64 = 600;
/// A `tmp/` directory this old belongs to a process that died mid-store.
pub const STALE_TMP_SECS: u64 = 3600;
/// `events.log` is rotated to `events.log.1` past this size.
pub const EVENTS_ROTATE_BYTES: u64 = 8 << 20;

/// `40G`, `512M`, `1T`, `100K` or plain bytes. Powers of 1024.
pub fn parse_size(text: &str) -> Option<u64> {
    let t = text.trim().to_ascii_uppercase();
    let t = t
        .strip_suffix("IB")
        .or_else(|| t.strip_suffix('B'))
        .unwrap_or(&t);
    let (num, mult) = match t.chars().last()? {
        'K' => (&t[..t.len() - 1], 1u64 << 10),
        'M' => (&t[..t.len() - 1], 1 << 20),
        'G' => (&t[..t.len() - 1], 1 << 30),
        'T' => (&t[..t.len() - 1], 1 << 40),
        _ => (t, 1),
    };
    num.trim().parse::<u64>().ok()?.checked_mul(mult)
}

/// The budget in force for `store`: the env, else the `budget` file, else
/// [`DEFAULT_BUDGET`].
pub fn budget(store: &Path) -> u64 {
    if let Some(b) = std::env::var(BUDGET_ENV).ok().and_then(|v| parse_size(&v)) {
        return b;
    }
    std::fs::read_to_string(store.join(BUDGET_FILE))
        .ok()
        .and_then(|t| parse_size(&t))
        .unwrap_or(DEFAULT_BUDGET)
}

pub fn set_budget(store: &Path, bytes: u64) -> std::io::Result<()> {
    std::fs::create_dir_all(store)?;
    let tmp = store.join(format!(".{BUDGET_FILE}.{}", std::process::id()));
    std::fs::write(&tmp, format!("{bytes}\n"))?;
    std::fs::rename(tmp, store.join(BUDGET_FILE))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub dir: PathBuf,
    pub bytes: u64,
    pub last_use: SystemTime,
    /// An output file is writable: changed through a link, so the entry can
    /// no longer be trusted (`rustc-cache-writable-store-files-never-heal`).
    pub writable: bool,
}

/// Every entry in the store, oldest last use first.
pub fn entries(store: &Path) -> Vec<Entry> {
    let mut out = Vec::new();
    let Ok(shards) = std::fs::read_dir(store.join("entries")) else {
        return out;
    };
    for shard in shards.flatten() {
        let Ok(rd) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for e in rd.flatten() {
            let dir = e.path();
            let Ok(files) = std::fs::read_dir(&dir) else {
                continue;
            };
            let (mut bytes, mut writable) = (0, false);
            for f in files.flatten() {
                let Ok(m) = f.metadata() else { continue };
                bytes += m.len();
                writable |= m.is_file()
                    && !m.permissions().readonly()
                    && f.file_name() != crate::store::META;
            }
            let last_use = std::fs::metadata(dir.join(crate::store::META))
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            out.push(Entry {
                dir,
                bytes,
                last_use,
                writable,
            });
        }
    }
    out.sort_by(|a, b| a.last_use.cmp(&b.last_use).then(a.dir.cmp(&b.dir)));
    out
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub removed: u64,
    /// Of `removed`, the entries removed because an output was writable.
    pub removed_writable: u64,
    pub freed_bytes: u64,
    pub kept_bytes: u64,
    pub kept_entries: u64,
}

fn age(p: &Path) -> Option<Duration> {
    let m = std::fs::metadata(p).and_then(|m| m.modified()).ok()?;
    SystemTime::now().duration_since(m).ok()
}

#[cfg(test)]
thread_local! {
    /// Test-only pause point: runs once, after the first file of an evicted
    /// entry is removed, so a test can act as a reader at exactly the moment
    /// an in-place delete would leave a partial entry behind.
    static AFTER_FIRST_REMOVE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

pub(crate) fn remove_tree(dir: &Path) {
    // File by file, in name order, so the pause point above is deterministic.
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    files.sort();
    for (i, f) in files.iter().enumerate() {
        // Store files are read-only; on unix the directory's mode is what
        // matters for removal, but restore write permission for other systems.
        if let Ok(m) = std::fs::metadata(f) {
            let mut perm = m.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = std::fs::set_permissions(f, perm);
        }
        let _ = std::fs::remove_file(f);
        #[cfg(test)]
        if i == 0 {
            if let Some(hook) = AFTER_FIRST_REMOVE.with(|h| h.borrow_mut().take()) {
                hook();
            }
        }
        let _ = i;
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// Take `entry` out of `entries/`. The rename is the removal: after it no
/// reader can find the entry. Returns the directory left to delete.
pub(crate) fn take_out(store: &Path, entry: &Entry, why: &str, n: usize) -> Option<PathBuf> {
    let tmp = store.join("tmp");
    let _ = std::fs::create_dir_all(&tmp);
    let gone = tmp.join(format!("{why}-{}-{n}", std::process::id()));
    std::fs::rename(&entry.dir, &gone).ok().map(|()| gone)
}

/// Drop the record of an entry the budget removed. A record that outlives
/// its entry is harmless: no later entry carries its time.
fn forget(store: &Path, entry: &Entry) {
    if let Some(key) = entry.dir.file_name().and_then(|k| k.to_str()) {
        if key.is_char_boundary(2) {
            crate::uses::forget(store, key);
        }
    }
}

/// Evict least recently used entries until the store fits `budget`.
pub fn evict(store: &Path, budget: u64) -> Report {
    let tmp = store.join("tmp");
    let _ = std::fs::create_dir_all(&tmp);
    // Leftovers of processes that died mid-store (or mid-evict).
    if let Ok(rd) = std::fs::read_dir(&tmp) {
        for e in rd.flatten() {
            if age(&e.path()).is_some_and(|a| a.as_secs() >= STALE_TMP_SECS) {
                remove_tree(&e.path());
            }
        }
    }
    let mut report = Report::default();
    // `rustc-cache-writable-store-files-never-heal`: a hardlinked restore
    // shares the store file's inode, so a `chmod` in a target dir makes the
    // store file writable. Every restore then refuses the entry, and a reader
    // of a read-only mount can never remove it. The host's own pass does,
    // whatever the budget, so a later build stores it again read-only.
    let (bad, all): (Vec<Entry>, Vec<Entry>) = entries(store).into_iter().partition(|e| e.writable);
    for (n, e) in bad.iter().enumerate() {
        if let Some(gone) = take_out(store, e, "writable", n) {
            forget(store, e);
            remove_tree(&gone);
            report.removed += 1;
            report.removed_writable += 1;
            report.freed_bytes += e.bytes;
        }
    }
    let mut total: u64 = all.iter().map(|e| e.bytes).sum();
    for (n, e) in all.iter().enumerate() {
        if total <= budget {
            report.kept_entries = (all.len() - n) as u64;
            break;
        }
        if let Some(gone) = take_out(store, e, "evict", n) {
            forget(store, e);
            remove_tree(&gone);
            report.removed += 1;
            report.freed_bytes += e.bytes;
        }
        total = total.saturating_sub(e.bytes);
    }
    report.kept_bytes = total;
    // Appenders open the log per line, so a rename loses no event.
    let log = store.join("events.log");
    if std::fs::metadata(&log).is_ok_and(|m| m.len() > EVENTS_ROTATE_BYTES) {
        let _ = std::fs::rename(&log, store.join("events.log.1"));
    }
    report
}

/// Evict if this process wins the lock and the last pass is old enough.
/// Never waits: returns `None` when it did not run.
pub fn maybe_evict(store: &Path) -> Option<Report> {
    let stamp = store.join(STAMP_FILE);
    if age(&stamp).is_some_and(|a| a.as_secs() < EVICT_INTERVAL_SECS) {
        return None;
    }
    let lock = store.join(LOCK_FILE);
    let take = || {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .is_ok()
    };
    if !take() {
        if !age(&lock).is_some_and(|a| a.as_secs() >= STALE_LOCK_SECS) {
            return None;
        }
        let _ = std::fs::remove_file(&lock);
        if !take() {
            return None;
        }
    }
    let report = evict(store, budget(store));
    let _ = std::fs::write(&stamp, b"");
    let _ = std::fs::remove_file(&lock);
    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{Meta, Store};

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("forge-rc-evict-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(store: &Store, key: &str, body: &[u8], scratch: &Path) {
        let out = scratch.join(format!("out-{key}"));
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("libx.rlib"), body).unwrap();
        let meta = Meta {
            crate_name: "x".into(),
            outputs: vec!["libx.rlib".into()],
            stderr: String::new(),
            stdout: String::new(),
            rustc_version: "v".into(),
        };
        store.insert(key, &out, &meta, &|_| None).unwrap();
    }

    /// Deterministic reader/evictor interleaving. The reader has found the
    /// entry (lookup done, about to read its files); the evictor is paused
    /// right after removing the entry's first file. A reader must then get
    /// every output or none: never some. An in-place delete leaves the entry
    /// directory in `entries/` with a file missing, which this refuses.
    #[test]
    fn a_reader_paused_mid_eviction_sees_all_of_an_entry_or_none() {
        let d = scratch("pause");
        let store = Store::new(&d.join("s"));
        let out = d.join("out-two");
        std::fs::create_dir_all(&out).unwrap();
        // `a.rlib` sorts before `meta.json` and `b.rmeta`: removed first.
        std::fs::write(out.join("a.rlib"), b"A").unwrap();
        std::fs::write(out.join("b.rmeta"), b"B").unwrap();
        let meta = Meta {
            crate_name: "two".into(),
            outputs: vec!["a.rlib".into(), "b.rmeta".into()],
            stderr: String::new(),
            stdout: String::new(),
            rustc_version: "v".into(),
        };
        let key = "ee55000000";
        store.insert(key, &out, &meta, &|_| None).unwrap();
        // The reader: lookup now, read the files at the pause point.
        let (meta, entry) = store.lookup(key).expect("entry present");
        let seen = std::rc::Rc::new(std::cell::Cell::new(usize::MAX));
        let (seen2, read_dir) = (seen.clone(), d.join("reader"));
        let ran = std::rc::Rc::new(std::cell::Cell::new(false));
        let ran2 = ran.clone();
        AFTER_FIRST_REMOVE.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                ran2.set(true);
                std::fs::create_dir_all(&read_dir).unwrap();
                let ok = meta
                    .outputs
                    .iter()
                    .filter(|o| crate::store::restore(&entry, o, &read_dir).is_ok())
                    .count();
                seen2.set(ok);
            }))
        });
        let r = evict(store.root(), 0);
        assert_eq!(r.removed, 1);
        assert!(ran.get(), "the pause point never ran");
        let ok = seen.get();
        assert!(
            ok == 0 || ok == 2,
            "the reader saw a partial entry: {ok} of 2 outputs restorable mid-eviction"
        );
        assert!(store.lookup(key).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `rustc-cache-writable-store-files-never-heal`: an entry whose output
    /// was made writable through a hardlink is removed by the host's pass at
    /// any budget, and the next store writes it read-only again. Defeat run:
    /// without the writable sweep the entry stays and every restore of it,
    /// read-only ones included, keeps failing as `writable`.
    #[test]
    fn the_pass_removes_an_entry_with_a_writable_output_and_a_store_heals_it() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("writable");
        let store = Store::new(&d.join("s"));
        let (bad, good) = ("ab12000000", "cd34000000");
        put(&store, bad, b"poisoned", &d);
        put(&store, good, b"fine", &d);
        let file = store.entry_dir(bad).join("libx.rlib");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let out = d.join("reader");
        std::fs::create_dir_all(&out).unwrap();
        let e = crate::store::restore_copy(&store.entry_dir(bad), "libx.rlib", &out).unwrap_err();
        assert_eq!(crate::store::failure_kind(&e), "writable");

        let r = evict(store.root(), u64::MAX);
        assert_eq!((r.removed, r.removed_writable), (1, 1), "{r:?}");
        assert!(store.lookup(bad).is_none(), "the writable entry stayed");
        assert!(
            store.lookup(good).is_some(),
            "a read-only entry was removed"
        );

        put(&store, bad, b"poisoned", &d);
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o444, "stored again as {mode:o}");
        crate::store::restore_copy(&store.entry_dir(bad), "libx.rlib", &out).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sizes_parse_in_powers_of_1024() {
        assert_eq!(parse_size("40G"), Some(40 << 30));
        assert_eq!(parse_size("512MiB"), Some(512 << 20));
        assert_eq!(parse_size("7"), Some(7));
        assert_eq!(parse_size("2x"), None);
    }

    #[test]
    fn eviction_removes_the_least_recently_used_until_the_store_fits() {
        let d = scratch("lru");
        let store = Store::new(&d.join("s"));
        let keys = ["aa11", "bb22", "cc33"];
        for (i, k) in keys.iter().enumerate() {
            put(&store, &format!("{k}000000"), &vec![b'x'; 1000], &d);
            let meta = store
                .entry_dir(&format!("{k}000000"))
                .join(crate::store::META);
            let t = SystemTime::now() - Duration::from_secs(1000 - i as u64 * 100);
            std::fs::File::open(meta).unwrap().set_modified(t).unwrap();
        }
        let r = evict(store.root(), 2500);
        assert_eq!(r.removed, 1, "{r:?}");
        assert!(store.lookup("aa11000000").is_none(), "oldest must go");
        assert!(store.lookup("bb22000000").is_some());
        assert!(store.lookup("cc33000000").is_some());
        let r = evict(store.root(), 0);
        assert_eq!((r.removed, r.kept_bytes), (2, 0));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_held_lock_skips_and_a_stale_one_is_taken_over() {
        let d = scratch("lock");
        let store = Store::new(&d.join("s"));
        put(&store, "dd44000000", b"y", &d);
        std::fs::write(store.root().join(BUDGET_FILE), "0").unwrap();
        std::fs::write(store.root().join(LOCK_FILE), b"").unwrap();
        assert!(maybe_evict(store.root()).is_none(), "a live lock must skip");
        assert!(store.lookup("dd44000000").is_some());
        let old = SystemTime::now() - Duration::from_secs(STALE_LOCK_SECS + 5);
        std::fs::File::open(store.root().join(LOCK_FILE))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let r = maybe_evict(store.root()).expect("a stale lock is taken over");
        assert_eq!(r.removed, 1);
        assert!(!store.root().join(LOCK_FILE).exists());
        assert!(
            maybe_evict(store.root()).is_none(),
            "throttled by the stamp"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Readers racing a zero-budget evictor: every restore that succeeds
    /// returns that key's own bytes, never a partial or foreign file.
    #[test]
    fn concurrent_readers_never_see_a_partial_entry() {
        let d = scratch("race");
        let root = d.join("s");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let evictor = {
            let (root, stop) = (root.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    evict(&root, 0);
                }
            })
        };
        let workers: Vec<_> = (0..6)
            .map(|t| {
                let (root, d) = (root.clone(), d.clone());
                std::thread::spawn(move || {
                    let store = Store::new(&root);
                    let mut ok = 0;
                    for n in 0..150 {
                        let key = format!("{:02x}{t}{n:07}", n % 4);
                        let body = key.clone().repeat(3000);
                        let w = d.join(format!("w{t}"));
                        put(&store, &key, body.as_bytes(), &w);
                        if let Some((meta, entry)) = store.lookup(&key) {
                            let out = d.join(format!("r{t}"));
                            std::fs::create_dir_all(&out).unwrap();
                            if crate::store::restore(&entry, &meta.outputs[0], &out).is_ok() {
                                let got = std::fs::read(out.join("libx.rlib")).unwrap();
                                assert_eq!(got, body.as_bytes(), "wrong bytes for {key}");
                                ok += 1;
                            }
                        }
                    }
                    ok
                })
            })
            .collect();
        let mut restored = 0;
        for w in workers {
            restored += w.join().unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        evictor.join().unwrap();
        assert!(restored > 0, "the race never let a restore through");
        let _ = std::fs::remove_dir_all(&d);
    }
}
