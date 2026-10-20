//! The key that signs the tokens Platform mints. It lives in the data directory as `signing.key`: one ES256 private
//! scalar in hex, mode 0600. The first start creates it. Later starts read it, and refuse a file that other users can
//! read. Replacing the file invalidates every token already minted. There is no rotation yet.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use melt_auth::token::generate_signing_key;
use p256::ecdsa::SigningKey;

pub const KEY_FILE: &str = "signing.key";
/// The `kid` in every token header.
pub const KEY_ID: &str = "platform-1";

/// Read the signing key, or create it on the first start.
pub fn load_or_create(dir: &Path) -> Result<SigningKey, String> {
    let path = dir.join(KEY_FILE);
    if !path.exists() {
        let key = generate_signing_key().map_err(|e| format!("no randomness: {e}"))?;
        if publish(&path, &hex::encode(key.to_bytes()))? {
            return Ok(key);
        }
    }
    read(&path)
}

/// Create `path` holding `hex` only if it does not exist yet, and never let a reader see it half written. The key goes
/// to a private temporary file in the same directory first, is synced, and is then hard-linked into place. The link
/// fails with `AlreadyExists` when another start won the race, and then the caller reads the winner's complete file.
/// Returns whether this call created the file.
fn publish(path: &Path, hex: &str) -> Result<bool, String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("key");
    let tmp = path.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(format!("{hex}\n").as_bytes())?;
            f.sync_all()
        });
    let linked = written.and_then(|()| std::fs::hard_link(&tmp, path));
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(format!("cannot create {}: {e}", path.display())),
    }
}

/// Check that a key file is private and not empty, and return its trimmed text.
fn read_private(path: &Path) -> Result<String, String> {
    let mode = std::fs::metadata(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .permissions()
        .mode()
        & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!(
            "{} is readable by other users (mode {mode:o}). Make it 0600",
            path.display()
        ));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let text = text.trim();
    if text.is_empty() {
        return Err(format!("the key file {} is empty", path.display()));
    }
    Ok(text.to_string())
}

fn read(path: &Path) -> Result<SigningKey, String> {
    let bytes = hex::decode(read_private(path)?).map_err(|_| "the signing key file is not hex")?;
    SigningKey::from_slice(&bytes).map_err(|_| "the signing key file is not a P-256 key".into())
}

/// The master key for melt-data's audit log, which seals audit justifications. It lives in the data
/// directory as `audit.key`, 32 bytes in hex, mode 0600, created on the first start. Later starts read it
/// and refuse a file that other users can read.
pub const AUDIT_KEY_FILE: &str = "audit.key";

pub fn audit_key(dir: &Path) -> Result<[u8; 32], String> {
    let path = dir.join(AUDIT_KEY_FILE);
    if !path.exists() {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| format!("no randomness: {e}"))?;
        if publish(&path, &hex::encode(key))? {
            return Ok(key);
        }
    }
    hex::decode(read_private(&path)?)
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .ok_or_else(|| format!("{} is not 32 bytes of hex", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("platform-keys-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_first_start_creates_a_private_key_and_later_starts_read_the_same_one() {
        let d = scratch("create");
        let first = load_or_create(&d).unwrap();
        let mode = std::fs::metadata(d.join(KEY_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let again = load_or_create(&d).unwrap();
        assert_eq!(first.to_bytes(), again.to_bytes());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_audit_key_is_created_once_private_and_refused_when_open() {
        let d = scratch("audit");
        let first = audit_key(&d).unwrap();
        assert_eq!(audit_key(&d).unwrap(), first);
        let path = d.join(AUDIT_KEY_FILE);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(audit_key(&d).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&path, "abcd").unwrap();
        assert!(audit_key(&d).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_readable_or_damaged_key_file_is_refused() {
        let d = scratch("bad");
        load_or_create(&d).unwrap();
        let path = d.join(KEY_FILE);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_or_create(&d)
            .unwrap_err()
            .contains("readable by other users"));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        for junk in ["not hex at all", "abcd", ""] {
            std::fs::write(&path, junk).unwrap();
            assert!(load_or_create(&d).is_err(), "{junk:?}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_empty_key_file_is_reported_as_empty() {
        let d = scratch("empty");
        for (file, load) in [
            (
                KEY_FILE,
                (|d: &Path| load_or_create(d).map(|_| ())) as fn(&Path) -> _,
            ),
            (AUDIT_KEY_FILE, |d: &Path| audit_key(d).map(|_| ())),
        ] {
            let path = d.join(file);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .unwrap();
            let err = load(&d).unwrap_err();
            assert!(err.contains("is empty"), "{file}: {err}");
            assert!(!err.contains("P-256"), "{file}: {err}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Run `load` from eight threads at once on one empty directory and return every result.
    fn race<T: Send + 'static>(tag: &str, load: fn(&Path) -> Result<T, String>) -> Vec<T> {
        let d = scratch(tag);
        let gate = std::sync::Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (d, gate) = (d.clone(), gate.clone());
                std::thread::spawn(move || {
                    gate.wait();
                    load(&d)
                })
            })
            .collect();
        let keys: Vec<T> = threads
            .into_iter()
            .map(|t| t.join().unwrap().expect("a concurrent start failed"))
            .collect();
        let path = d.join(if tag.starts_with("audit") {
            AUDIT_KEY_FILE
        } else {
            KEY_FILE
        });
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let left: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 1, "temporary files left behind: {left:?}");
        let _ = std::fs::remove_dir_all(&d);
        keys
    }

    #[test]
    fn eight_concurrent_first_starts_all_get_the_same_signing_key() {
        for round in 0..20 {
            let keys = race(&format!("race-{round}"), load_or_create);
            assert!(keys.iter().all(|k| k.to_bytes() == keys[0].to_bytes()));
        }
    }

    #[test]
    fn eight_concurrent_first_starts_all_get_the_same_audit_key() {
        for round in 0..20 {
            let keys = race(&format!("audit-race-{round}"), audit_key);
            assert!(keys.iter().all(|k| *k == keys[0]));
        }
    }
}
