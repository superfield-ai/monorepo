//! Master keys from a file, never from an environment variable (blueprint DATA-C-007, DATA-X-006).
//!
//! Format: one key per line as `<version>:<64 hex characters>`. Blank lines and `#` comments are ignored.
//! Deployment mounts this file read-only through melt-runtime's secret mount. The loader refuses a file that other
//! users can read or write, and runs its checks on the final file a link points to, so a mis-mounted or shared key
//! file fails at startup.

use crate::kms::{Kms, KmsError, KEY_LEN};
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use zeroize::Zeroizing;

/// Master keys by version, in file order. Each key is wiped when dropped.
pub type MasterKeys = Vec<(u32, Zeroizing<[u8; KEY_LEN]>)>;

/// One master key and its version.
type VersionedKey = (u32, Zeroizing<[u8; KEY_LEN]>);

#[derive(Debug)]
pub enum KeyFileError {
    Io(std::io::Error),
    /// The file is a symlink or not a regular file.
    NotRegular,
    /// Group or world can read or write it. Carries the mode bits.
    TooPermissive(u32),
    WrongOwner(u32),
    /// A line is not `version:hex`. Carries the line number. The content is never echoed.
    BadLine(usize),
    Kms(KmsError),
}

impl fmt::Display for KeyFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyFileError::Io(e) => write!(f, "key file: {e}"),
            KeyFileError::NotRegular => write!(f, "key file must be a regular file, not a symlink"),
            KeyFileError::TooPermissive(m) => write!(
                f,
                "key file mode {m:o} lets other users in. It must be 0600 or 0400"
            ),
            KeyFileError::WrongOwner(uid) => {
                write!(f, "key file is owned by uid {uid}, not the current user")
            }
            KeyFileError::BadLine(n) => write!(
                f,
                "key file line {n} is not `<version>:<64 hex characters>`"
            ),
            KeyFileError::Kms(e) => write!(f, "key file: {e}"),
        }
    }
}

impl std::error::Error for KeyFileError {}

impl From<std::io::Error> for KeyFileError {
    fn from(e: std::io::Error) -> Self {
        KeyFileError::Io(e)
    }
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn parse_key(hex: &str) -> Option<[u8; KEY_LEN]> {
    let b = hex.as_bytes();
    if b.len() != KEY_LEN * 2 {
        return None;
    }
    let mut out = [0u8; KEY_LEN];
    for (i, pair) in b.chunks(2).enumerate() {
        out[i] = hex_val(pair[0])? * 16 + hex_val(pair[1])?;
    }
    Some(out)
}

/// Parse key file text. Never includes key material in an error.
pub fn parse(text: &str) -> Result<Vec<(u32, [u8; KEY_LEN])>, KeyFileError> {
    let mut keys = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (v, hex) = line.split_once(':').ok_or(KeyFileError::BadLine(i + 1))?;
        let version: u32 = v.trim().parse().map_err(|_| KeyFileError::BadLine(i + 1))?;
        keys.push((
            version,
            parse_key(hex.trim()).ok_or(KeyFileError::BadLine(i + 1))?,
        ));
    }
    Ok(keys)
}

/// Read and check a key file, and return its keys in file order.
///
/// A symlink to the file is followed, because melt-runtime's secret mount presents each key as one: a key is a link
/// into a versioned directory, so a rotation swaps one link and a reader never sees half a file. The path is
/// resolved first, then the resolved path is opened with `O_NOFOLLOW`, so a link swapped in after the resolution is
/// refused. Every check (regular file, mode, owner) runs on the opened descriptor of the final file, so a link
/// cannot make a loose file look safe. An empty file or a repeated version is refused as [`load`] refuses it.
pub fn read(path: &Path) -> Result<MasterKeys, KeyFileError> {
    let resolved = fs::canonicalize(path)?;
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&resolved)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                KeyFileError::NotRegular
            } else {
                KeyFileError::Io(e)
            }
        })?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(KeyFileError::NotRegular);
    }
    let mode = metadata.mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(KeyFileError::TooPermissive(mode));
    }
    // SAFETY: geteuid has no preconditions and only returns the process's effective uid.
    let owner = unsafe { libc::geteuid() };
    if metadata.uid() != owner {
        return Err(KeyFileError::WrongOwner(metadata.uid()));
    }
    let mut text = Zeroizing::new(String::new());
    file.read_to_string(&mut text)?;
    let keys: MasterKeys = parse(&text)?
        .into_iter()
        .map(|(v, k)| (v, Zeroizing::new(k)))
        .collect();
    check_versions(&keys)?;
    Ok(keys)
}

/// Refuse an empty key list or a repeated version, with the errors [`Kms::new`] gives.
fn check_versions(keys: &[VersionedKey]) -> Result<(), KeyFileError> {
    if keys.is_empty() {
        return Err(KeyFileError::Kms(KmsError::NoKeys));
    }
    let mut seen = std::collections::BTreeSet::new();
    for (v, _) in keys {
        if !seen.insert(*v) {
            return Err(KeyFileError::Kms(KmsError::DuplicateVersion(*v)));
        }
    }
    Ok(())
}

/// Read and check a key file, then build a [`Kms`] from it. The checks are those of [`read`].
pub fn load(path: &Path) -> Result<Kms, KeyFileError> {
    let keys = read(path)?;
    Kms::new(keys.iter().map(|(v, k)| (*v, **k)).collect()).map_err(KeyFileError::Kms)
}

/// The first line of the text [`render`] gives.
const HEADER: &str =
    "# melt master keys. One per line: <version>:<hex>. Keep this file mode 0600.\n";

/// The bytes the line of key `version` takes in [`render`]'s text: the version in decimal, `:`, the key in hex and a
/// newline.
pub fn line_len(version: u32) -> usize {
    let digits = version.checked_ilog10().unwrap_or(0) as usize + 1;
    digits + 1 + KEY_LEN * 2 + 1
}

/// The bytes of [`render`]'s text for keys of `versions`. It takes no key.
pub fn rendered_len(versions: impl IntoIterator<Item = u32>) -> usize {
    HEADER.len() + versions.into_iter().map(line_len).sum::<usize>()
}

/// The text of a key file holding `keys`, lowest version first: what [`write_atomic`] writes and [`parse`] reads. It
/// writes nothing and checks nothing. The text is wiped when dropped.
pub fn render(keys: &[(u32, Zeroizing<[u8; KEY_LEN]>)]) -> Zeroizing<String> {
    let mut sorted: Vec<&VersionedKey> = keys.iter().collect();
    sorted.sort_by_key(|(v, _)| *v);
    // Sized before the first key goes in: a `String` that grows moves, and leaves the old bytes in freed memory.
    let len = rendered_len(sorted.iter().map(|(v, _)| *v));
    let mut body = Zeroizing::new(String::with_capacity(len));
    body.push_str(HEADER);
    for (v, k) in sorted {
        body.push_str(&v.to_string());
        body.push(':');
        for b in k.iter() {
            body.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
            body.push(char::from(b"0123456789abcdef"[usize::from(b & 0x0f)]));
        }
        body.push('\n');
    }
    body
}

/// Write a new key file holding every one of `keys`, atomically, as [`render`]'s text. It never replaces a file
/// that exists.
///
/// The keys go to a temporary file in the target's directory, created at mode 0600, which is synced and then hard
/// linked onto the target. A link fails when the target exists, so an existing key file is never replaced, even by a
/// race. The temporary name is then removed and the directory synced, so the new entry is durable. A failure at any
/// stage removes the temporary file, and the target appears whole or not at all.
pub fn write_atomic(path: &Path, keys: &[VersionedKey]) -> Result<(), KeyFileError> {
    write_atomic_with(path, keys, |_| Ok(()))
}

/// [`write_atomic`] with `before_link` run on the synced temporary file just before it is linked. Tests use it to
/// inject a failure at that point.
fn write_atomic_with(
    path: &Path,
    keys: &[VersionedKey],
    before_link: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), KeyFileError> {
    check_versions(keys)?;
    let name = path.file_name().ok_or_else(|| {
        KeyFileError::Io(std::io::Error::other("the key file path names no file"))
    })?;
    let dir = match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(d) => d.to_path_buf(),
        None => std::path::PathBuf::from("."),
    };
    if fs::symlink_metadata(path).is_ok() {
        return Err(KeyFileError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "{} exists, and a key file is never overwritten",
                path.display()
            ),
        )));
    }
    let mut tag = [0u8; 8];
    getrandom::fill(&mut tag)
        .map_err(|e| KeyFileError::Io(std::io::Error::other(e.to_string())))?;
    let tag: String = tag.iter().map(|b| format!("{b:02x}")).collect();
    let tmp = dir.join(format!(".{}.tmp-{tag}", name.to_string_lossy()));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    let body = render(keys);
    let staged = f
        .write_all(body.as_bytes())
        .and_then(|()| f.sync_all())
        .and_then(|()| {
            drop(f);
            before_link(&tmp)
        })
        .and_then(|()| fs::hard_link(&tmp, path));
    // The temporary name goes in every case: on success the target holds the file, on failure nothing should.
    let removed = fs::remove_file(&tmp);
    staged?;
    removed?;
    // Make the new directory entry durable too, so a crash cannot leave a key that is not in the directory.
    fs::File::open(&dir).and_then(|d| d.sync_all())?;
    Ok(())
}

/// Create a new key file holding one random master key at `version`. Fails if the file exists.
/// The file is created with mode 0600 from the start, so the key is never briefly world-readable.
pub fn generate(path: &Path, version: u32) -> Result<(), KeyFileError> {
    let mut raw = Zeroizing::new([0u8; KEY_LEN]);
    getrandom::fill(raw.as_mut())
        .map_err(|e| KeyFileError::Io(std::io::Error::other(e.to_string())))?;
    let hex: Zeroizing<String> = Zeroizing::new(raw.iter().map(|b| format!("{b:02x}")).collect());
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let body = Zeroizing::new(format!("# melt master keys. One per line: <version>:<hex>. Keep this file mode 0600.\n{version}:{}\n", hex.as_str()));
    let written = f.write_all(body.as_bytes()).and_then(|()| f.sync_all());
    if let Err(e) = written {
        // A partial file would make the next run refuse because the file exists. Remove it.
        drop(f);
        let _ = fs::remove_file(path);
        return Err(e.into());
    }
    drop(f);
    // Make the new directory entry durable too, so a crash cannot leave a key that is not in the directory.
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::File::open(parent).and_then(|d| d.sync_all())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;

    const HEX_A: &str = "0101010101010101010101010101010101010101010101010101010101010101";
    const HEX_B: &str = "0202020202020202020202020202020202020202020202020202020202020202";

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("melt-keyfile-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(path: &Path, body: &str, mode: u32) {
        let _ = fs::remove_file(path); // a 0400 file cannot be rewritten in place
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn parses_versions_comments_and_case() {
        let k = parse(&format!(
            "# note\n\n1:{HEX_A}\n 2 : {} \n",
            HEX_B.to_uppercase()
        ))
        .unwrap();
        assert_eq!(k.len(), 2);
        assert_eq!((k[0].0, k[0].1[0]), (1, 1));
        assert_eq!((k[1].0, k[1].1[31]), (2, 2));
    }

    #[test]
    fn bad_lines_report_the_line_and_never_the_content() {
        for (text, line) in [
            ("nonsense", 1),
            ("1:abcd", 1),
            (&format!("1:{HEX_A}\nx:{HEX_B}"), 2),
            (&format!("1:{}zz", &HEX_A[..62]), 1),
            ("1:", 1),
            (":", 1),
        ] {
            let e = parse(text).unwrap_err();
            assert!(
                matches!(e, KeyFileError::BadLine(n) if n == line),
                "{text:?} -> {e}"
            );
            assert!(!e.to_string().contains("abcd") && !e.to_string().contains(&HEX_A[..8]));
        }
    }

    #[test]
    fn load_checks_permissions_and_builds_a_working_kms() {
        let d = scratch("perm");
        let f = d.join("keys");
        write(&f, &format!("1:{HEX_A}\n"), 0o600);
        let kms = load(&f).unwrap();
        let env = kms.encrypt("t", "c", b"x").unwrap();
        assert_eq!(kms.decrypt("t", "c", &env).unwrap().as_slice(), b"x");
        write(&f, &format!("1:{HEX_A}\n"), 0o400);
        assert!(load(&f).is_ok(), "read-only owner is fine");
        for bad in [0o644, 0o640, 0o604, 0o666, 0o660] {
            write(&f, &format!("1:{HEX_A}\n"), bad);
            assert!(
                matches!(load(&f), Err(KeyFileError::TooPermissive(m)) if m == bad),
                "{bad:o}"
            );
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_symlink_to_a_good_file_loads_and_one_to_a_loose_file_does_not() {
        // The shape of melt-runtime's secret mount: `key -> ..data/key`, where `..data` is itself a link that a
        // rotation swaps.
        let d = scratch("link");
        let real = d.join("real");
        write(&real, &format!("1:{HEX_A}\n"), 0o600);
        let link = d.join("link");
        symlink(&real, &link).unwrap();
        assert!(load(&link).is_ok(), "a link to a 0600 file of ours loads");
        let hop = d.join("hop");
        symlink(&link, &hop).unwrap();
        assert!(load(&hop).is_ok(), "so does a chain of links");
        // The checks run on the final file, so a link cannot launder a loose one.
        write(&real, &format!("1:{HEX_A}\n"), 0o644);
        assert!(matches!(
            load(&link),
            Err(KeyFileError::TooPermissive(0o644))
        ));
        // Directories and missing targets are still refused.
        assert!(matches!(load(&d), Err(KeyFileError::NotRegular)));
        assert!(matches!(load(&d.join("missing")), Err(KeyFileError::Io(_))));
        let dangling = d.join("dangling");
        symlink(d.join("nowhere"), &dangling).unwrap();
        assert!(matches!(load(&dangling), Err(KeyFileError::Io(_))));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn empty_and_duplicate_files_are_refused() {
        let d = scratch("dup");
        let f = d.join("keys");
        write(&f, "# nothing\n", 0o600);
        assert!(matches!(load(&f), Err(KeyFileError::Kms(KmsError::NoKeys))));
        write(&f, &format!("1:{HEX_A}\n1:{HEX_B}\n"), 0o600);
        assert!(matches!(
            load(&f),
            Err(KeyFileError::Kms(KmsError::DuplicateVersion(1)))
        ));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn generate_creates_a_private_loadable_file_and_refuses_to_overwrite() {
        let d = scratch("gen");
        let f = d.join("keys");
        generate(&f, 1).unwrap();
        assert_eq!(fs::metadata(&f).unwrap().mode() & 0o777, 0o600);
        let kms = load(&f).unwrap();
        assert_eq!(kms.current_version(), 1);
        assert!(
            generate(&f, 2).is_err(),
            "must not clobber an existing key file"
        );
        let g = d.join("keys2");
        generate(&g, 1).unwrap();
        assert_ne!(
            fs::read_to_string(&f).unwrap(),
            fs::read_to_string(&g).unwrap(),
            "keys are random"
        );
        let _ = fs::remove_dir_all(&d);
    }

    fn keys_of(pairs: &[(u32, &str)]) -> MasterKeys {
        pairs
            .iter()
            .map(|(v, h)| (*v, Zeroizing::new(parse_key(h).unwrap())))
            .collect()
    }

    /// Every directory entry under `d`, sorted.
    fn entries(d: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn atomic_write_holds_every_version_at_mode_0600() {
        let d = scratch("atomic");
        let f = d.join("master.keys");
        write_atomic(&f, &keys_of(&[(2, HEX_B), (1, HEX_A)])).unwrap();
        let m = fs::metadata(&f).unwrap();
        assert_eq!(m.mode() & 0o777, 0o600);
        // SAFETY: geteuid has no preconditions.
        assert_eq!(m.uid(), unsafe { libc::geteuid() }, "owned by the caller");
        let kms = load(&f).unwrap();
        assert_eq!(kms.versions(), [1, 2]);
        assert_eq!(kms.current_version(), 2);
        let back = read(&f).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!((back[0].0, *back[0].1), (1, parse_key(HEX_A).unwrap()));
        assert_eq!((back[1].0, *back[1].1), (2, parse_key(HEX_B).unwrap()));
        assert_eq!(entries(&d), ["master.keys"], "no temporary file is left");
        // A repeated version or no keys at all is refused, and nothing is written.
        let g = d.join("other.keys");
        assert!(matches!(
            write_atomic(&g, &keys_of(&[(1, HEX_A), (1, HEX_B)])),
            Err(KeyFileError::Kms(KmsError::DuplicateVersion(1)))
        ));
        assert!(matches!(
            write_atomic(&g, &[]),
            Err(KeyFileError::Kms(KmsError::NoKeys))
        ));
        assert_eq!(entries(&d), ["master.keys"]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn render_and_write_atomic_give_the_same_bytes_for_one_keyring() {
        let d = scratch("render");
        let f = d.join("master.keys");
        // Out of order, with versions of one, two, three and ten digits.
        let keys = keys_of(&[
            (10, HEX_B),
            (1, HEX_A),
            (u32::MAX, HEX_A),
            (123, HEX_B),
            (9, HEX_A),
        ]);
        write_atomic(&f, &keys).unwrap();
        let text = render(&keys);
        assert_eq!(fs::read(&f).unwrap(), text.as_bytes());
        assert_eq!(
            text.as_str(),
            format!(
                "# melt master keys. One per line: <version>:<hex>. Keep this file mode 0600.\n\
                 1:{HEX_A}\n9:{HEX_A}\n10:{HEX_B}\n123:{HEX_B}\n4294967295:{HEX_A}\n"
            )
        );
        assert_eq!(parse(&text).unwrap().len(), keys.len());
        assert_eq!(text.len(), rendered_len(keys.iter().map(|(v, _)| *v)));
        // Sized once. A buffer that grew would be larger than its text, and would have left keys in the old one.
        assert_eq!(text.capacity(), text.len());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failed_atomic_write_leaves_no_target_and_no_temp_file() {
        let d = scratch("atomic-fail");
        let f = d.join("master.keys");
        let mut seen = None;
        let e = write_atomic_with(&f, &keys_of(&[(1, HEX_A), (2, HEX_B)]), |tmp| {
            // The temporary file is whole and private when the failure strikes.
            assert_eq!(fs::metadata(tmp).unwrap().mode() & 0o777, 0o600);
            assert!(fs::read_to_string(tmp)
                .unwrap()
                .contains(&format!("2:{HEX_B}")));
            seen = Some(tmp.to_path_buf());
            Err(std::io::Error::other("injected"))
        })
        .unwrap_err();
        assert!(e.to_string().contains("injected"), "{e}");
        assert!(seen.is_some(), "the failure was injected after the write");
        assert!(!f.exists(), "no target");
        assert_eq!(entries(&d), Vec::<String>::new(), "no temporary file");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn atomic_write_refuses_an_existing_target() {
        let d = scratch("atomic-exists");
        let f = d.join("master.keys");
        write(&f, &format!("1:{HEX_A}\n"), 0o600);
        let before = fs::read(&f).unwrap();
        let e = write_atomic(&f, &keys_of(&[(1, HEX_A), (2, HEX_B)])).unwrap_err();
        assert!(e.to_string().contains("never overwritten"), "{e}");
        assert_eq!(fs::read(&f).unwrap(), before, "the bytes are unchanged");
        assert_eq!(entries(&d), ["master.keys"], "no temporary file");
        // A target that appears after the check is still not replaced: the link refuses it.
        let g = d.join("raced.keys");
        let e = write_atomic_with(&g, &keys_of(&[(1, HEX_B)]), |_| fs::write(&g, "theirs"))
            .unwrap_err();
        assert!(
            matches!(&e, KeyFileError::Io(io) if io.kind() == std::io::ErrorKind::AlreadyExists),
            "{e}"
        );
        assert_eq!(fs::read_to_string(&g).unwrap(), "theirs");
        assert_eq!(entries(&d), ["master.keys", "raced.keys"]);
        let _ = fs::remove_dir_all(&d);
    }
}
