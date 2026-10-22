//! The watchdog's durable registry: one JSON file, rewritten atomically
//! (temp file, fsync, rename, directory fsync) on every change, so a
//! crash of either daemon never loses an armed attempt.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Where an armed attempt stands.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntryStatus {
    /// Lease not yet expired; the runtime may run.
    Armed,
    /// Lease expired: termination is in progress.
    Expired,
    /// Termination requested and absence confirmed.
    Terminated,
    /// Termination requested but absence could not be confirmed; the
    /// attempt stays listed so capacity is retained.
    Degraded,
    /// flowd disarmed it with termination confirmed.
    Disarmed,
}

impl EntryStatus {
    pub fn is_live(self) -> bool {
        matches!(
            self,
            EntryStatus::Armed | EntryStatus::Expired | EntryStatus::Degraded
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            EntryStatus::Armed => "armed",
            EntryStatus::Expired => "expired",
            EntryStatus::Terminated => "terminated",
            EntryStatus::Degraded => "degraded",
            EntryStatus::Disarmed => "disarmed",
        }
    }
}

/// One armed attempt.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub attempt_id: String,
    pub runtime_name: String,
    #[serde(default)]
    pub runtime_identity: Option<String>,
    /// Absolute, immutable.
    pub max_deadline: u64,
    pub lease_until: u64,
    pub armed_at: u64,
    pub status: EntryStatus,
    /// Milliseconds since the epoch when expiry was detected.
    #[serde(default)]
    pub detected_at_ms: Option<u64>,
    /// Milliseconds since the epoch when absence was confirmed.
    #[serde(default)]
    pub confirmed_at_ms: Option<u64>,
    /// Milliseconds from lease expiry to detection.
    #[serde(default)]
    pub detect_ms: Option<u64>,
    /// Milliseconds from detection to confirmed absence.
    #[serde(default)]
    pub confirm_ms: Option<u64>,
    #[serde(default)]
    pub outcome: Option<String>,
}

/// The whole file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegistryFile {
    #[serde(default)]
    pub degraded: bool,
    #[serde(default)]
    pub entries: BTreeMap<String, Entry>,
}

/// What `Status` returns.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StatusReport {
    /// Some termination could not be confirmed and is still unresolved.
    pub degraded: bool,
    pub entries: Vec<Entry>,
}

/// The registry held in memory and mirrored to `path`.
#[derive(Debug)]
pub struct Registry {
    path: PathBuf,
    file: RegistryFile,
}

impl Registry {
    /// Open (or create) the registry at `path`. A malformed file is an
    /// error, never silently emptied: an armed attempt must not vanish.
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = match std::fs::read(path) {
            Ok(bytes) if bytes.is_empty() => RegistryFile::default(),
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| format!("malformed watchdog registry {}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => RegistryFile::default(),
            Err(e) => return Err(format!("cannot read registry {}: {e}", path.display())),
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        Ok(Registry {
            path: path.to_path_buf(),
            file,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, attempt_id: &str) -> Option<&Entry> {
        self.file.entries.get(attempt_id)
    }

    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.file.entries.values()
    }

    pub fn degraded(&self) -> bool {
        self.file.degraded
    }

    /// Insert or replace, then persist.
    pub fn put(&mut self, entry: Entry) -> Result<(), String> {
        self.file.entries.insert(entry.attempt_id.clone(), entry);
        self.recompute_degraded();
        self.persist()
    }

    /// Mutate one entry in place, then persist. `None` when absent.
    pub fn update<F: FnOnce(&mut Entry)>(
        &mut self,
        attempt_id: &str,
        f: F,
    ) -> Result<Option<Entry>, String> {
        let Some(entry) = self.file.entries.get_mut(attempt_id) else {
            return Ok(None);
        };
        f(entry);
        let snapshot = entry.clone();
        self.recompute_degraded();
        self.persist()?;
        Ok(Some(snapshot))
    }

    /// Drop settled entries (`Terminated`/`Disarmed`) older than `keep`
    /// seconds before `now`, so the file does not grow forever. Live
    /// entries are never pruned.
    pub fn prune(&mut self, now: u64, keep: u64) -> Result<(), String> {
        let before = self.file.entries.len();
        self.file.entries.retain(|_, e| {
            e.status.is_live()
                || e.confirmed_at_ms.map(|ms| ms / 1000).unwrap_or(e.armed_at) + keep > now
        });
        if self.file.entries.len() != before {
            self.persist()?;
        }
        Ok(())
    }

    pub fn report(&self) -> StatusReport {
        StatusReport {
            degraded: self.file.degraded,
            entries: self.file.entries.values().cloned().collect(),
        }
    }

    fn recompute_degraded(&mut self) {
        self.file.degraded = self
            .file
            .entries
            .values()
            .any(|e| e.status == EntryStatus::Degraded);
    }

    fn persist(&self) -> Result<(), String> {
        let data = serde_json::to_vec_pretty(&self.file)
            .map_err(|e| format!("cannot serialize registry: {e}"))?;
        write_atomic(&self.path, &data)
    }
}

/// Temp file in the same directory, fsync, rename, fsync the directory.
pub fn write_atomic(target: &Path, data: &[u8]) -> Result<(), String> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let temp = parent.join(format!(
        ".{}.tmp.{}",
        target
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("registry"),
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temp)
        .map_err(|e| format!("cannot create {}: {e}", temp.display()))?;
    file.write_all(data)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", temp.display()))?;
    drop(file);
    std::fs::rename(&temp, target).map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        format!(
            "cannot rename {} to {}: {e}",
            temp.display(),
            target.display()
        )
    })?;
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, status: EntryStatus) -> Entry {
        Entry {
            attempt_id: id.into(),
            runtime_name: format!("flowd-t-{id}"),
            runtime_identity: None,
            max_deadline: 100,
            lease_until: 100,
            armed_at: 1,
            status,
            detected_at_ms: None,
            confirmed_at_ms: None,
            detect_ms: None,
            confirm_ms: None,
            outcome: None,
        }
    }

    #[test]
    fn survives_reopen_and_refuses_a_malformed_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("registry.json");
        let mut reg = Registry::open(&path).unwrap();
        reg.put(entry("a", EntryStatus::Armed)).unwrap();
        reg.put(entry("b", EntryStatus::Degraded)).unwrap();
        assert!(reg.degraded());
        let again = Registry::open(&path).unwrap();
        assert_eq!(again.get("a").unwrap().status, EntryStatus::Armed);
        assert!(again.degraded());
        std::fs::write(&path, b"{ not json").unwrap();
        assert!(Registry::open(&path).unwrap_err().contains("malformed"));
    }

    #[test]
    fn prune_keeps_live_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = Registry::open(&dir.path().join("r.json")).unwrap();
        reg.put(entry("live", EntryStatus::Degraded)).unwrap();
        reg.put(entry("old", EntryStatus::Terminated)).unwrap();
        reg.prune(10_000, 10).unwrap();
        assert!(reg.get("live").is_some());
        assert!(reg.get("old").is_none());
    }
}
