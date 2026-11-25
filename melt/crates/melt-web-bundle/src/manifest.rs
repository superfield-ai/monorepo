//! The canonical release manifest: format 2 of CCSD's typed signing (feature `ccsd-typed-sign-release-manifest`).
//!
//! One JSON object with no whitespace, keys in a fixed order, files sorted by path bytes. No string needs an escape,
//! so none is written or accepted. The parser decodes, encodes again, and refuses any byte difference.

use serde::{Deserialize, Serialize};

/// The manifest's file name in a bundle.
pub const MANIFEST_FILE: &str = "manifest.json";
/// The signature's file name in a bundle.
pub const SIGNATURE_FILE: &str = "manifest.sig";
/// Largest manifest, in bytes. It fits CCSD's protocol string limit.
pub const MAX_MANIFEST_LEN: usize = 61_440;
/// Most files one manifest lists.
pub const MAX_FILES: usize = 1024;
/// Largest version: the largest integer every JSON reader holds exactly.
pub const MAX_VERSION: u64 = (1 << 53) - 1;
/// The only manifest schema.
const SCHEMA: u64 = 1;

/// One file of a bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    /// The file name at the top of the bundle.
    pub path: String,
    /// SHA-256 of the file, 64 lower-case hex digits.
    pub sha256: String,
    /// Length of the file in bytes.
    pub size: u64,
}

/// What a bundle's signature vouches for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub environment: String,
    pub name: String,
    pub version: u64,
    pub build_id: String,
    pub git_sha: String,
    /// Sorted by `path` as bytes, with no repeated path.
    pub files: Vec<FileEntry>,
}

/// The manifest is not canonical, or a field is out of range. The text says which rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManifestError(pub &'static str);

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ManifestError {}

/// The manifest as written. The field order here is the key order on the wire.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Wire {
    schema: u64,
    environment: String,
    name: String,
    version: u64,
    build_id: String,
    git_sha: String,
    files: Vec<FileEntry>,
}

impl Manifest {
    /// The canonical bytes. Every rule is checked first, so no invalid manifest is ever written.
    pub fn encode(&self) -> Result<Vec<u8>, ManifestError> {
        self.check()?;
        let wire = Wire {
            schema: SCHEMA,
            environment: self.environment.clone(),
            name: self.name.clone(),
            version: self.version,
            build_id: self.build_id.clone(),
            git_sha: self.git_sha.clone(),
            files: self.files.clone(),
        };
        // Every string passed `check`, so none holds a byte JSON escapes.
        let bytes =
            serde_json::to_vec(&wire).map_err(|_| ManifestError("the manifest does not encode"))?;
        if bytes.len() > MAX_MANIFEST_LEN {
            return Err(ManifestError("the manifest is over 61440 bytes"));
        }
        Ok(bytes)
    }

    /// Reads canonical bytes and refuses everything else.
    pub fn parse(bytes: &[u8]) -> Result<Manifest, ManifestError> {
        if bytes.len() > MAX_MANIFEST_LEN {
            return Err(ManifestError("the manifest is over 61440 bytes"));
        }
        let wire: Wire = serde_json::from_slice(bytes)
            .map_err(|_| ManifestError("the manifest is not the manifest JSON object"))?;
        if wire.schema != SCHEMA {
            return Err(ManifestError("schema is not 1"));
        }
        let manifest = Manifest {
            environment: wire.environment,
            name: wire.name,
            version: wire.version,
            build_id: wire.build_id,
            git_sha: wire.git_sha,
            files: wire.files,
        };
        if manifest.encode()? != bytes {
            return Err(ManifestError("the manifest is not in canonical form"));
        }
        Ok(manifest)
    }

    fn check(&self) -> Result<(), ManifestError> {
        let label = |s: &str| text(s, 63, |b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'));
        let rule = |ok: bool, why| if ok { Ok(()) } else { Err(ManifestError(why)) };
        rule(
            label(&self.environment),
            "environment is not [a-z0-9-]{1,63}",
        )?;
        rule(label(&self.name), "name is not [a-z0-9-]{1,63}")?;
        rule(
            (1..=MAX_VERSION).contains(&self.version),
            "version is not from 1 to 2^53-1",
        )?;
        rule(
            text(&self.build_id, 128, file_byte),
            "build id is not [A-Za-z0-9._-]{1,128}",
        )?;
        rule(
            lower_hex(&self.git_sha, 40),
            "git sha is not 40 lower-case hex digits",
        )?;
        rule(
            (1..=MAX_FILES).contains(&self.files.len()),
            "files does not hold 1 to 1024 entries",
        )?;
        for file in &self.files {
            rule(valid_path(&file.path), "a path is not an allowed file name")?;
            rule(
                lower_hex(&file.sha256, 64),
                "a sha256 is not 64 lower-case hex digits",
            )?;
        }
        // `String` orders by bytes. Strictly rising also means no path repeats.
        rule(
            self.files.windows(2).all(|w| w[0].path < w[1].path),
            "files are not sorted by path with no repeat",
        )
    }
}

/// Whether `path` may name a bundle file: `[A-Za-z0-9._-]{1,100}`, and none of the reserved names.
pub(crate) fn valid_path(path: &str) -> bool {
    text(path, 100, file_byte) && !matches!(path, "." | ".." | MANIFEST_FILE | SIGNATURE_FILE)
}

fn file_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

/// Whether `s` is 1 to `max` bytes that all pass `allowed`.
fn text(s: &str, max: usize, allowed: impl Fn(u8) -> bool) -> bool {
    (1..=max).contains(&s.len()) && s.bytes().all(allowed)
}

pub(crate) fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
