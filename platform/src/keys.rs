//! The key that signs the tokens Platform mints. It lives in the data directory as `signing.key`: one ES256 private
//! scalar in hex, mode 0600. The first start creates it. Later starts read it, and refuse a file that other users can
//! read. Replacing the file invalidates every token already minted. There is no rotation yet.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use melt_auth::token::generate_signing_key;
use p256::ecdsa::SigningKey;

pub const KEY_FILE: &str = "signing.key";
/// The `kid` in every token header.
pub const KEY_ID: &str = "platform-1";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok())
        .collect()
}

/// Read the signing key, or create it on the first start.
pub fn load_or_create(dir: &Path) -> Result<SigningKey, String> {
    let path = dir.join(KEY_FILE);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(mut f) => {
            let key = generate_signing_key().map_err(|e| format!("no randomness: {e}"))?;
            let text = format!("{}\n", hex(&key.to_bytes()));
            f.write_all(text.as_bytes())
                .and_then(|()| f.sync_all())
                .map_err(|e| {
                    let _ = std::fs::remove_file(&path);
                    format!("cannot write {}: {e}", path.display())
                })?;
            Ok(key)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read(&path),
        Err(e) => Err(format!("cannot create {}: {e}", path.display())),
    }
}

fn read(path: &Path) -> Result<SigningKey, String> {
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
    let bytes = unhex(text.trim()).ok_or("the signing key file is not hex")?;
    SigningKey::from_slice(&bytes).map_err(|_| "the signing key file is not a P-256 key".into())
}

/// The master key for melt-data's audit log, which seals audit justifications. It lives in the data
/// directory as `audit.key`, 32 bytes in hex, mode 0600, created on the first start. Later starts read it
/// and refuse a file that other users can read.
pub const AUDIT_KEY_FILE: &str = "audit.key";

pub fn audit_key(dir: &Path) -> Result<[u8; 32], String> {
    let path = dir.join(AUDIT_KEY_FILE);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(mut f) => {
            let mut key = [0u8; 32];
            getrandom::fill(&mut key).map_err(|e| format!("no randomness: {e}"))?;
            f.write_all(format!("{}\n", hex(&key)).as_bytes())
                .and_then(|()| f.sync_all())
                .map_err(|e| {
                    let _ = std::fs::remove_file(&path);
                    format!("cannot write {}: {e}", path.display())
                })?;
            Ok(key)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let mode = std::fs::metadata(&path)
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
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            unhex(text.trim())
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
                .ok_or_else(|| format!("{} is not 32 bytes of hex", path.display()))
        }
        Err(e) => Err(format!("cannot create {}: {e}", path.display())),
    }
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
}
