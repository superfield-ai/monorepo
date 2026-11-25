//! The canonical Melt release manifest, format 2 of typed signing (ADR 0040).
//!
//! The payload is the exact bytes of a web bundle's `manifest.json`: one JSON
//! object, UTF-8, no whitespace, keys in the order `schema`, `environment`,
//! `name`, `version`, `buildId`, `gitSha`, `files`, and `files` sorted by path
//! bytes with no repeat. No string needs an escape, so none is accepted. The
//! parser decodes, checks every field, encodes again and refuses any byte
//! difference, so one manifest has one accepted encoding.
//!
//! `melt-web-bundle` writes the same form (`melt/docs/design/web-bundle.md`).
//! No ccsd library links melt, so core parses the bytes itself, and both sides
//! pin the same golden file, `tests/data/release_manifest_v1.json`.

use serde::{Deserialize, Serialize};

/// Largest manifest, in bytes. It fits the protocol's string limit.
pub const MAX_MANIFEST_LEN: usize = 61_440;
/// Most files one manifest lists.
pub const MAX_FILES: usize = 1024;
/// Largest version: the largest integer every JSON reader holds exactly.
pub const MAX_VERSION: u64 = (1 << 53) - 1;
const SCHEMA: u64 = 1;

/// The bytes are not the canonical form, or a field is out of range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotCanonical;

/// The fields of an accepted manifest that policy and the ledger read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseManifest {
    pub environment: String,
    pub name: String,
    pub version: u64,
}

/// The manifest as written. The field order is the key order on the wire.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Wire {
    schema: u64,
    environment: String,
    name: String,
    version: u64,
    build_id: String,
    git_sha: String,
    files: Vec<File>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    path: String,
    sha256: String,
    size: u64,
}

/// Whether `s` may be an environment or a name: `[a-z0-9-]{1,63}`.
pub(crate) fn is_label(s: &str) -> bool {
    text(s, 63, |b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

/// Whether `s` is 1 to `max` bytes that all pass `allowed`.
fn text(s: &str, max: usize, allowed: impl Fn(u8) -> bool) -> bool {
    (1..=max).contains(&s.len()) && s.bytes().all(allowed)
}

fn file_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_path(path: &str) -> bool {
    text(path, 100, file_byte) && !matches!(path, "." | ".." | "manifest.json" | "manifest.sig")
}

fn valid(w: &Wire) -> bool {
    w.schema == SCHEMA
        && is_label(&w.environment)
        && is_label(&w.name)
        && (1..=MAX_VERSION).contains(&w.version)
        && text(&w.build_id, 128, file_byte)
        && lower_hex(&w.git_sha, 40)
        && (1..=MAX_FILES).contains(&w.files.len())
        && w.files
            .iter()
            .all(|f| valid_path(&f.path) && lower_hex(&f.sha256, 64))
        // `String` orders by bytes. Strictly rising also means no path repeats.
        && w.files.windows(2).all(|p| p[0].path < p[1].path)
}

/// Reads canonical manifest bytes and refuses everything else.
pub fn parse(bytes: &[u8]) -> Result<ReleaseManifest, NotCanonical> {
    if bytes.len() > MAX_MANIFEST_LEN {
        return Err(NotCanonical);
    }
    let wire: Wire = serde_json::from_slice(bytes).map_err(|_| NotCanonical)?;
    if !valid(&wire) {
        return Err(NotCanonical);
    }
    if serde_json::to_vec(&wire).map_err(|_| NotCanonical)? != bytes {
        return Err(NotCanonical);
    }
    Ok(ReleaseManifest {
        environment: wire.environment,
        name: wire.name,
        version: wire.version,
    })
}
