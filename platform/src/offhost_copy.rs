//! The off-host copy of a backup (`platform/docs/operator-runbook.md`, "Backup", step 5).
//!
//! `superfield-platform backup-copy <backup-dir> <destination>` copies one backup directory to a destination
//! and checks the copy by SHA-256. `superfield-platform backup-fetch <destination> <label> <dir>` brings a copy
//! back, checks every digest again, and places the directory, which `superfield-platform restore <dir>` then
//! restores like a local backup. The directory is any tree of files: a data volume backup (`crate::backup`)
//! or a `melt deploy backup` snapshot directory copies the same way.
//!
//! The destination is a parameter behind the [`Destination`] trait: put a file, get a file, delete a file.
//! Built: `dir:<path>`, a directory that may be another disk or a mount of another host. Not built: an object
//! store or a remote host. A spec with a scheme (`s3://...`) is refused by name, and an adapter is one more
//! implementation of the trait. Nothing here contacts a network.
//!
//! A copy is written under `<label>/`, where the label is the backup directory's name. The record
//! `offhost.json` (every file's path, size and SHA-256) is written last, and only after every file was read
//! back from the destination and matched the digest of its source. A copy with no record is incomplete.
//! A failed copy deletes the files it put. The digests catch a damaged or truncated copy. They do not stop
//! someone who can rewrite both a file and the record: for a data volume backup the signed manifest
//! (`manifest.sig`) catches that at restore. The copy keeps every backup it is given: retention at the
//! destination is not built.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

type Result<T> = std::result::Result<T, String>;

/// The environment variable the scheduled backup reads for its off-host destination.
pub const DEST_ENV: &str = "PLATFORM_BACKUP_OFFHOST";
/// The record of a complete copy, written last.
pub const RECORD: &str = "offhost.json";

/// Where copies go. Keys are relative, `/`-separated, and never contain `..`.
pub trait Destination: Send + Sync {
    /// Store the file at `from` under `key`, replacing any earlier file.
    fn put(&self, key: &str, from: &Path) -> Result<()>;
    /// Write the file stored under `key` to `to`.
    fn get(&self, key: &str, to: &Path) -> Result<()>;
    /// Remove the file under `key`. A missing key is not an error.
    fn delete(&self, key: &str) -> Result<()>;
}

/// A directory destination: another disk, or a mount of another host.
pub struct DirDestination {
    root: PathBuf,
}

impl DirDestination {
    pub fn new(root: PathBuf) -> Result<DirDestination> {
        fs::create_dir_all(&root).map_err(|e| format!("create {}: {e}", root.display()))?;
        Ok(DirDestination { root })
    }

    fn path(&self, key: &str) -> Result<PathBuf> {
        check_key(key)?;
        Ok(self.root.join(key))
    }
}

fn check_key(key: &str) -> Result<()> {
    let ok = !key.is_empty()
        && key.split('/').all(|c| {
            !c.is_empty()
                && c != "."
                && c != ".."
                && c.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        });
    if ok {
        Ok(())
    } else {
        Err(format!("{key:?} is not a valid destination key"))
    }
}

impl Destination for DirDestination {
    fn put(&self, key: &str, from: &Path) -> Result<()> {
        let to = self.path(key)?;
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let part = to.with_file_name(format!(
            ".part-{}",
            to.file_name().and_then(|n| n.to_str()).unwrap_or("x")
        ));
        fs::copy(from, &part).map_err(|e| format!("copy to {}: {e}", part.display()))?;
        fs::File::open(&part)
            .and_then(|f| f.sync_all())
            .map_err(|e| format!("sync {}: {e}", part.display()))?;
        fs::rename(&part, &to).map_err(|e| format!("place {}: {e}", to.display()))
    }

    fn get(&self, key: &str, to: &Path) -> Result<()> {
        let from = self.path(key)?;
        fs::copy(&from, to)
            .map(|_| ())
            .map_err(|e| format!("read {}: {e}", from.display()))
    }

    fn delete(&self, key: &str) -> Result<()> {
        let at = self.path(key)?;
        match fs::remove_file(&at) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("delete {}: {e}", at.display())),
        }
    }
}

/// Parse a destination spec. Only `dir:<path>` is built.
pub fn open(spec: &str) -> Result<Box<dyn Destination>> {
    match spec.strip_prefix("dir:") {
        Some(path) if !path.is_empty() => Ok(Box::new(DirDestination::new(PathBuf::from(path))?)),
        Some(_) => Err("dir: needs a path, such as dir:/mnt/offsite/backups".into()),
        None => Err(format!(
            "destination {spec:?} is not built. Only dir:<path> is. An object store or remote host is an adapter \
             that implements Destination and is not part of this build"
        )),
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
struct FileRecord {
    path: String,
    sha256: String,
    size: u64,
}

#[derive(Serialize, Deserialize, Debug)]
struct Record {
    label: String,
    files: Vec<FileRecord>,
}

fn digest(path: &Path) -> Result<(String, u64)> {
    let mut f = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut size = 0u64;
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    Ok((hex::encode(hasher.finalize()), size))
}

/// Every regular file under `dir`, as `/`-separated relative paths, sorted. A link or other entry is an error:
/// a backup holds files only.
fn walk(dir: &Path) -> Result<Vec<String>> {
    fn go(base: &Path, at: &Path, out: &mut Vec<String>) -> Result<()> {
        let mut entries: Vec<_> = fs::read_dir(at)
            .map_err(|e| format!("read {}: {e}", at.display()))?
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| format!("read {}: {e}", at.display()))?;
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            let t = e
                .file_type()
                .map_err(|e| format!("stat {}: {e}", p.display()))?;
            if t.is_dir() {
                go(base, &p, out)?;
            } else if t.is_file() {
                let rel = p.strip_prefix(base).map_err(|e| e.to_string())?;
                let rel = rel
                    .to_str()
                    .ok_or_else(|| format!("{} is not a UTF-8 name", p.display()))?;
                out.push(rel.replace(std::path::MAIN_SEPARATOR, "/"));
            } else {
                return Err(format!("{} is not a regular file", p.display()));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    go(dir, dir, &mut out)?;
    Ok(out)
}

fn check_label(label: &str) -> Result<()> {
    if label.is_empty() || label.starts_with('.') || label.contains('/') {
        return Err(format!("{label:?} is not a valid backup label"));
    }
    check_key(label)
}

/// True when `dest` holds the record of a complete copy of `label`. A missing or unreadable record is false.
pub fn has_complete_copy(dest: &dyn Destination, label: &str) -> bool {
    let Ok(scratch) = scratch_dir("probe") else {
        return false;
    };
    let found = dest
        .get(&format!("{label}/{RECORD}"), &scratch.join("probe"))
        .is_ok();
    let _ = fs::remove_dir_all(&scratch);
    found
}

/// Copy `backup` to `dest` under its own directory name, check every file by reading it back from the
/// destination, then write the record. Returns the label. On any failure the copied files are deleted and the
/// error says the copy is not usable. A directory with no files, or one that already has a copy, is refused.
pub fn copy(backup: &Path, dest: &dyn Destination) -> Result<String> {
    let label = backup
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{} has no name to use as a label", backup.display()))?
        .to_string();
    check_label(&label)?;
    let files = walk(backup)?;
    if files.is_empty() {
        return Err(format!("{} holds no files", backup.display()));
    }
    let scratch = scratch_dir("copy")?;
    let mut put: Vec<String> = Vec::new();
    let result = (|| {
        // An earlier complete copy of the label is never overwritten.
        if dest
            .get(&format!("{label}/{RECORD}"), &scratch.join("probe"))
            .is_ok()
        {
            return Err(format!("{label} already has a copy at the destination"));
        }
        let mut records = Vec::new();
        for rel in &files {
            let src = backup.join(rel);
            let (sha, size) = digest(&src)?;
            let key = format!("{label}/{rel}");
            check_key(&key)?;
            put.push(key.clone());
            dest.put(&key, &src)?;
            let back = scratch.join("back");
            dest.get(&key, &back)
                .map_err(|e| format!("read back {key}: {e}"))?;
            let (got, got_size) = digest(&back)?;
            let _ = fs::remove_file(&back);
            if got != sha || got_size != size {
                return Err(format!(
                    "the copy of {rel} does not match its source (sha256 {got}, expected {sha})"
                ));
            }
            records.push(FileRecord {
                path: rel.clone(),
                sha256: sha,
                size,
            });
        }
        let record = serde_json::to_vec_pretty(&Record {
            label: label.clone(),
            files: records,
        })
        .map_err(|e| e.to_string())?;
        let rec_path = scratch.join(RECORD);
        fs::write(&rec_path, record).map_err(|e| format!("write record: {e}"))?;
        let key = format!("{label}/{RECORD}");
        put.push(key.clone());
        dest.put(&key, &rec_path)
    })();
    let _ = fs::remove_dir_all(&scratch);
    match result {
        Ok(()) => Ok(label),
        Err(e) => {
            // Record first: a copy with no record is not a copy.
            put.sort_by_key(|k| !k.ends_with(RECORD));
            for k in &put {
                let _ = dest.delete(k);
            }
            Err(format!(
                "off-host copy of {label} failed: {e}. The copy was removed"
            ))
        }
    }
}

/// Bring the copy `label` back into `into`, which must be absent or empty. Every file is checked against the
/// record's digest and size, and any other file, missing file, or bad record is refused. Nothing is placed on a
/// failure.
pub fn fetch(dest: &dyn Destination, label: &str, into: &Path) -> Result<()> {
    check_label(label)?;
    if into.exists()
        && fs::read_dir(into)
            .map_err(|e| format!("read {}: {e}", into.display()))?
            .next()
            .is_some()
    {
        return Err(format!(
            "{} already exists and is not empty",
            into.display()
        ));
    }
    let parent = into
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    let stage = parent.join(format!(".fetch-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(&stage).map_err(|e| format!("create {}: {e}", stage.display()))?;
    let result = (|| {
        let rec_path = stage.join(".record");
        dest.get(&format!("{label}/{RECORD}"), &rec_path)
            .map_err(|e| format!("{label} has no complete copy: {e}"))?;
        let record: Record =
            serde_json::from_slice(&fs::read(&rec_path).map_err(|e| format!("read record: {e}"))?)
                .map_err(|e| format!("the record of {label} is not valid: {e}"))?;
        let _ = fs::remove_file(&rec_path);
        if record.label != label {
            return Err(format!("the record names {}, not {label}", record.label));
        }
        let body = stage.join("body");
        for f in &record.files {
            check_key(&f.path)?;
            let to = body.join(&f.path);
            fs::create_dir_all(to.parent().unwrap())
                .map_err(|e| format!("create {}: {e}", to.display()))?;
            dest.get(&format!("{label}/{}", f.path), &to)?;
            let (sha, size) = digest(&to)?;
            if sha != f.sha256 || size != f.size {
                return Err(format!(
                    "{} is damaged: sha256 {sha}, the record says {}",
                    f.path, f.sha256
                ));
            }
        }
        fs::create_dir_all(into.parent().unwrap_or(Path::new("."))).ok();
        if into.exists() {
            fs::remove_dir(into).map_err(|e| format!("replace {}: {e}", into.display()))?;
        }
        fs::rename(&body, into).map_err(|e| format!("place {}: {e}", into.display()))
    })();
    let _ = fs::remove_dir_all(&stage);
    result.map_err(|e| format!("fetch of {label} refused: {e}. Nothing was placed"))
}

fn scratch_dir(tag: &str) -> Result<PathBuf> {
    let d = std::env::temp_dir().join(format!(
        "platform-offhost-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    fs::create_dir_all(&d).map_err(|e| format!("create {}: {e}", d.display()))?;
    Ok(d)
}

pub fn run_cli(cmd: &str, args: &[String]) -> Result<()> {
    match (cmd, args) {
        ("backup-copy", [dir, spec]) => {
            let dest = open(spec)?;
            let label = copy(Path::new(dir), dest.as_ref())?;
            println!("off-host copy complete: {label} verified by sha256 at {spec}");
            Ok(())
        }
        ("backup-fetch", [spec, label, into]) => {
            let dest = open(spec)?;
            fetch(dest.as_ref(), label, Path::new(into))?;
            println!("off-host fetch complete: {label} verified by sha256 in {into}");
            Ok(())
        }
        ("backup-copy", _) => {
            Err("usage: superfield-platform backup-copy <backup-dir> dir:<path>".into())
        }
        _ => Err("usage: superfield-platform backup-fetch dir:<path> <label> <new-dir>".into()),
    }
}

#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A remote store in memory: no disk, no network. `corrupt_on_put` flips a byte of every file stored whose key
    /// ends with it, as a bad link or disk would. `refuse` fails every put, as an unreachable remote would.
    #[derive(Default)]
    pub struct Remote {
        pub objects: Mutex<HashMap<String, Vec<u8>>>,
        pub corrupt_on_put: Option<String>,
        pub refuse: bool,
    }

    impl Destination for Remote {
        fn put(&self, key: &str, from: &Path) -> Result<()> {
            if self.refuse {
                return Err("remote unreachable".into());
            }
            check_key(key)?;
            let mut bytes = fs::read(from).map_err(|e| e.to_string())?;
            if self
                .corrupt_on_put
                .as_deref()
                .is_some_and(|s| key.ends_with(s))
            {
                bytes[0] ^= 0xff;
            }
            self.objects.lock().unwrap().insert(key.to_string(), bytes);
            Ok(())
        }
        fn get(&self, key: &str, to: &Path) -> Result<()> {
            let objects = self.objects.lock().unwrap();
            let b = objects.get(key).ok_or_else(|| format!("{key} not found"))?;
            fs::write(to, b).map_err(|e| e.to_string())
        }
        fn delete(&self, key: &str) -> Result<()> {
            self.objects.lock().unwrap().remove(key);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::Remote;
    use super::*;

    fn backup_dir(tag: &str) -> (PathBuf, PathBuf) {
        let root = scratch_dir(tag).unwrap();
        let b = root.join("backup-0000000000001");
        fs::create_dir_all(b.join("repos/acme")).unwrap();
        fs::write(b.join("manifest.json"), b"{\"m\":1}").unwrap();
        fs::write(b.join("manifest.sig"), b"sig").unwrap();
        fs::write(b.join("repos/acme/app.bundle"), vec![7u8; 200_000]).unwrap();
        (root, b)
    }

    #[test]
    fn a_dir_destination_copy_verifies_and_fetches_the_same_bytes() {
        let (root, b) = backup_dir("dir");
        let dest = DirDestination::new(root.join("offsite")).unwrap();
        assert_eq!(copy(&b, &dest).unwrap(), "backup-0000000000001");
        let back = root.join("fetched");
        fetch(&dest, "backup-0000000000001", &back).unwrap();
        for rel in ["manifest.json", "manifest.sig", "repos/acme/app.bundle"] {
            assert_eq!(
                fs::read(b.join(rel)).unwrap(),
                fs::read(back.join(rel)).unwrap()
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// A `melt deploy backup` snapshot directory: a PGDMP-headed `dump` and `snapshot.json`, nothing else.
    fn snapshot_dir(tag: &str) -> (PathBuf, PathBuf) {
        let root = scratch_dir(tag).unwrap();
        let b = root.join("r1-backup-20261115T000000Z");
        fs::create_dir_all(&b).unwrap();
        let mut dump = b"PGDMP".to_vec();
        dump.extend((0..300_000u32).map(|i| (i % 251) as u8));
        fs::write(b.join("dump"), &dump).unwrap();
        fs::write(
            b.join("snapshot.json"),
            b"{\"kind\":\"backup\",\"dump_sha256\":\"x\"}",
        )
        .unwrap();
        (root, b)
    }

    #[test]
    fn a_database_snapshot_directory_copies_to_a_fixture_remote_and_fetches_back() {
        let (root, b) = snapshot_dir("snap-remote");
        let remote = Remote::default();
        let label = copy(&b, &remote).unwrap();
        assert_eq!(label, "r1-backup-20261115T000000Z");
        let back = root.join("fetched").join(&label);
        fetch(&remote, &label, &back).unwrap();
        for rel in ["dump", "snapshot.json"] {
            assert_eq!(
                fs::read(b.join(rel)).unwrap(),
                fs::read(back.join(rel)).unwrap()
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn defeat_a_database_snapshot_damaged_at_rest_in_a_remote_is_refused_on_fetch() {
        let (root, b) = snapshot_dir("snap-rest");
        let remote = Remote::default();
        let label = copy(&b, &remote).unwrap();
        {
            let mut objs = remote.objects.lock().unwrap();
            let dump = objs.get_mut(&format!("{label}/dump")).unwrap();
            let mid = dump.len() / 2;
            dump[mid] ^= 1;
        }
        let into = root.join("fetched");
        let e = fetch(&remote, &label, &into).unwrap_err();
        assert!(e.contains("is damaged"), "{e}");
        assert!(!into.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn defeat_a_snapshot_directory_with_a_non_regular_entry_is_refused_by_the_walk() {
        let (root, b) = snapshot_dir("snap-link");
        std::os::unix::fs::symlink("dump", b.join("extra")).unwrap();
        let remote = Remote::default();
        let e = copy(&b, &remote).unwrap_err();
        assert!(e.contains("is not a regular file"), "{e}");
        assert!(remote.objects.lock().unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_fixture_remote_copy_verifies_and_fetches() {
        let (root, b) = backup_dir("remote");
        let remote = Remote::default();
        copy(&b, &remote).unwrap();
        assert!(remote
            .objects
            .lock()
            .unwrap()
            .contains_key("backup-0000000000001/offhost.json"));
        fetch(&remote, "backup-0000000000001", &root.join("fetched")).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn defeat_a_copy_damaged_in_transit_is_refused_and_leaves_no_copy() {
        let (root, b) = backup_dir("damaged");
        let remote = Remote {
            corrupt_on_put: Some("app.bundle".into()),
            ..Remote::default()
        };
        let e = copy(&b, &remote).unwrap_err();
        assert!(e.contains("does not match its source"), "{e}");
        assert!(
            remote.objects.lock().unwrap().is_empty(),
            "a failed copy left files"
        );
        assert!(fetch(&remote, "backup-0000000000001", &root.join("f")).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_unreachable_destination_fails_the_copy() {
        let (root, b) = backup_dir("down");
        let remote = Remote {
            refuse: true,
            ..Remote::default()
        };
        assert!(copy(&b, &remote)
            .unwrap_err()
            .contains("remote unreachable"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn defeat_a_copy_damaged_at_rest_is_refused_on_fetch() {
        let (root, b) = backup_dir("rest");
        let off = root.join("offsite");
        let dest = DirDestination::new(off.clone()).unwrap();
        copy(&b, &dest).unwrap();
        let f = off.join("backup-0000000000001/repos/acme/app.bundle");
        let mut bytes = fs::read(&f).unwrap();
        bytes[100] ^= 1;
        fs::write(&f, bytes).unwrap();
        let into = root.join("fetched");
        let e = fetch(&dest, "backup-0000000000001", &into).unwrap_err();
        assert!(e.contains("is damaged"), "{e}");
        assert!(!into.exists(), "a refused fetch placed a directory");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_second_copy_of_a_label_is_refused_and_keeps_the_first() {
        let (root, b) = backup_dir("twice");
        let dest = DirDestination::new(root.join("offsite")).unwrap();
        copy(&b, &dest).unwrap();
        assert!(copy(&b, &dest).unwrap_err().contains("already has a copy"));
        fetch(&dest, "backup-0000000000001", &root.join("fetched")).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_scheme_destination_is_refused_by_name() {
        assert!(open("s3://bucket/x")
            .map(|_| ())
            .unwrap_err()
            .contains("not built"));
        assert!(open("dir:").map(|_| ()).is_err());
    }

    #[test]
    fn keys_cannot_leave_the_destination() {
        for k in ["../x", "/abs", "a//b", "a/./b", ""] {
            assert!(check_key(k).is_err(), "{k}");
        }
    }
}
