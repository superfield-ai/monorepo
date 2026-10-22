//! Backup, restore and purge overlays (`ctx-retention-export`,
//! `docs/contextctl/architecture.md` §§4, 12.1, 12.2).
//!
//! [`export`] copies one namespace's directory while the store's commit guard
//! is held, then writes a manifest: the namespace lineage, the committed range,
//! every visible head (policy and template revisions among them), the format
//! versions, the retained artifact digests, and the SHA-256 and length of every
//! file. The manifest can be sealed with an operator key. The purge salt is
//! never copied: it is the secret that lets a holder test a name against a purge
//! marker, so restore takes it from an escrow file instead.
//!
//! [`restore`] never touches the live path until the copy has passed every
//! check. It verifies each byte as it copies it into a private staging
//! namespace, refuses any file the manifest does not name, and opens the copy
//! through the store's own recovery, which re-checks the journal chain and the
//! committed digests. It then applies the destination's purge overlay, erases
//! what the overlay withdraws, and only then renames the copy into place. A
//! backup restored without an overlay lands under `recovery/`, where no reader
//! opens it.
//!
//! Authority is the destination's: the restoring principal must be listed in the
//! destination's `administrators` file. Identities and approvals recorded in the
//! backup's journal are historical provenance and never authorize anything.

use contextctl::schema::authority::POLICY_FORMAT_VERSION;
use contextctl::schema::{Digest, Identifier, NamespaceId, SCHEMA_VERSION};
use contextctl::sha256_hex;
use contextctl::store::journal;
use contextctl::store::{
    sync_dir, write_file_synced, CommitRequest, EraseReport, IdempotencyKey, Limits,
    NamespaceStore, ObjectPath, StoreError, LOCK_FILE,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const BACKUP_FORMAT_VERSION: u32 = 1;
pub const OVERLAY_FORMAT_VERSION: u32 = 1;
/// The namespace file format this build writes and reads.
pub const NAMESPACE_FORMAT_VERSION: u64 = 1;
pub const MANIFEST_FILE: &str = "backup.json";
/// The destination's list of principals allowed to restore into it, one per line.
pub const ADMINISTRATORS_FILE: &str = "administrators";
pub const STAGING_DIR: &str = "restore-staging";
pub const RECOVERY_DIR: &str = "recovery";

#[derive(Debug)]
pub enum BackupError {
    /// The backup, its manifest or its overlay is not what it claims to be.
    Invalid(String),
    /// Well formed, but this destination does not allow it.
    Refused(String),
    Store(StoreError),
    Io(std::io::Error),
}

impl std::fmt::Display for BackupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackupError::Invalid(why) => write!(f, "invalid backup: {why}"),
            BackupError::Refused(why) => write!(f, "refused: {why}"),
            BackupError::Store(e) => write!(f, "store: {e}"),
            BackupError::Io(e) => write!(f, "io: {e}"),
        }
    }
}

impl std::error::Error for BackupError {}

impl From<StoreError> for BackupError {
    fn from(e: StoreError) -> Self {
        BackupError::Store(e)
    }
}

impl From<std::io::Error> for BackupError {
    fn from(e: std::io::Error) -> Self {
        BackupError::Io(e)
    }
}

fn json_error(e: serde_json::Error) -> BackupError {
    BackupError::Invalid(e.to_string())
}

/// One copied file: its path under the namespace, its digest and its length.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub digest: String,
    pub len: u64,
}

/// What a backup contains and where it was taken. Written last, so a backup
/// without a manifest is incomplete by definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format_version: u32,
    pub schema_version: u32,
    pub policy_format_version: u32,
    pub namespace: String,
    /// Digest of the purge salt: the namespace lineage a restore must match.
    pub lineage: String,
    /// The namespace's cutover generation (§12.1) when the backup was taken.
    /// A restore activates the next one, so a client holding the old
    /// generation must reconnect rather than write into the restored copy.
    #[serde(default = "first_generation")]
    pub generation: u64,
    pub first_commit_seq: u64,
    pub last_commit_seq: u64,
    pub last_digest: Option<String>,
    /// Every visible head, `<kind>/<id>` to revision. Policy and template
    /// revisions are the `policies/` and `templates/` entries.
    pub heads: BTreeMap<String, String>,
    /// Digests of the retained artifacts, each also a file under `artifacts/`.
    pub artifacts: Vec<String>,
    pub files: Vec<FileEntry>,
    /// SHA-256 over the operator's seal key and the manifest without this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seal: Option<String>,
}

fn first_generation() -> u64 {
    1
}

/// The cutover generation recorded in a namespace directory's `namespace.jsonl`;
/// a namespace that never recorded one is in its first.
pub fn namespace_generation(namespace_root: &Path) -> u64 {
    std::fs::read(namespace_root.join("namespace.jsonl"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(b.trim_ascii()).ok())
        .and_then(|v| v.get("generation").and_then(|g| g.as_u64()))
        .unwrap_or(1)
}

/// The purge markers one namespace has committed, for a restore to apply.
/// Markers are salted hashes: the overlay names no withdrawn source or digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PurgeOverlay {
    pub format_version: u32,
    pub namespace: String,
    pub lineage: String,
    /// The commit position the markers were read at.
    pub commit_seq: u64,
    pub markers: Vec<String>,
}

/// What a restore does with the overlay it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    /// The destination's current purge markers. The overlay must be at or past
    /// the backup's last commit, or it cannot withdraw what the backup forgot.
    Current(PurgeOverlay),
    /// No overlay is available. The copy is kept under `recovery/` and never
    /// activated as a readable namespace.
    Restricted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activation {
    /// The copy is now the readable namespace at `context_root/<namespace>`.
    Live,
    /// The copy is parked under `context_root/recovery/` and serves no reads.
    Recovery,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub namespace: String,
    pub activation: Activation,
    pub path: PathBuf,
    pub last_commit_seq: u64,
    /// The generation the restored namespace activates as.
    pub generation: u64,
    /// Purge markers the overlay added beyond what the backup already held.
    pub overlay_markers_applied: usize,
    /// Physical cleanup of everything the markers withdraw, done before activation.
    pub erased: EraseReport,
}

pub struct RestoreRequest<'a> {
    pub backup: &'a Path,
    pub context_root: &'a Path,
    /// Must appear in the destination's `administrators` file.
    pub administrator: &'a str,
    pub seal_key: Option<&'a [u8]>,
    /// The namespace's purge salt, from escrow. Its digest must match the
    /// manifest's lineage.
    pub salt: &'a [u8],
    pub overlay: Overlay,
}

// --- export ------------------------------------------------------------

/// Files a backup never copies: derived and staged state, the writer's lock,
/// and the purge salt.
fn excluded(rel: &str) -> bool {
    let top = rel.split('/').next().unwrap_or(rel);
    matches!(top, "staging" | "derived") || rel == LOCK_FILE || rel == "purge.salt"
}

fn relative(root: &Path, path: &Path) -> Result<String, BackupError> {
    path.strip_prefix(root)
        .ok()
        .and_then(|p| p.to_str())
        .map(|s| s.replace('\\', "/"))
        .ok_or_else(|| BackupError::Invalid(format!("{} is outside its root", path.display())))
}

fn sorted_entries(dir: &Path) -> Result<Vec<std::fs::DirEntry>, BackupError> {
    let mut entries = std::fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.path());
    Ok(entries)
}

fn copy_tree(
    root: &Path,
    dir: &Path,
    copy_root: &Path,
    out: &mut Vec<FileEntry>,
) -> Result<(), BackupError> {
    for entry in sorted_entries(dir)? {
        let path = entry.path();
        let rel = relative(root, &path)?;
        if excluded(&rel) {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(root, &path, copy_root, out)?;
        } else if kind.is_file() {
            let bytes = std::fs::read(&path)?;
            let target = copy_root.join(&rel);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            write_file_synced(&target, &bytes)?;
            out.push(FileEntry {
                digest: sha256_hex(&bytes),
                len: bytes.len() as u64,
                path: rel,
            });
        } else {
            return Err(BackupError::Invalid(format!(
                "{} is neither a file nor a directory",
                path.display()
            )));
        }
    }
    Ok(())
}

fn seal_of(key: &[u8], manifest: &Manifest) -> String {
    let mut unsealed = manifest.clone();
    unsealed.seal = None;
    let mut input = key.to_vec();
    input.extend(serde_json::to_vec(&unsealed).expect("a manifest always serializes"));
    sha256_hex(&input)
}

/// Copy the namespace into `dest/<namespace>/` and write `dest/backup.json`.
/// `dest` must be empty or absent. The copy is taken under the commit guard,
/// so every file reflects one committed position.
pub fn export(
    store: &NamespaceStore,
    dest: &Path,
    seal_key: Option<&[u8]>,
) -> Result<Manifest, BackupError> {
    if dest.exists() && std::fs::read_dir(dest)?.next().is_some() {
        return Err(BackupError::Refused(format!(
            "{} is not empty",
            dest.display()
        )));
    }
    let namespace = store.namespace().as_str().to_string();
    let copy_root = dest.join(&namespace);
    std::fs::create_dir_all(&copy_root)?;
    let (generation, files, heads, window, last_digest, lineage) = store.quiesce(|root| {
        let mut files = Vec::new();
        copy_tree(root, root, &copy_root, &mut files)?;
        Ok::<_, BackupError>((
            namespace_generation(root),
            files,
            store.heads(),
            store.replay_window(),
            store.last_record_digest(),
            store.lineage_digest(),
        ))
    })?;
    let artifacts = files
        .iter()
        .filter_map(|f| f.path.strip_prefix("artifacts/"))
        .map(String::from)
        .collect();
    let mut manifest = Manifest {
        format_version: BACKUP_FORMAT_VERSION,
        schema_version: SCHEMA_VERSION,
        policy_format_version: POLICY_FORMAT_VERSION,
        namespace,
        lineage,
        generation,
        first_commit_seq: window.oldest_commit_seq,
        last_commit_seq: window.head_commit_seq,
        last_digest,
        heads,
        artifacts,
        files,
        seal: None,
    };
    manifest.seal = seal_key.map(|key| seal_of(key, &manifest));
    write_file_synced(
        &dest.join(MANIFEST_FILE),
        &serde_json::to_vec_pretty(&manifest).map_err(json_error)?,
    )?;
    Ok(manifest)
}

/// The overlay of `store`'s purge markers, read at one commit position.
pub fn export_overlay(store: &NamespaceStore) -> PurgeOverlay {
    let (commit_seq, markers) = store.quiesce(|_| (store.head_commit_seq(), store.purge_markers()));
    PurgeOverlay {
        format_version: OVERLAY_FORMAT_VERSION,
        namespace: store.namespace().as_str().to_string(),
        lineage: store.lineage_digest(),
        commit_seq,
        markers,
    }
}

// --- validation --------------------------------------------------------

/// Read and check a backup's manifest: its formats, its seal and its namespace.
pub fn read_manifest(backup: &Path, seal_key: Option<&[u8]>) -> Result<Manifest, BackupError> {
    let bytes = std::fs::read(backup.join(MANIFEST_FILE))
        .map_err(|e| BackupError::Invalid(format!("no readable manifest: {e}")))?;
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .map_err(|e| BackupError::Invalid(format!("the manifest does not parse: {e}")))?;
    if manifest.format_version != BACKUP_FORMAT_VERSION {
        return Err(BackupError::Invalid(format!(
            "backup format {} is not readable by this build (supports {BACKUP_FORMAT_VERSION})",
            manifest.format_version
        )));
    }
    if manifest.schema_version != SCHEMA_VERSION {
        return Err(BackupError::Invalid(format!(
            "schema version {} is not readable by this build (supports {SCHEMA_VERSION})",
            manifest.schema_version
        )));
    }
    if manifest.policy_format_version != POLICY_FORMAT_VERSION {
        return Err(BackupError::Invalid(format!(
            "policy format {} is not readable by this build (supports {POLICY_FORMAT_VERSION})",
            manifest.policy_format_version
        )));
    }
    NamespaceId::new(&manifest.namespace)
        .map_err(|e| BackupError::Invalid(format!("the manifest namespace: {e}")))?;
    match (seal_key, manifest.seal.as_deref()) {
        (Some(key), Some(seal)) if seal_of(key, &manifest) == seal => {}
        (Some(_), Some(_)) => {
            return Err(BackupError::Invalid(
                "the manifest seal does not verify under the seal key".into(),
            ))
        }
        (Some(_), None) => {
            return Err(BackupError::Invalid(
                "a seal key was given but the backup is unsealed".into(),
            ))
        }
        (None, Some(_)) => {
            return Err(BackupError::Invalid(
                "the backup is sealed; restore needs its seal key".into(),
            ))
        }
        (None, None) => {}
    }
    Ok(manifest)
}

/// Whether `rel` is a file this build writes into a namespace.
fn allowed(rel: &str) -> bool {
    if matches!(rel, "namespace.jsonl" | "purge/ledger.jsonl") {
        return true;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    match parts.as_slice() {
        ["events", "commits", seg] => journal::segment_index(seg).is_some(),
        ["snapshots", name] => name
            .strip_prefix("snap-")
            .and_then(|s| s.strip_suffix(".jsonl"))
            .is_some_and(|s| s.parse::<u64>().is_ok()),
        ["artifacts", digest] => Digest::new(*digest).is_ok(),
        _ => ObjectPath::parse(rel).is_ok(),
    }
}

/// The store's own JSONL files must parse before anything reads them: every line
/// of a journal segment is an object, and the namespace file names a format this
/// build reads. Revision bodies are opaque to the store; their envelopes are
/// checked by the schema layer when they are written, not here.
fn check_jsonl(rel: &str, bytes: &[u8]) -> Result<(), BackupError> {
    let is_segment = rel.starts_with("events/commits/");
    if rel != "namespace.jsonl" && !is_segment {
        return Ok(());
    }
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let value: serde_json::Value = serde_json::from_slice(line)
            .map_err(|e| BackupError::Invalid(format!("{rel} has a line that is not JSON: {e}")))?;
        if !value.is_object() {
            return Err(BackupError::Invalid(format!(
                "{rel} has a line that is not an object"
            )));
        }
        if rel == "namespace.jsonl"
            && value.get("format_version").and_then(|v| v.as_u64())
                != Some(NAMESPACE_FORMAT_VERSION)
        {
            return Err(BackupError::Invalid(format!(
                "the namespace file format is not readable by this build (supports {NAMESPACE_FORMAT_VERSION})"
            )));
        }
    }
    Ok(())
}

fn valid_marker(marker: &str) -> bool {
    marker
        .split_once(':')
        .is_some_and(|(domain, hex)| matches!(domain, "p" | "d") && Digest::new(hex).is_ok())
}

/// Copy every named file out of the backup into `copy`, checking each one's
/// digest and length as its bytes are read. Anything the backup holds that the
/// manifest does not name, or names as a file this build does not write, is
/// refused before a byte is copied.
fn copy_verified(backup: &Path, manifest: &Manifest, copy: &Path) -> Result<(), BackupError> {
    let source = backup.join(&manifest.namespace);
    let mut present = BTreeSet::new();
    walk_names(&source, &source, &mut present)?;
    let mut listed = BTreeSet::new();
    for f in &manifest.files {
        if !listed.insert(f.path.as_str()) {
            return Err(BackupError::Invalid(format!(
                "the manifest lists {} twice",
                f.path
            )));
        }
    }
    if let Some(extra) = present.iter().find(|p| !listed.contains(p.as_str())) {
        return Err(BackupError::Invalid(format!(
            "{extra} is in the backup but the manifest does not name it"
        )));
    }
    for f in &manifest.files {
        if !allowed(&f.path) {
            return Err(BackupError::Invalid(format!(
                "{} is not a file this build writes",
                f.path
            )));
        }
        // Committed objects and artifacts keep the store's size limits; the
        // journal grows with history and is bounded by rotation instead.
        let limits = Limits::default();
        let cap = if f.path.starts_with("artifacts/") {
            Some(limits.max_artifact_bytes)
        } else if ObjectPath::parse(&f.path).is_ok() {
            Some(limits.max_object_bytes)
        } else {
            None
        };
        if let Some(cap) = cap.filter(|cap| f.len > *cap) {
            return Err(BackupError::Invalid(format!(
                "{} is {} bytes, over the {cap}-byte limit",
                f.path, f.len
            )));
        }
        let bytes = std::fs::read(source.join(&f.path)).map_err(|e| {
            BackupError::Invalid(format!("{} is missing from the backup: {e}", f.path))
        })?;
        if bytes.len() as u64 != f.len || sha256_hex(&bytes) != f.digest {
            return Err(BackupError::Invalid(format!(
                "{} does not match its manifest digest",
                f.path
            )));
        }
        if let Some(digest) = f.path.strip_prefix("artifacts/") {
            if digest != f.digest {
                return Err(BackupError::Invalid(format!(
                    "artifact {digest} holds bytes with another digest"
                )));
            }
        }
        check_jsonl(&f.path, &bytes)?;
        let target = copy.join(&f.path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_file_synced(&target, &bytes)?;
    }
    Ok(())
}

fn walk_names(root: &Path, dir: &Path, out: &mut BTreeSet<String>) -> Result<(), BackupError> {
    for entry in sorted_entries(dir)? {
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk_names(root, &path, out)?;
        } else if kind.is_file() {
            out.insert(relative(root, &path)?);
        } else {
            return Err(BackupError::Invalid(format!(
                "{} is neither a file nor a directory",
                path.display()
            )));
        }
    }
    Ok(())
}

/// The copy's store must be the namespace the manifest describes, at the
/// position it records, with every head and retained object agreeing with it.
fn verify_store(store: &NamespaceStore, manifest: &Manifest) -> Result<(), BackupError> {
    let mismatch = |what: String| {
        BackupError::Invalid(format!("the copy does not match its manifest: {what}"))
    };
    if store.namespace().as_str() != manifest.namespace {
        return Err(mismatch("namespace".into()));
    }
    if store.lineage_digest() != manifest.lineage {
        return Err(mismatch("lineage".into()));
    }
    if store.head_commit_seq() != manifest.last_commit_seq {
        return Err(mismatch("commit position".into()));
    }
    if store.last_record_digest() != manifest.last_digest {
        return Err(mismatch("journal chain head".into()));
    }
    let files: BTreeMap<&str, &str> = manifest
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.digest.as_str()))
        .collect();
    let snapshot = store.snapshot();
    for path in snapshot.retained_paths() {
        if files.get(path).copied() != snapshot.retained_digest(path) {
            return Err(mismatch(format!(
                "committed object {path} is missing or has another digest"
            )));
        }
    }
    if store.heads() != manifest.heads {
        return Err(mismatch("heads".into()));
    }
    // Every head names a revision file of this copy: the links hold.
    for (key, revision) in &manifest.heads {
        let relative = format!("{key}/revisions/{revision}.jsonl");
        if !files.contains_key(relative.as_str()) {
            return Err(mismatch(format!(
                "head {key} names a revision not in the copy"
            )));
        }
    }
    let artifacts: BTreeSet<&str> = manifest.artifacts.iter().map(String::as_str).collect();
    let on_disk: BTreeSet<&str> = manifest
        .files
        .iter()
        .filter_map(|f| f.path.strip_prefix("artifacts/"))
        .collect();
    if artifacts != on_disk {
        return Err(mismatch("artifact list".into()));
    }
    Ok(())
}

/// Stop unless `administrator` is listed in the destination's administrators file.
fn authorize(context_root: &Path, administrator: &str) -> Result<(), BackupError> {
    let listed =
        std::fs::read_to_string(context_root.join(ADMINISTRATORS_FILE)).unwrap_or_default();
    let allowed = !administrator.is_empty()
        && listed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .any(|l| l == administrator);
    if allowed {
        Ok(())
    } else {
        Err(BackupError::Refused(format!(
            "{administrator:?} is not listed in {}",
            context_root.join(ADMINISTRATORS_FILE).display()
        )))
    }
}

/// Commit the overlay's markers into the staged copy, then let the caller erase
/// what they withdraw. Returns how many markers were new to the copy.
fn apply_overlay(
    store: &NamespaceStore,
    overlay: &PurgeOverlay,
    manifest: &Manifest,
    administrator: &str,
) -> Result<usize, BackupError> {
    if overlay.format_version != OVERLAY_FORMAT_VERSION {
        return Err(BackupError::Invalid(format!(
            "overlay format {} is not readable by this build",
            overlay.format_version
        )));
    }
    if overlay.namespace != manifest.namespace || overlay.lineage != store.lineage_digest() {
        return Err(BackupError::Refused(
            "the overlay belongs to another namespace lineage".into(),
        ));
    }
    if overlay.commit_seq < manifest.last_commit_seq {
        return Err(BackupError::Refused(format!(
            "the overlay is at commit {} but the backup reaches commit {}; take a current overlay",
            overlay.commit_seq, manifest.last_commit_seq
        )));
    }
    if let Some(bad) = overlay.markers.iter().find(|m| !valid_marker(m)) {
        return Err(BackupError::Invalid(format!(
            "{bad:?} is not a purge marker"
        )));
    }
    let have: BTreeSet<String> = store.purge_markers().into_iter().collect();
    let missing: Vec<String> = overlay
        .markers
        .iter()
        .filter(|m| !have.contains(*m))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if missing.is_empty() {
        return Ok(0);
    }
    let digest = sha256_hex(&serde_json::to_vec(&missing).map_err(json_error)?);
    if store.current_epoch() == 0 {
        store.issue_epoch();
    }
    let tx = store.begin()?;
    store.commit(
        tx,
        CommitRequest {
            principal: administrator.to_string(),
            idempotency: Some(IdempotencyKey {
                epoch: store.current_epoch(),
                key: format!("restore-overlay/{digest}"),
            }),
            request_digest: digest,
            purge_markers: missing.clone(),
            events: vec![serde_json::json!({
                "kind": "restore-overlay",
                "commit_seq": overlay.commit_seq,
                "markers": missing.len(),
            })],
            result: serde_json::json!({
                "overlay_commit": overlay.commit_seq,
                "markers": missing.len(),
            }),
            ..CommitRequest::default()
        },
    )?;
    Ok(missing.len())
}

// --- restore -----------------------------------------------------------

/// Restore a backup into `context_root`. Either the namespace becomes readable
/// at `context_root/<namespace>`, with the overlay applied and withdrawn bytes
/// erased, or nothing changes outside the private staging directory.
pub fn restore(req: RestoreRequest<'_>) -> Result<RestoreReport, BackupError> {
    authorize(req.context_root, req.administrator)?;
    let manifest = read_manifest(req.backup, req.seal_key)?;
    if req.salt.len() != 32 || sha256_hex(req.salt) != manifest.lineage {
        return Err(BackupError::Refused(
            "the salt escrow belongs to another namespace lineage".into(),
        ));
    }
    let (dest_parent, activation) = match req.overlay {
        Overlay::Current(_) => (req.context_root.to_path_buf(), Activation::Live),
        Overlay::Restricted => (req.context_root.join(RECOVERY_DIR), Activation::Recovery),
    };
    if dest_parent.join(&manifest.namespace).exists() {
        return Err(BackupError::Refused(format!(
            "{} already exists; restore into an empty context root",
            dest_parent.join(&manifest.namespace).display()
        )));
    }
    let staging_parent = req.context_root.join(STAGING_DIR);
    let stage = staging_parent.join(&manifest.namespace);
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage)?;
    let result = stage_and_activate(&req, &manifest, &stage, &dest_parent, activation);
    // Whatever the outcome, nothing is left in staging: a success moved the copy
    // away, and a failure discards it.
    let _ = std::fs::remove_dir_all(&stage);
    let _ = std::fs::remove_dir(&staging_parent);
    result
}

fn stage_and_activate(
    req: &RestoreRequest<'_>,
    manifest: &Manifest,
    stage: &Path,
    dest_parent: &Path,
    activation: Activation,
) -> Result<RestoreReport, BackupError> {
    let copy = stage.join(&manifest.namespace);
    std::fs::create_dir_all(&copy)?;
    copy_verified(req.backup, manifest, &copy)?;
    if namespace_generation(&copy) != manifest.generation {
        return Err(BackupError::Invalid(
            "the namespace file does not record the manifest's generation".into(),
        ));
    }
    let generation = manifest.generation + 1;
    write_file_synced(
        &copy.join("namespace.jsonl"),
        format!(
            "{}\n",
            serde_json::json!({
                "namespace": manifest.namespace,
                "format_version": NAMESPACE_FORMAT_VERSION,
                "generation": generation,
            })
        )
        .as_bytes(),
    )?;
    write_file_synced(&copy.join("purge.salt"), req.salt)?;
    let namespace = NamespaceId::new(&manifest.namespace)
        .map_err(|e| BackupError::Invalid(format!("the manifest namespace: {e}")))?;
    let store = NamespaceStore::open(stage, &namespace)?;
    verify_store(&store, manifest)?;
    let overlay_markers_applied = match &req.overlay {
        Overlay::Current(overlay) => apply_overlay(&store, overlay, manifest, req.administrator)?,
        Overlay::Restricted => 0,
    };
    let erased = store.erase_withdrawn()?;
    let last_commit_seq = store.head_commit_seq();
    drop(store);
    let target = dest_parent.join(&manifest.namespace);
    if target.exists() {
        return Err(BackupError::Refused(format!(
            "{} appeared while the restore was staged",
            target.display()
        )));
    }
    std::fs::create_dir_all(dest_parent)?;
    std::fs::rename(&copy, &target)?;
    sync_dir(dest_parent)?;
    Ok(RestoreReport {
        namespace: manifest.namespace.clone(),
        activation,
        path: target,
        last_commit_seq,
        generation,
        overlay_markers_applied,
        erased,
    })
}
