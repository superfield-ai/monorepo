//! The bundle directory: [`sign`] writes one, [`verify`] reads one.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use p256::ecdsa::VerifyingKey;
use sha2::{Digest as _, Sha256};

use crate::content_type;
use crate::manifest::{valid_path, FileEntry, Manifest, ManifestError};
use crate::manifest::{MANIFEST_FILE, MAX_FILES, SIGNATURE_FILE};
use crate::signature::{fingerprint, hex, parse_signature_line, signature_line, verifies};
use crate::signature::{ManifestSigner, SignerError, TrustedKey};

/// Largest `manifest.sig` read. The one accepted form is 112 bytes.
const MAX_SIGNATURE_FILE_LEN: u64 = 256;
/// Largest `manifest.json` read for the signature check. It is far above the manifest limit, so a signed manifest
/// that is too long is refused as `manifest`, after its signature.
const MAX_MANIFEST_READ: u64 = 1 << 20;

/// What the caller says about a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignOptions {
    pub environment: String,
    pub name: String,
    pub version: u64,
    pub build_id: String,
    pub git_sha: String,
}

/// The release [`sign`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signed {
    pub manifest: Manifest,
    /// The bytes of `manifest.json`.
    pub manifest_bytes: Vec<u8>,
    /// The signing key's fingerprint, as `manifest.sig` names it.
    pub fingerprint: String,
}

/// Why [`sign`] wrote no bundle.
#[derive(Debug)]
pub enum SignError {
    /// The dist holds an entry a bundle cannot: its name and why.
    Dist { name: String, why: &'static str },
    /// An option or the file list breaks a manifest rule.
    Manifest(ManifestError),
    /// `out` exists and is not an empty directory.
    OutNotEmpty(PathBuf),
    /// The signer did not sign.
    Signer(SignerError),
    /// The signer's signature does not verify under the public key it returned.
    BadSignature,
    /// A file could not be read or written.
    Io(PathBuf, io::Error),
}

impl std::fmt::Display for SignError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SignError::Dist { name, why } => write!(f, "dist entry {name:?} {why}"),
            SignError::Manifest(e) => write!(f, "{e}"),
            SignError::OutNotEmpty(p) => {
                write!(f, "{} is not an empty directory", p.display())
            }
            SignError::Signer(e) => write!(f, "the signer refused: {e}"),
            SignError::BadSignature => {
                f.write_str("the signer's signature does not verify under its public key")
            }
            SignError::Io(p, e) => write!(f, "{}: {e}", p.display()),
        }
    }
}

impl std::error::Error for SignError {}

/// Why [`verify`] or [`TrustedKey::read`] refused. `Display` is the refusal's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// `manifest.sig` is not one line `es256 <fingerprint> <base64>`.
    SignatureMalformed,
    /// No trusted key has this fingerprint.
    UntrustedKey(String),
    /// The signature does not verify under the trusted key with this fingerprint.
    BadSignature(String),
    /// The manifest is not canonical, or a field is out of range.
    Manifest,
    /// The manifest is for another environment.
    Environment,
    /// The manifest is for another name.
    Name,
    /// The version is not above the served version.
    Version,
    /// The directory does not hold exactly the listed regular files.
    Files,
    /// A file's size or SHA-256 differs from the manifest.
    Contents,
    /// This trusted key file is not a PEM P-256 public key.
    TrustedKey(PathBuf),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::SignatureMalformed => f.write_str("signature malformed"),
            Refusal::UntrustedKey(k) => write!(f, "untrusted key {k}"),
            Refusal::BadSignature(k) => write!(f, "signature does not verify (key {k})"),
            Refusal::Manifest => f.write_str("manifest"),
            Refusal::Environment => f.write_str("environment"),
            Refusal::Name => f.write_str("name"),
            Refusal::Version => f.write_str("version"),
            Refusal::Files => f.write_str("files"),
            Refusal::Contents => f.write_str("contents"),
            Refusal::TrustedKey(p) => write!(f, "trusted key {}", p.display()),
        }
    }
}

impl std::error::Error for Refusal {}

/// A verified bundle, held in memory. Serve these bytes, never a second read of the directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub manifest: Manifest,
    /// The fingerprint of the trusted key that signed it.
    pub fingerprint: String,
    /// Each listed file's bytes, by path.
    pub files: BTreeMap<String, Vec<u8>>,
}

/// Opens a regular file and reads at most `limit` bytes. A longer file, a pipe, a directory and, unless `follow`,
/// a link are errors. `O_NONBLOCK` keeps the open of a pipe from waiting.
pub(crate) fn read_bounded(path: &Path, limit: u64, follow: bool) -> io::Result<Vec<u8>> {
    let nofollow = if follow { 0 } else { libc::O_NOFOLLOW };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | nofollow)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(io::ErrorKind::FileTooLarge, "too long"));
    }
    Ok(bytes)
}

/// The dist's files by name. Only regular files with allowed names may be at its top.
fn read_dist(dist: &Path) -> Result<Vec<(String, Vec<u8>)>, SignError> {
    let io_at = |e| SignError::Io(dist.to_path_buf(), e);
    let mut files = Vec::new();
    for entry in fs::read_dir(dist).map_err(io_at)? {
        let entry = entry.map_err(io_at)?;
        let raw = entry.file_name();
        let bad = |why| SignError::Dist {
            name: raw.to_string_lossy().into_owned(),
            why,
        };
        // `file_type` does not follow a link.
        let kind = entry.file_type().map_err(io_at)?;
        if kind.is_symlink() {
            return Err(bad("is a link"));
        }
        if kind.is_dir() {
            return Err(bad("is a directory"));
        }
        if !kind.is_file() {
            return Err(bad("is not a regular file"));
        }
        let name = raw
            .to_str()
            .filter(|n| valid_path(n))
            .ok_or_else(|| bad("is not an allowed file name"))?
            .to_string();
        if files.len() == MAX_FILES {
            return Err(SignError::Manifest(ManifestError(
                "files does not hold 1 to 1024 entries",
            )));
        }
        let path = entry.path();
        let bytes = read_bounded(&path, u64::MAX, false).map_err(|e| SignError::Io(path, e))?;
        files.push((name, bytes));
    }
    // The directory's own order is the filesystem's. The manifest's order is by name bytes.
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

/// `out` must not exist, or be an empty directory.
fn check_out(out: &Path) -> Result<(), SignError> {
    let io_at = |e| SignError::Io(out.to_path_buf(), e);
    match fs::symlink_metadata(out) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_at(e)),
        Ok(m) if m.is_dir() && fs::read_dir(out).map_err(io_at)?.next().is_none() => Ok(()),
        Ok(_) => Err(SignError::OutNotEmpty(out.to_path_buf())),
    }
}

fn write_new(path: PathBuf, bytes: &[u8]) -> Result<(), SignError> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut f| f.write_all(bytes))
        .map_err(|e| SignError::Io(path, e))
}

/// Writes the signed bundle of the files at the top of `dist` into `out`.
///
/// Everything is checked before the signer is called. The signature is verified under the returned public key before
/// anything is written. The same dist and options give the same `manifest.json` and file bytes.
pub fn sign(
    dist: &Path,
    out: &Path,
    options: &SignOptions,
    signer: &mut dyn ManifestSigner,
) -> Result<Signed, SignError> {
    check_out(out)?;
    let files = read_dist(dist)?;
    let manifest = Manifest {
        environment: options.environment.clone(),
        name: options.name.clone(),
        version: options.version,
        build_id: options.build_id.clone(),
        git_sha: options.git_sha.clone(),
        files: files
            .iter()
            .map(|(path, bytes)| FileEntry {
                path: path.clone(),
                sha256: hex(&Sha256::digest(bytes)),
                size: bytes.len() as u64,
            })
            .collect(),
    };
    let manifest_bytes = manifest.encode().map_err(SignError::Manifest)?;
    // A host serves with `nosniff`, so a file with no content type could not be served correctly.
    if let Some((name, _)) = files.iter().find(|(name, _)| content_type(name).is_none()) {
        return Err(SignError::Dist {
            name: name.clone(),
            why: "has no known content type",
        });
    }
    let answer = signer
        .sign_manifest(manifest.version, &manifest_bytes)
        .map_err(SignError::Signer)?;
    let key =
        VerifyingKey::from_sec1_bytes(&answer.public_key).map_err(|_| SignError::BadSignature)?;
    if !verifies(&key, &manifest_bytes, &answer.signature) {
        return Err(SignError::BadSignature);
    }
    let fingerprint = fingerprint(&answer.public_key);

    fs::create_dir_all(out).map_err(|e| SignError::Io(out.to_path_buf(), e))?;
    for (name, bytes) in &files {
        write_new(out.join(name), bytes)?;
    }
    write_new(out.join(MANIFEST_FILE), &manifest_bytes)?;
    // Last: a bundle cut short has no signature, so it does not verify.
    write_new(
        out.join(SIGNATURE_FILE),
        signature_line(&fingerprint, &answer.signature).as_bytes(),
    )?;
    Ok(Signed {
        manifest,
        manifest_bytes,
        fingerprint,
    })
}

/// Verifies the bundle in `bundle_dir` for `environment` and `name`, with a version above `served_version` (0 when
/// nothing is served). It returns the first refusal in the order of [`Refusal`]'s variants.
///
/// Until the signature verifies, a refusal names nothing read from the bundle except the fingerprint, checked as 16
/// hex digits. It reads only the bundle.
pub fn verify(
    bundle_dir: &Path,
    trusted_keys: &[TrustedKey],
    environment: &str,
    name: &str,
    served_version: u64,
) -> Result<Verified, Refusal> {
    let (print, signature) = read_bounded(
        &bundle_dir.join(SIGNATURE_FILE),
        MAX_SIGNATURE_FILE_LEN,
        false,
    )
    .ok()
    .and_then(|bytes| parse_signature_line(&bytes))
    .ok_or(Refusal::SignatureMalformed)?;
    let mut named = trusted_keys
        .iter()
        .filter(|k| k.fingerprint() == print)
        .peekable();
    if named.peek().is_none() {
        return Err(Refusal::UntrustedKey(print));
    }
    let manifest_bytes = read_bounded(&bundle_dir.join(MANIFEST_FILE), MAX_MANIFEST_READ, false)
        .map_err(|_| Refusal::BadSignature(print.clone()))?;
    if !named.any(|k| verifies(&k.key, &manifest_bytes, &signature)) {
        return Err(Refusal::BadSignature(print));
    }

    let manifest = Manifest::parse(&manifest_bytes).map_err(|_| Refusal::Manifest)?;
    if manifest.environment != environment {
        return Err(Refusal::Environment);
    }
    if manifest.name != name {
        return Err(Refusal::Name);
    }
    if manifest.version <= served_version {
        return Err(Refusal::Version);
    }
    check_entries(bundle_dir, &manifest)?;

    let mut files = BTreeMap::new();
    for entry in &manifest.files {
        // The path passed the manifest's rules, so it stays at the top of the bundle.
        let bytes =
            read_bounded(&bundle_dir.join(&entry.path), entry.size, false).map_err(|e| {
                if e.kind() == io::ErrorKind::FileTooLarge {
                    Refusal::Contents
                } else {
                    Refusal::Files
                }
            })?;
        if bytes.len() as u64 != entry.size || hex(&Sha256::digest(&bytes)) != entry.sha256 {
            return Err(Refusal::Contents);
        }
        files.insert(entry.path.clone(), bytes);
    }
    Ok(Verified {
        manifest,
        fingerprint: print,
        files,
    })
}

/// The directory holds exactly the listed files, `manifest.json` and `manifest.sig`, each a regular file.
fn check_entries(bundle_dir: &Path, manifest: &Manifest) -> Result<(), Refusal> {
    let mut missing: std::collections::BTreeSet<&str> = manifest
        .files
        .iter()
        .map(|f| f.path.as_str())
        .chain([MANIFEST_FILE, SIGNATURE_FILE])
        .collect();
    for entry in fs::read_dir(bundle_dir).map_err(|_| Refusal::Files)? {
        let entry = entry.map_err(|_| Refusal::Files)?;
        let regular = entry.file_type().is_ok_and(|t| t.is_file());
        let listed = entry
            .file_name()
            .to_str()
            .is_some_and(|n| missing.remove(n));
        if !regular || !listed {
            return Err(Refusal::Files);
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(Refusal::Files)
    }
}
