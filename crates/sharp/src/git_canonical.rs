//! Git-canonical object encoding and decoding.
//!
//! Sharp stores object payloads in their *inflated* canonical form — the bytes
//! Git would compute its content-addressed hash over. This module is the one
//! place Sharp turns its own types into those bytes and back, so server CAS,
//! client commit-builder, and Git import/export share one source of truth.
//!
//! The codec itself is bought, not hand-written. gitoxide's `gix-object`
//! encodes and decodes trees, commits, and tags. `gix-actor` parses and writes
//! signature lines. `gix-hash` computes object ids. SHA-1 ids use `sha1dc`,
//! the collision-detecting SHA-1 that Git itself uses. A payload that triggers
//! collision detection is refused with [`GitCanonicalError::Hash`]. The
//! decision and its deciding step are in `crates/sharp/docs/git-interop.md`,
//! section "The Git codec".
//!
//! What stays here is Sharp's own model and policy: the [`TreeEntry`],
//! [`CommitObject`], and [`TagObject`] types, the five tree modes Sharp
//! accepts, and the refusal of tree names that hold `/` or NUL.
//!
//! The canonical form Git hashes is `<kind> <decimal-size>\0<payload>`.
//! Tree entries sort as if every directory name had a trailing `/`, so `foo`
//! (a directory) sorts after `foo.txt` (a file). Tests cover this.

use gix_object::bstr::{BStr, ByteSlice};
use gix_object::WriteTo as _;
use std::borrow::Cow;
use thiserror::Error;

/// Git object kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKind {
    Blob,
    Tree,
    Commit,
    Tag,
}

impl ObjectKind {
    /// The ASCII keyword Git uses for this kind.
    pub fn as_str(self) -> &'static str {
        match self {
            ObjectKind::Blob => "blob",
            ObjectKind::Tree => "tree",
            ObjectKind::Commit => "commit",
            ObjectKind::Tag => "tag",
        }
    }

    /// Parse a Git kind keyword.
    #[allow(clippy::should_implement_trait)] // returns Option, not a FromStr impl
    pub fn from_str(s: &str) -> Option<ObjectKind> {
        gix_object::Kind::from_bytes(s.as_bytes())
            .ok()
            .map(ObjectKind::from_gix)
    }

    /// The gitoxide kind for this kind.
    pub fn to_gix(self) -> gix_object::Kind {
        match self {
            ObjectKind::Blob => gix_object::Kind::Blob,
            ObjectKind::Tree => gix_object::Kind::Tree,
            ObjectKind::Commit => gix_object::Kind::Commit,
            ObjectKind::Tag => gix_object::Kind::Tag,
        }
    }

    /// The Sharp kind for a gitoxide kind.
    pub fn from_gix(kind: gix_object::Kind) -> ObjectKind {
        match kind {
            gix_object::Kind::Blob => ObjectKind::Blob,
            gix_object::Kind::Tree => ObjectKind::Tree,
            gix_object::Kind::Commit => ObjectKind::Commit,
            gix_object::Kind::Tag => ObjectKind::Tag,
        }
    }
}

/// Hash algorithm for Git object IDs. Sharp supports both for Git interop;
/// native sharp objects use SHA-256.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgo {
    Sha1,
    Sha256,
}

impl HashAlgo {
    /// Length in bytes of an object id under this algorithm.
    pub fn hash_len(self) -> usize {
        self.to_gix().len_in_bytes()
    }

    /// The gitoxide hash kind for this algorithm.
    pub fn to_gix(self) -> gix_hash::Kind {
        match self {
            HashAlgo::Sha1 => gix_hash::Kind::Sha1,
            HashAlgo::Sha256 => gix_hash::Kind::Sha256,
        }
    }
}

/// Errors raised while encoding or decoding git-canonical objects.
#[derive(Debug, Error)]
pub enum GitCanonicalError {
    #[error("invalid tree-entry mode: {0}")]
    InvalidTreeMode(String),
    #[error("tree-entry id length {got} does not match algo (expected {expected})")]
    IdLengthMismatch { got: usize, expected: usize },
    #[error("invalid tree-entry name: {0:?}")]
    InvalidTreeName(String),
    #[error("commit/tag {field} id length mismatch")]
    ObjectIdLengthMismatch { field: &'static str },
    #[error("decode error: {0}")]
    Decode(String),
    #[error("encode error: {0}")]
    Encode(String),
    #[error("hash refused: {0}")]
    Hash(String),
    #[error("invalid hex: {0}")]
    Hex(String),
}

type Result<T> = std::result::Result<T, GitCanonicalError>;

fn decode_err(what: &str, e: impl std::fmt::Display) -> GitCanonicalError {
    GitCanonicalError::Decode(format!("{what}: {e}"))
}

fn encode_err(what: &str, e: impl std::fmt::Display) -> GitCanonicalError {
    GitCanonicalError::Encode(format!("{what}: {e}"))
}

fn utf8(what: &str, bytes: &[u8]) -> Result<String> {
    bytes
        .to_str()
        .map(str::to_string)
        .map_err(|e| decode_err(what, format!("non-UTF-8: {e}")))
}

/// Raw bytes of an object id, checked against the algorithm's length.
fn checked_oid(id: &[u8], algo: HashAlgo, field: &'static str) -> Result<gix_hash::ObjectId> {
    if id.len() != algo.hash_len() {
        return Err(GitCanonicalError::ObjectIdLengthMismatch { field });
    }
    gix_hash::ObjectId::try_from(id).map_err(|e| encode_err(field, e))
}

// ---------------------------------------------------------------------------
// Hash
// ---------------------------------------------------------------------------

/// Compute the Git object ID for canonical-form bytes.
///
/// Git hashes `"<kind> <decimal-size>\0<payload>"`. `gix-object` builds that
/// header. SHA-1 runs through `sha1dc`, which refuses a payload that carries a
/// known collision attack. That refusal is the only error.
pub fn hash_object(kind: ObjectKind, payload: &[u8], algo: HashAlgo) -> Result<Vec<u8>> {
    gix_object::compute_hash(algo.to_gix(), kind.to_gix(), payload)
        .map(|id| id.as_slice().to_vec())
        .map_err(|e| GitCanonicalError::Hash(e.to_string()))
}

/// Lowercase hex of an object id.
pub fn id_hex(id: &[u8]) -> String {
    hex::encode(id)
}

/// Parse a hex object id into raw bytes.
pub fn id_from_hex(s: &str) -> Result<Vec<u8>> {
    hex::decode(s).map_err(|e| GitCanonicalError::Hex(e.to_string()))
}

/// Byte equality for two object ids.
///
/// This is a plain compare. It makes no constant-time claim, on purpose.
/// Object ids are public content addresses. Anyone holding the content can
/// compute the id. A timing difference therefore leaks nothing secret. A
/// constant-time compare belongs where a secret is compared, such as a token
/// or a MAC. Sharp compares those elsewhere, never with this function.
pub fn id_equal(a: &[u8], b: &[u8]) -> bool {
    a == b
}

// ---------------------------------------------------------------------------
// Tree entries
// ---------------------------------------------------------------------------

/// Git tree-entry modes. Stored as the exact ASCII strings Git uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeMode {
    /// 100644 — regular file.
    Regular,
    /// 100755 — executable file.
    Executable,
    /// 120000 — symlink.
    Symlink,
    /// 160000 — gitlink (submodule).
    Gitlink,
    /// 40000 — directory (NB: NO leading zero — see Git's tree.c).
    Directory,
}

impl TreeMode {
    /// The exact ASCII mode string Git writes.
    pub fn as_str(self) -> &'static str {
        match self {
            TreeMode::Regular => "100644",
            TreeMode::Executable => "100755",
            TreeMode::Symlink => "120000",
            TreeMode::Gitlink => "160000",
            TreeMode::Directory => "40000",
        }
    }

    /// Parse a Git tree-entry mode string.
    #[allow(clippy::should_implement_trait)] // returns Option, not a FromStr impl
    pub fn from_str(s: &str) -> Option<TreeMode> {
        match s {
            "100644" => Some(TreeMode::Regular),
            "100755" => Some(TreeMode::Executable),
            "120000" => Some(TreeMode::Symlink),
            "160000" => Some(TreeMode::Gitlink),
            "40000" => Some(TreeMode::Directory),
            _ => None,
        }
    }

    /// The gitoxide entry mode for this mode.
    fn to_gix(self) -> gix_object::tree::EntryMode {
        use gix_object::tree::EntryKind;
        match self {
            TreeMode::Regular => EntryKind::Blob,
            TreeMode::Executable => EntryKind::BlobExecutable,
            TreeMode::Symlink => EntryKind::Link,
            TreeMode::Gitlink => EntryKind::Commit,
            TreeMode::Directory => EntryKind::Tree,
        }
        .into()
    }
}

/// A single tree entry: mode, name, and raw (binary) object id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: TreeMode,
    pub name: String,
    pub id: Vec<u8>,
}

/// Encode a tree payload (sorted entry list, `<mode> <name>\0<id-binary>`).
///
/// Sharp checks its own rules first: each id has the algorithm's length, and
/// no name holds `/` or NUL. `gix-object` then sorts the entries in Git's
/// order and writes them.
pub fn encode_tree(entries: &[TreeEntry], algo: HashAlgo) -> Result<Vec<u8>> {
    let hash_len = algo.hash_len();
    let mut tree = gix_object::Tree::empty();
    for e in entries {
        if e.id.len() != hash_len {
            return Err(GitCanonicalError::IdLengthMismatch {
                got: e.id.len(),
                expected: hash_len,
            });
        }
        if e.name.contains('\0') || e.name.contains('/') {
            return Err(GitCanonicalError::InvalidTreeName(e.name.clone()));
        }
        tree.entries.push(gix_object::tree::Entry {
            mode: e.mode.to_gix(),
            filename: e.name.as_str().into(),
            oid: gix_hash::ObjectId::try_from(e.id.as_slice())
                .map_err(|e| encode_err("tree", e))?,
        });
    }
    tree.entries.sort();
    let mut out = Vec::with_capacity(tree.size() as usize);
    tree.write_to(&mut out).map_err(|e| encode_err("tree", e))?;
    Ok(out)
}

/// Decode a tree payload into its entries.
///
/// `gix-object` parses the payload. Sharp then refuses any mode outside its
/// five, and any name that is not UTF-8.
pub fn decode_tree(payload: &[u8], algo: HashAlgo) -> Result<Vec<TreeEntry>> {
    let tree = gix_object::TreeRef::from_bytes(payload, algo.to_gix())
        .map_err(|e| decode_err("decodeTree", e))?;
    let mut mode_buf = Default::default();
    tree.entries
        .iter()
        .map(|e| {
            let mode_str = e.mode.as_bytes(&mut mode_buf).to_string();
            let mode = TreeMode::from_str(&mode_str)
                .ok_or_else(|| decode_err("decodeTree", format!("invalid mode {mode_str}")))?;
            Ok(TreeEntry {
                mode,
                name: utf8("decodeTree: name", e.filename)?,
                id: e.oid.as_bytes().to_vec(),
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Commit
// ---------------------------------------------------------------------------

/// A commit author/committer/tagger identity with timestamp and timezone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitPerson {
    /// "Name <email>" without the timestamp/timezone.
    pub name_and_email: String,
    /// Unix epoch seconds.
    pub timestamp: i64,
    /// ±HHMM, e.g. "-0500", "+0000".
    pub timezone: String,
}

/// A header preserved verbatim (gpgsig, mergetag, encoding, …).
///
/// `value` holds the header's lines joined by `\n`, without the final line
/// terminator. Continuation spaces are removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraHeader {
    pub name: String,
    pub value: String,
}

/// A decoded/decodable Git commit object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitObject {
    pub tree: Vec<u8>,
    pub parents: Vec<Vec<u8>>,
    pub author: CommitPerson,
    pub committer: CommitPerson,
    /// Optional headers preserved verbatim (gpgsig, mergetag, encoding, …),
    /// in the order they appear after `committer`.
    pub extra_headers: Vec<ExtraHeader>,
    pub message: String,
}

/// Write a person as a Git signature line, `Name <email> <unix-ts> <tz>`.
///
/// `gix-actor` parses the assembled line and writes it back. That refuses a
/// person with no `<email>`, or with `<`, `>`, or a newline inside a token.
fn encode_person(p: &CommitPerson, field: &str) -> Result<Vec<u8>> {
    let raw = format!("{} {} {}", p.name_and_email, p.timestamp, p.timezone);
    let sig =
        gix_actor::SignatureRef::from_bytes(raw.as_bytes()).map_err(|e| encode_err(field, e))?;
    let mut out = Vec::with_capacity(sig.size());
    sig.write_to(&mut out).map_err(|e| encode_err(field, e))?;
    Ok(out)
}

/// Read a person from a parsed `gix-actor` signature.
fn decode_person(sig: gix_actor::SignatureRef<'_>, what: &str) -> Result<CommitPerson> {
    let name = utf8(what, sig.name)?;
    let email = utf8(what, sig.email)?;
    let timezone = sig
        .time
        .trim()
        .rsplit_once(' ')
        .map(|(_, tz)| tz.to_string())
        .unwrap_or_default();
    Ok(CommitPerson {
        name_and_email: format!("{name} <{email}>"),
        timestamp: sig.seconds(),
        timezone,
    })
}

/// A header value as `gix-object` writes it: every line ends with `\n`.
fn header_value_for_write(value: &str) -> Cow<'_, BStr> {
    Cow::Owned(format!("{value}\n").into())
}

/// A header value as Sharp holds it: the final line terminator removed.
///
/// `gix-object` keeps the final `\n` on a multi-line value and drops it on a
/// single-line value. Removing at most one `\n` from either gives one model.
fn header_value_from_read(value: &BStr) -> &[u8] {
    value.strip_suffix(b"\n").unwrap_or(value)
}

/// Encode a commit object into its canonical payload.
///
/// `gix-object` writes the headers in Git's order: `tree`, `parent`, `author`,
/// `committer`, the extra headers in the order given, a blank line, then the
/// message.
pub fn encode_commit(c: &CommitObject, algo: HashAlgo) -> Result<Vec<u8>> {
    let tree_hex = checked_oid(&c.tree, algo, "tree")?.to_string();
    let parents_hex = c
        .parents
        .iter()
        .map(|p| checked_oid(p, algo, "parent").map(|id| id.to_string()))
        .collect::<Result<Vec<_>>>()?;
    let author = encode_person(&c.author, "author")?;
    let committer = encode_person(&c.committer, "committer")?;
    let commit = gix_object::CommitRef {
        tree: tree_hex.as_str().into(),
        parents: parents_hex.iter().map(|p| p.as_str().into()).collect(),
        author: author.as_bstr(),
        committer: committer.as_bstr(),
        encoding: None,
        message: c.message.as_str().into(),
        extra_headers: c
            .extra_headers
            .iter()
            .map(|h| (h.name.as_str().into(), header_value_for_write(&h.value)))
            .collect(),
    };
    let mut out = Vec::new();
    commit
        .write_to(&mut out)
        .map_err(|e| encode_err("commit", e))?;
    Ok(out)
}

/// Decode a commit payload into a [`CommitObject`].
///
/// An `encoding` header comes first among the extra headers, where Git
/// writes it.
pub fn decode_commit(payload: &[u8], algo: HashAlgo) -> Result<CommitObject> {
    const WHAT: &str = "decodeCommit";
    let c = gix_object::CommitRef::from_bytes(payload, algo.to_gix())
        .map_err(|e| decode_err(WHAT, e))?;
    let mut extra_headers = Vec::new();
    if let Some(encoding) = c.encoding {
        extra_headers.push(ExtraHeader {
            name: "encoding".to_string(),
            value: utf8(WHAT, encoding)?,
        });
    }
    for (name, value) in &c.extra_headers {
        extra_headers.push(ExtraHeader {
            name: utf8(WHAT, name)?,
            value: utf8(WHAT, header_value_from_read(value.as_ref()))?,
        });
    }
    Ok(CommitObject {
        tree: c.tree().as_slice().to_vec(),
        parents: c.parents().map(|p| p.as_slice().to_vec()).collect(),
        author: decode_person(c.author().map_err(|e| decode_err(WHAT, e))?, WHAT)?,
        committer: decode_person(c.committer().map_err(|e| decode_err(WHAT, e))?, WHAT)?,
        extra_headers,
        message: utf8(WHAT, c.message)?,
    })
}

// ---------------------------------------------------------------------------
// Tag (annotated)
// ---------------------------------------------------------------------------

/// A decoded/decodable annotated tag object.
///
/// `message` holds everything after the blank line, including any signature
/// block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagObject {
    pub object: Vec<u8>,
    pub kind: ObjectKind,
    pub tag: String,
    pub tagger: Option<CommitPerson>,
    pub message: String,
}

/// Encode an annotated tag into its canonical payload.
pub fn encode_tag(t: &TagObject, algo: HashAlgo) -> Result<Vec<u8>> {
    let target_hex = checked_oid(&t.object, algo, "object")?.to_string();
    let tagger = t
        .tagger
        .as_ref()
        .map(|p| encode_person(p, "tagger"))
        .transpose()?;
    let tag = gix_object::TagRef {
        target: target_hex.as_str().into(),
        target_kind: t.kind.to_gix(),
        name: t.tag.as_str().into(),
        tagger: tagger.as_ref().map(|b| b.as_bstr()),
        message: t.message.as_str().into(),
        signature: None,
    };
    let mut out = Vec::new();
    tag.write_to(&mut out).map_err(|e| encode_err("tag", e))?;
    Ok(out)
}

/// Decode an annotated tag payload into a [`TagObject`].
pub fn decode_tag(payload: &[u8], algo: HashAlgo) -> Result<TagObject> {
    const WHAT: &str = "decodeTag";
    let t =
        gix_object::TagRef::from_bytes(payload, algo.to_gix()).map_err(|e| decode_err(WHAT, e))?;
    // gix-object splits a trailing signature block from the message, and
    // drops the newline between them. Sharp keeps them as one message.
    let message = match t.signature {
        Some(sig) => format!("{}\n{}", utf8(WHAT, t.message)?, utf8(WHAT, sig)?),
        None => utf8(WHAT, t.message)?,
    };
    let tagger = t
        .tagger()
        .map_err(|e| decode_err(WHAT, e))?
        .map(|sig| decode_person(sig, WHAT))
        .transpose()?;
    Ok(TagObject {
        object: t.target().as_slice().to_vec(),
        kind: ObjectKind::from_gix(t.target_kind),
        tag: utf8(WHAT, t.name)?,
        tagger,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pinned_person() -> CommitPerson {
        CommitPerson {
            name_and_email: "Alice Doe <alice@example.com>".to_string(),
            timestamp: 1735689600,
            timezone: "+0000".to_string(),
        }
    }

    // --- hashObject ---

    #[test]
    fn empty_tree_sha1() {
        let id = hash_object(ObjectKind::Tree, &[], HashAlgo::Sha1).unwrap();
        assert_eq!(id_hex(&id), "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
    }

    #[test]
    fn empty_blob_sha1() {
        let id = hash_object(ObjectKind::Blob, &[], HashAlgo::Sha1).unwrap();
        assert_eq!(id_hex(&id), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
    }

    #[test]
    fn what_is_up_doc_blob_sha1() {
        let id = hash_object(ObjectKind::Blob, b"what is up, doc?", HashAlgo::Sha1).unwrap();
        assert_eq!(id_hex(&id), "bd9dbf5aae1a3862dd1526723246b20206e5fc37");
    }

    #[test]
    fn empty_tree_sha256() {
        let id = hash_object(ObjectKind::Tree, &[], HashAlgo::Sha256).unwrap();
        assert_eq!(
            id_hex(&id),
            "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"
        );
    }

    // --- encodeTree / decodeTree ---

    fn blob_entry(name: &str) -> TreeEntry {
        TreeEntry {
            mode: TreeMode::Regular,
            name: name.to_string(),
            id: hash_object(ObjectKind::Blob, &[], HashAlgo::Sha1).unwrap(),
        }
    }
    fn dir_entry(name: &str) -> TreeEntry {
        TreeEntry {
            mode: TreeMode::Directory,
            name: name.to_string(),
            id: hash_object(ObjectKind::Tree, &[], HashAlgo::Sha1).unwrap(),
        }
    }

    #[test]
    fn tree_roundtrips_single_entry() {
        let entries = vec![blob_entry("README.md")];
        let bytes = encode_tree(&entries, HashAlgo::Sha1).unwrap();
        let decoded = decode_tree(&bytes, HashAlgo::Sha1).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].name, "README.md");
        assert_eq!(decoded[0].mode, TreeMode::Regular);
    }

    #[test]
    fn tree_directory_sort_quirk() {
        let entries = vec![dir_entry("foo"), blob_entry("foo.txt")];
        let bytes = encode_tree(&entries, HashAlgo::Sha1).unwrap();
        let decoded = decode_tree(&bytes, HashAlgo::Sha1).unwrap();
        let names: Vec<&str> = decoded.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["foo.txt", "foo"]);
    }

    #[test]
    fn tree_hashes_to_stock_git_sha1() {
        let entries = vec![blob_entry("hello.txt")];
        let tree_bytes = encode_tree(&entries, HashAlgo::Sha1).unwrap();
        let id = hash_object(ObjectKind::Tree, &tree_bytes, HashAlgo::Sha1).unwrap();
        assert_eq!(id_hex(&id), "fcb545d5746547a597811b7441ed8eba307be1ff");
    }

    #[test]
    fn tree_supports_submodule_gitlinks() {
        let entries = vec![TreeEntry {
            mode: TreeMode::Gitlink,
            name: "vendor".to_string(),
            id: id_from_hex(&"aa".repeat(20)).unwrap(),
        }];
        let bytes = encode_tree(&entries, HashAlgo::Sha1).unwrap();
        let decoded = decode_tree(&bytes, HashAlgo::Sha1).unwrap();
        assert_eq!(decoded[0].mode, TreeMode::Gitlink);
        assert_eq!(id_hex(&decoded[0].id), "aa".repeat(20));
    }

    #[test]
    fn tree_refuses_slash_or_null_names() {
        let slash = encode_tree(
            &[TreeEntry {
                mode: TreeMode::Regular,
                name: "a/b".to_string(),
                id: id_from_hex(&"00".repeat(20)).unwrap(),
            }],
            HashAlgo::Sha1,
        );
        assert!(slash.is_err());
        let nul = encode_tree(
            &[TreeEntry {
                mode: TreeMode::Regular,
                name: "a\0b".to_string(),
                id: id_from_hex(&"00".repeat(20)).unwrap(),
            }],
            HashAlgo::Sha1,
        );
        assert!(nul.is_err());
    }

    // --- encodeCommit / decodeCommit ---

    fn empty_tree_id() -> Vec<u8> {
        id_from_hex("4b825dc642cb6eb9a060e54bf8d69288fbee4904").unwrap()
    }

    #[test]
    fn commit_roundtrips_no_parent() {
        let c = CommitObject {
            tree: empty_tree_id(),
            parents: vec![],
            author: pinned_person(),
            committer: pinned_person(),
            extra_headers: vec![],
            message: "initial commit\n".to_string(),
        };
        let bytes = encode_commit(&c, HashAlgo::Sha1).unwrap();
        let decoded = decode_commit(&bytes, HashAlgo::Sha1).unwrap();
        assert_eq!(decoded.tree, empty_tree_id());
        assert_eq!(decoded.parents.len(), 0);
        assert_eq!(decoded.message, "initial commit\n");
        assert_eq!(
            decoded.author.name_and_email,
            "Alice Doe <alice@example.com>"
        );
        assert_eq!(decoded.author.timestamp, 1735689600);
    }

    #[test]
    fn commit_roundtrips_multi_parent() {
        let c = CommitObject {
            tree: empty_tree_id(),
            parents: vec![
                id_from_hex(&"aa".repeat(20)).unwrap(),
                id_from_hex(&"bb".repeat(20)).unwrap(),
            ],
            author: pinned_person(),
            committer: pinned_person(),
            extra_headers: vec![],
            message: "merge\n".to_string(),
        };
        let bytes = encode_commit(&c, HashAlgo::Sha1).unwrap();
        let decoded = decode_commit(&bytes, HashAlgo::Sha1).unwrap();
        assert_eq!(decoded.parents.len(), 2);
        assert_eq!(id_hex(&decoded.parents[0]), "aa".repeat(20));
        assert_eq!(id_hex(&decoded.parents[1]), "bb".repeat(20));
    }

    #[test]
    fn commit_preserves_gpgsig() {
        let sig = "-----BEGIN PGP SIGNATURE-----\n…sig…\n-----END PGP SIGNATURE-----";
        let c = CommitObject {
            tree: empty_tree_id(),
            parents: vec![],
            author: pinned_person(),
            committer: pinned_person(),
            extra_headers: vec![ExtraHeader {
                name: "gpgsig".to_string(),
                value: sig.to_string(),
            }],
            message: "signed commit\n".to_string(),
        };
        let bytes = encode_commit(&c, HashAlgo::Sha1).unwrap();
        let decoded = decode_commit(&bytes, HashAlgo::Sha1).unwrap();
        let sig_header = decoded
            .extra_headers
            .iter()
            .find(|h| h.name == "gpgsig")
            .unwrap();
        assert_eq!(sig_header.value, sig);
    }

    #[test]
    fn commit_preserves_encoding_header() {
        let c = CommitObject {
            tree: empty_tree_id(),
            parents: vec![],
            author: pinned_person(),
            committer: pinned_person(),
            extra_headers: vec![ExtraHeader {
                name: "encoding".to_string(),
                value: "iso-8859-1".to_string(),
            }],
            message: "message\n".to_string(),
        };
        let bytes = encode_commit(&c, HashAlgo::Sha1).unwrap();
        let decoded = decode_commit(&bytes, HashAlgo::Sha1).unwrap();
        assert!(decoded.extra_headers.contains(&ExtraHeader {
            name: "encoding".to_string(),
            value: "iso-8859-1".to_string(),
        }));
    }

    // --- encodeTag / decodeTag ---

    #[test]
    fn tag_roundtrips_signed_annotated() {
        let target = id_from_hex(&"11".repeat(20)).unwrap();
        let t = TagObject {
            object: target,
            kind: ObjectKind::Commit,
            tag: "v1.0.0".to_string(),
            tagger: Some(pinned_person()),
            message: "release notes\n".to_string(),
        };
        let bytes = encode_tag(&t, HashAlgo::Sha1).unwrap();
        let decoded = decode_tag(&bytes, HashAlgo::Sha1).unwrap();
        assert_eq!(decoded.tag, "v1.0.0");
        assert_eq!(decoded.kind, ObjectKind::Commit);
        assert_eq!(id_hex(&decoded.object), "11".repeat(20));
    }

    #[test]
    fn id_equal_works() {
        assert!(id_equal(b"abc", b"abc"));
        assert!(!id_equal(b"abc", b"abd"));
        assert!(!id_equal(b"ab", b"abc"));
    }
}
