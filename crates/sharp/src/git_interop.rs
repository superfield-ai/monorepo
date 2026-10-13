//! Sharp Git import and export — `sharp git import` / `sharp git export`.
//!
//! Implements byte-identical Git interoperability:
//!
//! **Import** reads the Git object store on disk without running any `git`
//! subprocess. It reads loose objects in `objects/<xx>/<rest>` and packed
//! objects in `objects/pack/*.pack`. Delta objects of both kinds (`OFS_DELTA`
//! and `REF_DELTA`) are resolved. Index files with 64-bit offsets are read.
//! Each inflated canonical payload is verified against its SHA-1, then stored
//! in `sharp.git_objects` keyed by that SHA-1. Refs in `refs/` and `HEAD` are
//! mirrored to `sharp.git_refs`. An object that cannot be read or verified
//! fails the import. Nothing is skipped.
//!
//! **Export** is linear-only: it walks the parent chain from the branch tip,
//! refuses (returns `Err`) if any commit has more than one parent, then
//! materialises every stored object as a zlib-deflated loose object in a
//! fresh bare repo directory. The resulting bare repo passes `git fsck`
//! without warnings because Sharp's stored bytes are already the canonical
//! form Git would hash.
//!
//! The Git codec is bought. `gix-pack` reads pack indexes and packs, and
//! resolves deltas. `gix-object` parses and writes object headers and commit
//! bodies. `gix-hash` computes ids with collision-detecting SHA-1 (`sha1dc`).
//! This module keeps only Sharp's store logic above the codec: which objects
//! to read, how to verify them, and how they land in `sharp.git_objects`.
//!
//! Submodule recursion and Git LFS object fetch are explicit v1 punts.
//! Repositories that borrow objects through `objects/info/alternates` are
//! refused, since their objects live outside the repository.
//!
//! Canonical doc: `crates/sharp/docs/git-interop.md`.
//!
//! See `docs/architecture.md §Sharp — Tier-1 Rust Semantic Merge § Components (crates/sharp)` and whitepaper §7.

use crate::error::SharpError;
use crate::git_canonical::{self, HashAlgo, ObjectKind};
use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};
use gix_hash::ObjectId;
use sqlx::{PgPool, Row};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Error extension
// ---------------------------------------------------------------------------

/// Interop-specific errors, embedded in [`SharpError::GitInterop`].
#[derive(Debug, thiserror::Error)]
pub enum GitInteropError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("SHA-1 mismatch: expected {expected}, computed {computed}")]
    HashMismatch { expected: String, computed: String },

    #[error("malformed git object at {path}: {reason}")]
    MalformedObject { path: PathBuf, reason: String },

    #[error("ref not found: {0}")]
    RefNotFound(String),

    #[error("non-linear history: commit {0} has {1} parents; export refuses non-linear histories")]
    NonLinearHistory(String, usize),

    #[error("malformed pack file {path}: {reason}")]
    MalformedPack { path: PathBuf, reason: String },

    #[error("unsupported repository layout: {0}")]
    Unsupported(String),
}

// ---------------------------------------------------------------------------
// Public result types
// ---------------------------------------------------------------------------

/// Summary returned by [`import_git_repo`].
#[derive(Debug, Default)]
pub struct ImportResult {
    /// Number of objects successfully ingested.
    pub objects_imported: usize,
    /// Number of refs successfully mirrored.
    pub refs_imported: usize,
    /// Symbolic target of HEAD (`refs/heads/main`, etc.), if HEAD is a
    /// symbolic ref.  `None` for a detached HEAD.
    pub head: Option<String>,
    /// Non-fatal warnings about refs. Object errors are fatal, not warnings.
    pub warnings: Vec<String>,
}

/// Summary returned by [`export_git_repo`].
#[derive(Debug)]
pub struct ExportResult {
    /// Number of commits in the exported linear history.
    pub commits_exported: usize,
    /// Number of loose object files written.
    pub objects_exported: usize,
    /// Destination directory path.
    pub destination: PathBuf,
    /// Non-fatal warnings.
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// Git canonical hashing
// ---------------------------------------------------------------------------

/// The hash Git interop uses. Import and export are SHA-1, Git's default.
const INTEROP_ALGO: HashAlgo = HashAlgo::Sha1;

/// Compute the Git SHA-1 hex for a canonical payload.
///
/// The hasher is collision-detecting. A payload that carries a known SHA-1
/// collision attack is refused.
fn git_sha1(kind: ObjectKind, payload: &[u8]) -> Result<String, String> {
    git_canonical::hash_object(kind, payload, INTEROP_ALGO)
        .map(|id| git_canonical::id_hex(&id))
        .map_err(|e| e.to_string())
}

/// Check that `payload` hashes to `expected`.
fn verify_id(expected: &ObjectId, kind: ObjectKind, payload: &[u8]) -> Result<(), GitInteropError> {
    let expected = expected.to_string();
    let computed = git_sha1(kind, payload).map_err(|reason| GitInteropError::HashMismatch {
        expected: expected.clone(),
        computed: reason,
    })?;
    if computed != expected {
        return Err(GitInteropError::HashMismatch { expected, computed });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Reading Git's object store
// ---------------------------------------------------------------------------

/// One Git object read from disk and verified against its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitObject {
    /// Lowercase hex SHA-1.
    pub id: String,
    /// Object kind.
    pub kind: ObjectKind,
    /// Inflated canonical payload, without the `<kind> <size>\0` header.
    pub data: Vec<u8>,
}

/// Git's on-disk object store: loose objects and packs.
///
/// [`GitObjectStore::objects`] yields every object exactly once. Loose objects
/// come first, then each pack in offset order. An object stored twice is
/// yielded once, since both copies hash to the same id.
pub struct GitObjectStore {
    loose: Vec<(ObjectId, PathBuf)>,
    packs: Vec<(PathBuf, gix_pack::Bundle)>,
}

/// Memory the delta-base cache may use while reading one store.
const DELTA_CACHE_BYTES: usize = 64 * 1024 * 1024;

impl GitObjectStore {
    /// Open the object store under `git_dir`, which is a bare repo or a
    /// `.git` directory.
    ///
    /// # Errors
    ///
    /// Fails if the store borrows objects through alternates, or if a pack
    /// or its index cannot be opened, or if a pack and its index disagree on
    /// the object count.
    pub fn open(git_dir: &Path) -> Result<Self, GitInteropError> {
        let objects_dir = git_dir.join("objects");
        let alternates = objects_dir.join("info").join("alternates");
        if let Ok(content) = std::fs::read_to_string(&alternates) {
            if content.lines().any(|l| !l.trim().is_empty()) {
                return Err(GitInteropError::Unsupported(format!(
                    "{} borrows objects from another repository; repack it with \
                     `git repack -a -d` and remove the alternates file first",
                    alternates.display()
                )));
            }
        }

        let loose = collect_loose_objects(git_dir)?;

        let mut packs = Vec::new();
        let pack_dir = objects_dir.join("pack");
        if pack_dir.is_dir() {
            let mut pack_paths: Vec<PathBuf> = std::fs::read_dir(&pack_dir)?
                .map(|e| e.map(|e| e.path()))
                .collect::<Result<Vec<_>, _>>()?;
            pack_paths.retain(|p| p.extension().and_then(|e| e.to_str()) == Some("pack"));
            pack_paths.sort();
            for path in pack_paths {
                let bundle = gix_pack::Bundle::at(&path, INTEROP_ALGO.to_gix()).map_err(|e| {
                    GitInteropError::MalformedPack {
                        path: path.clone(),
                        reason: format!("cannot open pack and index: {e}"),
                    }
                })?;
                if bundle.index.num_objects() != bundle.pack.num_objects() {
                    return Err(GitInteropError::MalformedPack {
                        path,
                        reason: format!(
                            "index lists {} objects but the pack holds {}",
                            bundle.index.num_objects(),
                            bundle.pack.num_objects()
                        ),
                    });
                }
                packs.push((path, bundle));
            }
        }
        Ok(GitObjectStore { loose, packs })
    }

    /// Iterate over every object in the store, verified against its id.
    pub fn objects(&self) -> GitObjects<'_> {
        GitObjects {
            store: self,
            loose_next: 0,
            pack_next: 0,
            pack_order: Vec::new(),
            entry_next: 0,
            seen: HashSet::new(),
            inflate: gix_zlib::Inflate::default(),
            cache: gix_pack::cache::lru::MemoryCappedHashmap::new(DELTA_CACHE_BYTES),
            buf: Vec::new(),
        }
    }
}

/// Iterator returned by [`GitObjectStore::objects`].
pub struct GitObjects<'a> {
    store: &'a GitObjectStore,
    loose_next: usize,
    pack_next: usize,
    /// Entry indices of the current pack, sorted by pack offset. Bases come
    /// before their deltas in that order, so the cache serves them.
    pack_order: Vec<u32>,
    entry_next: usize,
    seen: HashSet<ObjectId>,
    inflate: gix_zlib::Inflate,
    cache: gix_pack::cache::lru::MemoryCappedHashmap,
    buf: Vec<u8>,
}

impl GitObjects<'_> {
    fn read_packed(&mut self, pack: usize, entry: u32) -> Result<GitObject, GitInteropError> {
        let (path, bundle) = &self.store.packs[pack];
        let id = ObjectId::from(bundle.index.oid_at_index(entry));
        let (data, _location) = bundle
            .get_object_by_index(entry, &mut self.buf, &mut self.inflate, &mut self.cache)
            .map_err(|e| GitInteropError::MalformedPack {
                path: path.clone(),
                reason: format!("cannot decode object {id}: {e}"),
            })?;
        let kind = ObjectKind::from_gix(data.kind);
        verify_id(&id, kind, data.data)?;
        Ok(GitObject {
            id: id.to_string(),
            kind,
            data: data.data.to_vec(),
        })
    }
}

impl Iterator for GitObjects<'_> {
    type Item = Result<GitObject, GitInteropError>;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some((id, path)) = self.store.loose.get(self.loose_next) {
            self.loose_next += 1;
            if !self.seen.insert(*id) {
                continue;
            }
            return Some(read_loose_object(path).and_then(|(kind, data)| {
                verify_id(id, kind, &data)?;
                Ok(GitObject {
                    id: id.to_string(),
                    kind,
                    data,
                })
            }));
        }
        while self.pack_next < self.store.packs.len() {
            let (_, bundle) = &self.store.packs[self.pack_next];
            if self.entry_next == 0 && self.pack_order.is_empty() {
                let mut order: Vec<u32> = (0..bundle.index.num_objects()).collect();
                order.sort_by_key(|&i| bundle.index.pack_offset_at_index(i));
                self.pack_order = order;
            }
            if let Some(&entry) = self.pack_order.get(self.entry_next) {
                self.entry_next += 1;
                let id = ObjectId::from(bundle.index.oid_at_index(entry));
                if !self.seen.insert(id) {
                    continue;
                }
                return Some(self.read_packed(self.pack_next, entry));
            }
            self.pack_next += 1;
            self.entry_next = 0;
            self.pack_order.clear();
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Loose objects
// ---------------------------------------------------------------------------

/// Read and inflate a single loose Git object file.
///
/// Returns `(kind, payload_bytes)` where `payload` is the raw content (the
/// part after `<kind> <size>\0`). `gix-object` parses the header. The size it
/// declares must match the payload.
fn read_loose_object(path: &Path) -> Result<(ObjectKind, Vec<u8>), GitInteropError> {
    let malformed = |reason: String| GitInteropError::MalformedObject {
        path: path.to_owned(),
        reason,
    };
    let compressed = std::fs::read(path)?;
    let mut raw = Vec::new();
    ZlibDecoder::new(compressed.as_slice())
        .read_to_end(&mut raw)
        .map_err(|e| malformed(format!("zlib decompress failed: {e}")))?;
    let (kind, size, header_len) = gix_object::decode::loose_header(&raw)
        .map_err(|e| malformed(format!("bad object header: {e}")))?;
    let payload = raw.split_off(header_len);
    if payload.len() as u64 != size {
        return Err(malformed(format!(
            "header declares {size} bytes but the payload holds {}",
            payload.len()
        )));
    }
    Ok((ObjectKind::from_gix(kind), payload))
}

/// Walk `<git_dir>/objects/` collecting all loose object paths.
///
/// Each subdirectory is two hex characters; each file is the remaining 38
/// characters. Other files, such as Git's own temporary files, are not
/// objects. A SHA-256 object name means a SHA-256 repository, which import
/// does not read yet. That is an error, not a skip.
fn collect_loose_objects(git_dir: &Path) -> Result<Vec<(ObjectId, PathBuf)>, GitInteropError> {
    let objects_dir = git_dir.join("objects");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&objects_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.len() != 2 || !name_str.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let prefix = name_str.to_string();
        let sub_path = entry.path();
        if sub_path.is_dir() {
            for sub in std::fs::read_dir(&sub_path)? {
                let sub = sub?;
                let sub_name = sub.file_name();
                let hex = format!("{prefix}{}", sub_name.to_string_lossy());
                if let Ok(id) = ObjectId::from_hex(hex.as_bytes()) {
                    if id.kind() != INTEROP_ALGO.to_gix() {
                        return Err(GitInteropError::Unsupported(format!(
                            "{} is a {:?} object; import reads SHA-1 repositories only",
                            sub.path().display(),
                            id.kind()
                        )));
                    }
                    out.push((id, sub.path()));
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Write one object as a loose Git object file and return its SHA-1 hex.
///
/// The file is placed at `objects/<xx>/<rest>`. The content is the
/// zlib-deflated `"<kind> <size>\0<payload>"`, with the header from
/// `gix-object`. The id is computed with the collision-detecting hasher.
pub fn write_loose_object(
    git_dir: &Path,
    kind: ObjectKind,
    payload: &[u8],
) -> Result<String, GitInteropError> {
    let sha1 = git_sha1(kind, payload).map_err(|reason| GitInteropError::MalformedObject {
        path: git_dir.to_owned(),
        reason,
    })?;
    let dir = git_dir.join("objects").join(&sha1[..2]);
    std::fs::create_dir_all(&dir)?;
    let file_path = dir.join(&sha1[2..]);

    // Idempotent: skip if already written.
    if file_path.exists() {
        return Ok(sha1);
    }

    let header = gix_object::encode::loose_header(kind.to_gix(), payload.len() as u64);
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&header)?;
    encoder.write_all(payload)?;
    let compressed = encoder.finish()?;

    std::fs::write(file_path, compressed)?;
    Ok(sha1)
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

/// Objects decoded ahead of the database writer.
const IMPORT_QUEUE: usize = 64;

/// Import a Git repository from a path on disk into Sharp.
///
/// `git_path` may be either a working directory (`.git/` is appended if no
/// `HEAD` file is found directly) or a bare repo directory.
///
/// Every object in the store is stored in `sharp.git_objects`; refs and HEAD
/// are mirrored to `sharp.git_refs`. Objects are decoded on a blocking thread
/// and handed to the database writer through a bounded queue.
///
/// # Errors
///
/// Returns [`SharpError`] on database errors, and on any object that cannot
/// be read or does not hash to its id. No object is skipped. Objects stored
/// before the failure stay stored, and a rerun is idempotent.
pub async fn import_git_repo(
    pool: &PgPool,
    repo_id: Uuid,
    git_path: &Path,
) -> Result<ImportResult, SharpError> {
    let git_dir = resolve_git_dir(git_path);
    let mut result = ImportResult::default();

    // --- Objects: loose and packed ---
    let (tx, mut rx) =
        tokio::sync::mpsc::channel::<Result<GitObject, GitInteropError>>(IMPORT_QUEUE);
    let reader_dir = git_dir.clone();
    let reader = tokio::task::spawn_blocking(move || {
        let store = match GitObjectStore::open(&reader_dir) {
            Ok(store) => store,
            Err(e) => {
                let _ = tx.blocking_send(Err(e));
                return;
            }
        };
        for object in store.objects() {
            let failed = object.is_err();
            // A closed queue means the writer stopped. Stop reading too.
            if tx.blocking_send(object).is_err() || failed {
                return;
            }
        }
    });
    while let Some(object) = rx.recv().await {
        let object = object.map_err(|e| SharpError::GitInterop(e.to_string()))?;
        if import_one_object(pool, repo_id, &object.id, object.kind, &object.data).await? {
            result.objects_imported += 1;
        }
    }
    reader
        .await
        .map_err(|e| SharpError::GitInterop(format!("object reader failed: {e}")))?;

    // --- Mirror refs ---
    let refs_dir = git_dir.join("refs");
    if refs_dir.is_dir() {
        mirror_refs_dir(pool, repo_id, &refs_dir, &refs_dir, &mut result).await;
    }
    // Packed refs.
    let packed_refs_path = git_dir.join("packed-refs");
    if packed_refs_path.exists() {
        mirror_packed_refs(pool, repo_id, &packed_refs_path, &mut result).await;
    }

    // --- HEAD ---
    let head_path = git_dir.join("HEAD");
    if let Ok(head_content) = std::fs::read_to_string(&head_path) {
        let trimmed = head_content.trim();
        if let Some(sym_target) = trimmed.strip_prefix("ref: ") {
            upsert_symbolic_ref(pool, repo_id, "HEAD", sym_target.trim())
                .await
                .map_err(|e| result.warnings.push(format!("HEAD: {e}")))
                .ok();
            result.head = Some(sym_target.trim().to_string());
        } else if is_hex_sha1(trimmed) {
            upsert_direct_ref(pool, repo_id, "HEAD", trimmed)
                .await
                .map_err(|e| result.warnings.push(format!("HEAD (detached): {e}")))
                .ok();
            result.head = Some(trimmed.to_string());
        }
    }

    Ok(result)
}

/// Resolves a path to the actual git directory (handles both bare repos and
/// working-directory `.git`).
fn resolve_git_dir(path: &Path) -> PathBuf {
    // If HEAD exists at this path, it is already a git dir (bare or .git/).
    if path.join("HEAD").exists() {
        return path.to_owned();
    }
    // Try appending .git/.
    let dotgit = path.join(".git");
    if dotgit.join("HEAD").exists() {
        return dotgit;
    }
    // Fall back to the provided path.
    path.to_owned()
}

fn is_hex_sha1(s: &str) -> bool {
    s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Insert one object into `sharp.git_objects`.  Returns `Ok(true)` on new
/// insert, `Ok(false)` when already present.
async fn import_one_object(
    pool: &PgPool,
    repo_id: Uuid,
    sha1: &str,
    kind: ObjectKind,
    payload: &[u8],
) -> Result<bool, SharpError> {
    let rows_affected = sqlx::query(
        r#"
        INSERT INTO sharp.git_objects (sha1, repo_id, kind, data)
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (repo_id, sha1) DO NOTHING
        "#,
    )
    .bind(sha1)
    .bind(repo_id)
    .bind(kind.as_str())
    .bind(payload)
    .execute(pool)
    .await?
    .rows_affected();

    Ok(rows_affected > 0)
}

/// Walk a `refs/` directory tree recursively, inserting each leaf ref.
async fn mirror_refs_dir(
    pool: &PgPool,
    repo_id: Uuid,
    base: &Path,
    current: &Path,
    result: &mut ImportResult,
) {
    let Ok(rd) = std::fs::read_dir(current) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            Box::pin(mirror_refs_dir(pool, repo_id, base, &path, result)).await;
        } else if let Ok(sha1) = std::fs::read_to_string(&path) {
            let sha1 = sha1.trim().to_string();
            if !is_hex_sha1(&sha1) {
                continue;
            }
            // Build ref name from the path relative to the git_dir/refs parent.
            let rel = path
                .strip_prefix(base.parent().unwrap_or(base))
                .unwrap_or(&path);
            let ref_name = rel.to_string_lossy().replace('\\', "/");
            match upsert_direct_ref(pool, repo_id, &ref_name, &sha1).await {
                Ok(()) => result.refs_imported += 1,
                Err(e) => result.warnings.push(format!("{ref_name}: {e}")),
            }
        }
    }
}

/// Mirror packed-refs file.
async fn mirror_packed_refs(pool: &PgPool, repo_id: Uuid, path: &Path, result: &mut ImportResult) {
    let Ok(content) = std::fs::read_to_string(path) else {
        return;
    };
    for line in content.lines() {
        if line.starts_with('#') || line.starts_with('^') {
            continue;
        }
        let parts: Vec<&str> = line.splitn(2, ' ').collect();
        if parts.len() != 2 {
            continue;
        }
        let sha1 = parts[0];
        let ref_name = parts[1];
        if !is_hex_sha1(sha1) {
            continue;
        }
        match upsert_direct_ref(pool, repo_id, ref_name, sha1).await {
            Ok(()) => result.refs_imported += 1,
            Err(e) => result.warnings.push(format!("{ref_name}: {e}")),
        }
    }
}

async fn upsert_direct_ref(
    pool: &PgPool,
    repo_id: Uuid,
    ref_name: &str,
    sha1: &str,
) -> Result<(), SharpError> {
    sqlx::query(
        r#"
        INSERT INTO sharp.git_refs (repo_id, ref_name, sha1, symbolic_target)
        VALUES ($1, $2, $3, NULL)
        ON CONFLICT (repo_id, ref_name) DO UPDATE
            SET sha1 = EXCLUDED.sha1,
                symbolic_target = NULL,
                updated_at = now()
        "#,
    )
    .bind(repo_id)
    .bind(ref_name)
    .bind(sha1)
    .execute(pool)
    .await?;
    Ok(())
}

async fn upsert_symbolic_ref(
    pool: &PgPool,
    repo_id: Uuid,
    ref_name: &str,
    target: &str,
) -> Result<(), SharpError> {
    sqlx::query(
        r#"
        INSERT INTO sharp.git_refs (repo_id, ref_name, sha1, symbolic_target)
        VALUES ($1, $2, NULL, $3)
        ON CONFLICT (repo_id, ref_name) DO UPDATE
            SET sha1 = NULL,
                symbolic_target = EXCLUDED.symbolic_target,
                updated_at = now()
        "#,
    )
    .bind(repo_id)
    .bind(ref_name)
    .bind(target)
    .execute(pool)
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Linear history check
// ---------------------------------------------------------------------------

/// Walk the parent chain from `tip_sha1` for `repo_id`.
///
/// Returns the ordered list of commit SHA-1s from oldest to newest if the
/// history is fully linear (every commit has at most one parent).
///
/// # Errors
///
/// Returns [`GitInteropError::NonLinearHistory`] if any commit has > 1 parent,
/// or [`SharpError`] on database or parse errors.
pub async fn linear_history(
    pool: &PgPool,
    repo_id: Uuid,
    tip_sha1: &str,
) -> Result<Vec<String>, SharpError> {
    let mut chain: Vec<String> = Vec::new();
    let mut current = tip_sha1.to_string();
    let mut visited = std::collections::HashSet::new();

    loop {
        if !visited.insert(current.clone()) {
            return Err(SharpError::GitInterop(format!(
                "cycle detected at commit {current}"
            )));
        }
        chain.push(current.clone());

        let row = sqlx::query(
            "SELECT data FROM sharp.git_objects WHERE repo_id = $1 AND sha1 = $2 AND kind = 'commit'",
        )
        .bind(repo_id)
        .bind(&current)
        .fetch_optional(pool)
        .await?;

        let Some(row) = row else {
            break;
        };
        let payload: Vec<u8> = row.try_get("data")?;
        let parents = parse_commit_parents(&payload)?;

        match parents.len() {
            0 => break, // root commit
            1 => current = parents.into_iter().next().unwrap(),
            n => {
                return Err(SharpError::GitInterop(format!(
                    "non-linear history: commit {} has {n} parents; \
                     sharp git export refuses non-linear histories per architecture §7",
                    chain.last().unwrap()
                )));
            }
        }
    }

    chain.reverse(); // oldest first
    Ok(chain)
}

/// Parse parent SHA-1s from a raw git commit payload.
///
/// `gix-object` parses the commit. A payload that is not a valid commit is an
/// error, never an empty parent list.
fn parse_commit_parents(payload: &[u8]) -> Result<Vec<String>, SharpError> {
    let commit = gix_object::CommitRef::from_bytes(payload, INTEROP_ALGO.to_gix())
        .map_err(|e| SharpError::GitInterop(format!("malformed commit payload: {e}")))?;
    Ok(commit.parents().map(|p| p.to_string()).collect())
}

/// Resolve a ref name to its SHA-1, following symbolic refs one level.
async fn resolve_ref(pool: &PgPool, repo_id: Uuid, ref_name: &str) -> Result<String, SharpError> {
    let row = sqlx::query(
        "SELECT sha1, symbolic_target FROM sharp.git_refs WHERE repo_id = $1 AND ref_name = $2",
    )
    .bind(repo_id)
    .bind(ref_name)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| SharpError::GitInterop(format!("ref not found: {ref_name}")))?;

    let sha1: Option<String> = row.try_get("sha1")?;
    if let Some(sha) = sha1 {
        return Ok(sha);
    }
    let sym: Option<String> = row.try_get("symbolic_target")?;
    if let Some(target) = sym {
        return Box::pin(resolve_ref(pool, repo_id, &target)).await;
    }
    Err(SharpError::GitInterop(format!(
        "ref {ref_name} has neither sha1 nor symbolic_target"
    )))
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

/// Export a linear Sharp branch as a bare Git repository on disk.
///
/// Creates a bare repo at `destination` containing every object reachable from
/// `branch_ref`, writes each as a loose object (zlib-deflated), sets the
/// branch ref, and writes HEAD.
///
/// # Errors
///
/// Returns [`SharpError`] if the history is non-linear, the branch is not
/// found, or a database / I/O error occurs.
pub async fn export_git_repo(
    pool: &PgPool,
    repo_id: Uuid,
    branch_ref: &str,
    destination: &Path,
) -> Result<ExportResult, SharpError> {
    // 1. Resolve branch to tip commit SHA-1.
    let tip_sha1 = resolve_ref(pool, repo_id, branch_ref).await?;

    // 2. Verify linearity — errors on merge commits.
    let history = linear_history(pool, repo_id, &tip_sha1).await?;

    // 3. Initialise bare repo directory.
    std::fs::create_dir_all(destination).map_err(|e| {
        SharpError::GitInterop(format!(
            "failed to create destination {}: {e}",
            destination.display()
        ))
    })?;
    init_bare_repo(destination).map_err(|e| {
        SharpError::GitInterop(format!(
            "failed to initialise bare repo at {}: {e}",
            destination.display()
        ))
    })?;

    let warnings = Vec::new();

    // 4. Collect all objects reachable from the tip via the commit graph.
    //    For v1 we export every object stored for this repo.
    let sha1s: Vec<String> =
        sqlx::query_scalar("SELECT sha1 FROM sharp.git_objects WHERE repo_id = $1")
            .bind(repo_id)
            .fetch_all(pool)
            .await?;

    let mut objects_exported = 0usize;

    for sha1 in &sha1s {
        let row = sqlx::query(
            "SELECT kind, data FROM sharp.git_objects WHERE repo_id = $1 AND sha1 = $2",
        )
        .bind(repo_id)
        .bind(sha1)
        .fetch_optional(pool)
        .await?;

        let Some(row) = row else { continue };
        let kind_str: String = row.try_get("kind")?;
        let payload: Vec<u8> = row.try_get("data")?;
        let kind = ObjectKind::from_str(&kind_str).ok_or_else(|| {
            SharpError::GitInterop(format!(
                "{sha1}: stored kind {kind_str:?} is not a Git kind"
            ))
        })?;

        // The id is recomputed from the stored bytes. A row whose bytes do
        // not hash to its key fails the export, so no broken object ships.
        let written = write_loose_object(destination, kind, &payload)
            .map_err(|e| SharpError::GitInterop(format!("{sha1}: {e}")))?;
        if written != *sha1 {
            return Err(SharpError::GitInterop(
                GitInteropError::HashMismatch {
                    expected: sha1.clone(),
                    computed: written,
                }
                .to_string(),
            ));
        }
        objects_exported += 1;
    }

    // 5. Write the branch ref.
    let ref_path = destination.join(branch_ref);
    if let Some(parent) = ref_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| SharpError::GitInterop(format!("create ref dir: {e}")))?;
    }
    std::fs::write(&ref_path, format!("{tip_sha1}\n"))
        .map_err(|e| SharpError::GitInterop(format!("write ref: {e}")))?;

    // 6. Write HEAD.
    std::fs::write(destination.join("HEAD"), format!("ref: {branch_ref}\n"))
        .map_err(|e| SharpError::GitInterop(format!("write HEAD: {e}")))?;

    Ok(ExportResult {
        commits_exported: history.len(),
        objects_exported,
        destination: destination.to_owned(),
        warnings,
    })
}

/// Initialise a minimal bare Git repository layout.
fn init_bare_repo(dest: &Path) -> Result<(), std::io::Error> {
    // Standard bare repo structure.
    for sub in &[
        "objects",
        "objects/info",
        "objects/pack",
        "refs/heads",
        "refs/tags",
    ] {
        std::fs::create_dir_all(dest.join(sub))?;
    }
    // config
    std::fs::write(
        dest.join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = true\n",
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // Well-known SHA-1 values from stock git.
    const EMPTY_BLOB_SHA1: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
    const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

    #[test]
    fn git_sha1_empty_blob() {
        let sha = git_sha1(ObjectKind::Blob, &[]).unwrap();
        assert_eq!(sha, EMPTY_BLOB_SHA1);
    }

    #[test]
    fn git_sha1_empty_tree() {
        let sha = git_sha1(ObjectKind::Tree, &[]).unwrap();
        assert_eq!(sha, EMPTY_TREE_SHA1);
    }

    #[test]
    fn git_sha1_known_blob() {
        // echo -ne "what is up, doc?\n" | git hash-object --stdin
        //   → 7108f7ecb345ee9d0084193f147cdad4d2998293
        let payload = b"what is up, doc?\n";
        let sha = git_sha1(ObjectKind::Blob, payload).unwrap();
        assert_eq!(sha, "7108f7ecb345ee9d0084193f147cdad4d2998293");
    }

    #[test]
    fn write_and_read_loose_object_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let payload = b"hello, git!";
        let kind = ObjectKind::Blob;
        let sha1 = git_sha1(kind, payload).unwrap();

        let written = write_loose_object(dir.path(), kind, payload).expect("write");
        assert_eq!(written, sha1);

        let obj_path = dir.path().join("objects").join(&sha1[..2]).join(&sha1[2..]);
        assert!(obj_path.exists(), "loose object file should exist");

        let (read_kind, read_payload) = read_loose_object(&obj_path).expect("read");
        assert_eq!(read_kind, ObjectKind::Blob);
        assert_eq!(read_payload, payload);
    }

    #[test]
    fn write_loose_object_is_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let payload = b"idempotent";
        let first = write_loose_object(dir.path(), ObjectKind::Blob, payload).expect("first write");
        let second =
            write_loose_object(dir.path(), ObjectKind::Blob, payload).expect("second write");
        assert_eq!(first, second);
    }

    #[test]
    fn parse_commit_parents_no_parents() {
        let payload = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nauthor A <a@b.com> 0 +0000\ncommitter A <a@b.com> 0 +0000\n\ninitial\n";
        let parents = parse_commit_parents(payload).expect("parse");
        assert!(parents.is_empty());
    }

    #[test]
    fn parse_commit_parents_one_parent() {
        let payload = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nparent aabbccddaabbccddaabbccddaabbccddaabbccdd\nauthor A <a@b.com> 0 +0000\ncommitter A <a@b.com> 0 +0000\n\nsecond\n";
        let parents = parse_commit_parents(payload).expect("parse");
        assert_eq!(parents, vec!["aabbccddaabbccddaabbccddaabbccddaabbccdd"]);
    }

    #[test]
    fn parse_commit_parents_merge_two() {
        let payload = b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nparent aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nparent bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\nauthor A <a@b.com> 0 +0000\ncommitter A <a@b.com> 0 +0000\n\nmerge\n";
        let parents = parse_commit_parents(payload).expect("parse");
        assert_eq!(parents.len(), 2);
    }

    #[test]
    fn is_hex_sha1_valid() {
        assert!(is_hex_sha1("aabbccddaabbccddaabbccddaabbccddaabbccdd"));
        assert!(is_hex_sha1(EMPTY_BLOB_SHA1));
    }

    #[test]
    fn is_hex_sha1_invalid() {
        assert!(!is_hex_sha1("short"));
        assert!(!is_hex_sha1("ggbbccddaabbccddaabbccddaabbccddaabbccdd")); // 'g' not hex
        assert!(!is_hex_sha1("")); // empty
    }

    #[test]
    fn collect_loose_objects_finds_files() {
        // Create a fake object store on disk.
        let dir = tempfile::tempdir().expect("tempdir");
        let obj_dir = dir.path().join("objects").join("ab");
        std::fs::create_dir_all(&obj_dir).unwrap();
        let hex = "ab".to_string() + &"c".repeat(38); // 40-char hex
        std::fs::write(obj_dir.join("c".repeat(38)), b"fake").unwrap();
        // Git's temporary files are not objects.
        std::fs::write(obj_dir.join("tmp_obj_123"), b"partial").unwrap();

        let found = collect_loose_objects(dir.path()).expect("collect");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0.to_string(), hex);
    }

    #[test]
    fn corrupt_loose_object_fails_the_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = write_loose_object(dir.path(), ObjectKind::Blob, b"original").unwrap();
        // Put another object's bytes under this id.
        let other = tempfile::tempdir().expect("tempdir");
        let other_id = write_loose_object(other.path(), ObjectKind::Blob, b"swapped").unwrap();
        let path = |root: &Path, id: &str| root.join("objects").join(&id[..2]).join(&id[2..]);
        std::fs::copy(path(other.path(), &other_id), path(dir.path(), &id)).unwrap();

        let store = GitObjectStore::open(dir.path()).expect("open");
        let results: Vec<_> = store.objects().collect();
        assert_eq!(results.len(), 1);
        assert!(
            matches!(results[0], Err(GitInteropError::HashMismatch { .. })),
            "got {results:?}"
        );
    }

    #[test]
    fn loose_object_with_wrong_declared_size_fails_the_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("obj");
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"blob 99 short").unwrap();
        std::fs::write(&path, encoder.finish().unwrap()).unwrap();
        let err = read_loose_object(&path).unwrap_err();
        assert!(err.to_string().contains("declares 99 bytes"), "got {err}");
    }

    #[test]
    fn alternates_are_refused_not_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("objects/info")).unwrap();
        std::fs::write(
            dir.path().join("objects/info/alternates"),
            "/elsewhere/objects\n",
        )
        .unwrap();
        let err = GitObjectStore::open(dir.path()).err().expect("must refuse");
        assert!(matches!(err, GitInteropError::Unsupported(_)), "got {err}");
    }

    #[test]
    fn pack_without_index_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("objects/pack")).unwrap();
        std::fs::write(dir.path().join("objects/pack/pack-x.pack"), b"PACK").unwrap();
        let err = GitObjectStore::open(dir.path()).err().expect("must fail");
        assert!(
            matches!(err, GitInteropError::MalformedPack { .. }),
            "got {err}"
        );
    }

    #[test]
    fn sha256_loose_object_is_refused_not_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let obj_dir = dir.path().join("objects").join("ab");
        std::fs::create_dir_all(&obj_dir).unwrap();
        std::fs::write(obj_dir.join("c".repeat(62)), b"fake").unwrap();
        let err = GitObjectStore::open(dir.path()).err().expect("must refuse");
        assert!(matches!(err, GitInteropError::Unsupported(_)), "got {err}");
    }

    #[test]
    fn parse_commit_parents_rejects_garbage() {
        assert!(parse_commit_parents(b"not a commit").is_err());
    }

    /// The import future must be `Send`, so a multi-threaded runtime can run it.
    #[allow(dead_code)]
    fn import_future_is_send(pool: &PgPool, path: &Path) {
        fn assert_send<T: Send>(_: T) {}
        assert_send(import_git_repo(pool, Uuid::nil(), path));
    }
}
