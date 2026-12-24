//! The one module that talks to gitoxide (`docs/git-backed-design.md` §3, §14).
//!
//! Every other module reaches git's object database, refs, notes, diffs and
//! revision walks through the functions here. Nothing in this crate spawns the
//! `git` program (§2.4). The surface is deliberately small (§2.4 "Minimal by
//! design"): there is no rebase, amend, reset, checkout of a working copy,
//! force update or history rewrite here, and none may be added.
//!
//! Types: [`ObjectId`] is gitoxide's id type, re-exported so callers never
//! import `gix`. Modes are the octal strings git prints (`100644`, `100755`,
//! `120000`, `160000`, `040000`).

use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::objs::tree::EntryKind;
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
use gix::refs::Target;

use crate::error::SharpError;

/// A git object id. A thin wrapper over the library's id that prints,
/// parses and serializes as hex, so callers never import `gix`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId(gix::ObjectId);

impl ObjectId {
    /// Parse a full hex id.
    pub fn from_hex(hex: &str) -> Result<Self, SharpError> {
        gix::ObjectId::from_hex(hex.as_bytes())
            .map(ObjectId)
            .map_err(|e| SharpError::Usage(format!("bad object id {hex:?}: {e}")))
    }

    /// The full hex form.
    pub fn to_hex(&self) -> String {
        self.0.to_string()
    }
}

impl From<gix::ObjectId> for ObjectId {
    fn from(id: gix::ObjectId) -> Self {
        ObjectId(id)
    }
}

impl std::fmt::Display for ObjectId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ObjectId({})", self.0)
    }
}

impl std::str::FromStr for ObjectId {
    type Err = SharpError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ObjectId::from_hex(s)
    }
}

impl serde::Serialize for ObjectId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> serde::Deserialize<'de> for ObjectId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        ObjectId::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// An open repository. Bare and non-bare both work; Sharp never touches a
/// working copy either way (§2.3).
pub struct Repo {
    inner: gix::Repository,
}

impl Repo {
    /// Every `Repo` is built here. Sharp reads each object under its own id, so
    /// replace refs (`refs/replace/`) are never applied: a copy or a push must
    /// carry the bytes that hash to the id it names (`docs/git-interop.md`).
    fn new(mut inner: gix::Repository) -> Self {
        inner.objects.ignore_replacements = true;
        Repo { inner }
    }
}

/// One entry of a tree listing.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TreeEntry {
    /// Path relative to the listed tree, `/`-separated.
    pub path: String,
    /// Octal mode string as git prints it.
    pub mode: String,
    pub id: ObjectId,
}

/// A name and email, as on a commit.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Signature {
    pub name: String,
    pub email: String,
}

/// A decoded commit.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Commit {
    pub id: ObjectId,
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    /// The whole message, title and body.
    pub message: String,
    /// The first paragraph of the message.
    pub summary: String,
    /// Trailers in message order, as `(key, value)`.
    pub trailers: Vec<(String, String)>,
    pub author: Signature,
    pub committer: Signature,
    /// Author time, seconds since the Unix epoch.
    pub time: i64,
}

/// What happened to one path between two trees.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed { from: String },
}

/// One entry of a tree diff.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DiffChange {
    pub path: String,
    #[serde(flatten)]
    pub kind: ChangeKind,
    pub old_id: Option<ObjectId>,
    pub new_id: Option<ObjectId>,
}

/// One conflicted path of a tree merge (§6.1 "term").
#[derive(Debug, Clone, serde::Serialize)]
pub struct Conflict {
    /// The path on our side (the destination of a rename).
    pub path: String,
    /// The path on their side; equals `path` unless the sides disagree.
    pub theirs_path: String,
    pub base_id: Option<ObjectId>,
    pub ours_id: Option<ObjectId>,
    pub theirs_id: Option<ObjectId>,
    pub base_mode: Option<String>,
    pub ours_mode: Option<String>,
    pub theirs_mode: Option<String>,
    /// The blob the library wrote at `path` in the merged tree, with conflict
    /// markers, when it attempted a content merge.
    pub merged_id: Option<ObjectId>,
    /// `both-modified`, `add-add`, `modify-delete`, `rename-related`,
    /// `submodule`, or `other:<detail>`.
    pub kind: String,
}

/// The result of a tree merge.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MergeOutcome {
    pub tree: ObjectId,
    pub conflicts: Vec<Conflict>,
}

/// One line of a blame.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BlameLine {
    /// 1-based line number in the blamed revision.
    pub line: u32,
    /// 1-based line number in the introducing commit's version of the file.
    pub source_line: u32,
    pub commit: ObjectId,
    pub author: String,
    /// Author time of the introducing commit, seconds since the epoch.
    pub time: i64,
    /// The file's path in the introducing commit when it differs (a rename).
    pub source_path: Option<String>,
}

fn g<E: std::fmt::Display>(e: E) -> SharpError {
    SharpError::Git(e.to_string())
}

fn mode_to_kind(mode: &str) -> Result<EntryKind, SharpError> {
    Ok(match mode.trim_start_matches('0') {
        "100644" => EntryKind::Blob,
        "100755" => EntryKind::BlobExecutable,
        "120000" => EntryKind::Link,
        "160000" => EntryKind::Commit,
        "40000" => EntryKind::Tree,
        other => {
            return Err(SharpError::Usage(format!(
                "unknown tree entry mode {other:?}"
            )))
        }
    })
}

fn mode_string(mode: gix::objs::tree::EntryMode) -> String {
    format!("{:06o}", mode.value())
}

fn full_name(name: &str) -> Result<gix::refs::FullName, SharpError> {
    gix::refs::FullName::try_from(name)
        .map_err(|e| SharpError::Usage(format!("bad ref name {name:?}: {e}")))
}

// ── Repository ──────────────────────────────────────────────────────────────

/// Open the repository at `path`, or discover one from the current directory
/// when `path` is `None`. Bare repositories, `.git` directories and work trees
/// all open.
pub fn open(path: Option<&Path>) -> Result<Repo, SharpError> {
    let inner = match path {
        Some(p) => gix::open(p).map_err(g)?,
        None => gix::discover(".").map_err(g)?,
    };
    Ok(Repo::new(inner))
}

/// Discover the repository that contains `path`, walking up from it the way
/// `open(None)` walks up from the current directory. A directory inside a
/// work tree opens its repository; a path outside any repository is an error.
pub fn discover(path: &Path) -> Result<Repo, SharpError> {
    Ok(Repo::new(gix::discover(path).map_err(g)?))
}

impl Repo {
    /// The `.git` directory (or the bare repository directory).
    pub fn git_dir(&self) -> &Path {
        self.inner.git_dir()
    }

    /// The configuration file every worktree of the repository shares. Git reads `receive.*` from it.
    fn config_path(&self) -> PathBuf {
        self.inner.common_dir().join("config")
    }

    /// The runtime-state directory `<git-dir>/sharp` (§4).
    pub fn sharp_dir(&self) -> PathBuf {
        self.inner.git_dir().join("sharp")
    }

    /// Whether the repository has no working copy at all.
    pub fn is_bare(&self) -> bool {
        self.inner.is_bare()
    }

    // Plan: sharp-forge-compose-candidate (docs/prototypes/forge-prototype-plan.md sections 4.5 and 6)
    // Intent: forecast a merge of pushed branches and leave the pushed repository as it was.
    // Approach: gitoxide's in-memory object store. Every object written through this handle stays in the handle.
    // Status: implemented and untested. Only `forge::preview_candidate` calls it, and no verb does.
    /// The same repository with every later object write kept in memory. Ref updates are not covered.
    pub fn with_objects_in_memory(self) -> Repo {
        Repo::new(self.inner.with_object_memory())
    }
}

// ── Objects ─────────────────────────────────────────────────────────────────

/// Write `bytes` as a blob and return its id.
pub fn write_blob(repo: &Repo, bytes: &[u8]) -> Result<ObjectId, SharpError> {
    Ok(repo.inner.write_blob(bytes).map_err(g)?.detach().into())
}

/// Read a blob's bytes.
pub fn read_blob(repo: &Repo, id: ObjectId) -> Result<Vec<u8>, SharpError> {
    let obj = repo
        .inner
        .try_find_object(id.0)
        .map_err(g)?
        .ok_or_else(|| SharpError::ObjectNotFound(id.to_string()))?;
    if obj.kind != gix::objs::Kind::Blob {
        return Err(SharpError::Git(format!(
            "{id} is a {}, not a blob",
            obj.kind
        )));
    }
    Ok(obj.detach().data)
}

/// The kind of an object: `blob`, `tree`, `commit` or `tag`.
pub fn object_kind(repo: &Repo, id: ObjectId) -> Result<String, SharpError> {
    let header = repo
        .inner
        .try_find_header(id.0)
        .map_err(g)?
        .ok_or_else(|| SharpError::ObjectNotFound(id.to_string()))?;
    Ok(header.kind().to_string())
}

// ── Trees ───────────────────────────────────────────────────────────────────

/// List every leaf (blob, symlink, submodule) under `tree_id`, recursively,
/// sorted by path.
pub fn read_tree(repo: &Repo, tree_id: ObjectId) -> Result<Vec<TreeEntry>, SharpError> {
    let tree = repo.inner.find_tree(tree_id.0).map_err(g)?;
    let mut out: Vec<TreeEntry> = tree
        .traverse()
        .breadthfirst
        .files()
        .map_err(g)?
        .into_iter()
        .filter(|e| !e.mode.is_tree())
        .map(|e| TreeEntry {
            path: e.filepath.to_str_lossy().into_owned(),
            mode: mode_string(e.mode),
            id: e.oid.into(),
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

/// List the direct entries of `tree_id`, trees included, in tree order.
pub fn read_tree_shallow(repo: &Repo, tree_id: ObjectId) -> Result<Vec<TreeEntry>, SharpError> {
    let tree = repo.inner.find_tree(tree_id.0).map_err(g)?;
    let mut out = Vec::new();
    for entry in tree.iter() {
        let entry = entry.map_err(g)?;
        out.push(TreeEntry {
            path: entry.filename().to_str_lossy().into_owned(),
            mode: mode_string(entry.mode()),
            id: entry.object_id().into(),
        });
    }
    Ok(out)
}

/// Look up `path` under `tree_id`. `None` when there is no such entry.
pub fn tree_lookup(
    repo: &Repo,
    tree_id: ObjectId,
    path: &str,
) -> Result<Option<TreeEntry>, SharpError> {
    let tree = repo.inner.find_tree(tree_id.0).map_err(g)?;
    let path = path.trim_matches('/');
    if path.is_empty() {
        return Ok(Some(TreeEntry {
            path: String::new(),
            mode: "040000".to_string(),
            id: tree_id,
        }));
    }
    let entry = tree.lookup_entry(path.split('/')).map_err(g)?;
    Ok(entry.map(|e| TreeEntry {
        path: path.to_string(),
        mode: mode_string(e.mode()),
        id: e.object_id().into(),
    }))
}

/// Build a tree from `base_tree` (or from nothing) by upserting
/// `(path, mode, blob_id)` entries and deleting `deletes`. Intermediate
/// directories are created and directories left empty are dropped. Returns the
/// new tree id. The tree is written to the object database; nothing else moves.
pub fn edit_tree(
    repo: &Repo,
    base_tree: Option<ObjectId>,
    upserts: &[(String, String, ObjectId)],
    deletes: &[String],
) -> Result<ObjectId, SharpError> {
    let base = base_tree
        .map(|t| t.0)
        .unwrap_or_else(|| repo.inner.empty_tree().id().detach());
    let mut editor = repo.inner.edit_tree(base).map_err(g)?;
    for path in deletes {
        editor.remove(path.trim_matches('/')).map_err(g)?;
    }
    for (path, mode, id) in upserts {
        let path = path.trim_matches('/');
        if path.is_empty() {
            return Err(SharpError::Usage("empty path in tree edit".into()));
        }
        editor.upsert(path, mode_to_kind(mode)?, id.0).map_err(g)?;
    }
    Ok(editor.write().map_err(g)?.detach().into())
}

// ── Commits ─────────────────────────────────────────────────────────────────

fn signature_from_env() -> gix::actor::Signature {
    signature_at(gix::date::Time::now_local_or_utc())
}

fn signature_at(time: gix::date::Time) -> gix::actor::Signature {
    let name = std::env::var("SHARP_AUTHOR_NAME").unwrap_or_else(|_| "sharp".to_string());
    let email =
        std::env::var("SHARP_AUTHOR_EMAIL").unwrap_or_else(|_| "sharp@localhost".to_string());
    gix::actor::Signature {
        name: BString::from(name),
        email: BString::from(email),
        time,
    }
}

/// Write a commit object. Author and committer come from
/// `SHARP_AUTHOR_NAME` / `SHARP_AUTHOR_EMAIL`, defaulting to `sharp
/// <sharp@localhost>`. Moves no ref.
pub fn write_commit(
    repo: &Repo,
    tree: ObjectId,
    parents: &[ObjectId],
    message: &str,
) -> Result<ObjectId, SharpError> {
    write_commit_with(repo, tree, parents, message, signature_from_env())
}

/// [`write_commit`] stamped at `seconds` since the Unix epoch, UTC, instead
/// of now. The same inputs give the same commit id.
pub fn write_commit_at(
    repo: &Repo,
    tree: ObjectId,
    parents: &[ObjectId],
    message: &str,
    seconds: i64,
) -> Result<ObjectId, SharpError> {
    let sig = signature_at(gix::date::Time::new(seconds, 0));
    write_commit_with(repo, tree, parents, message, sig)
}

fn write_commit_with(
    repo: &Repo,
    tree: ObjectId,
    parents: &[ObjectId],
    message: &str,
    sig: gix::actor::Signature,
) -> Result<ObjectId, SharpError> {
    let commit = gix::objs::Commit {
        tree: tree.0,
        parents: parents.iter().map(|p| p.0).collect(),
        author: sig.clone(),
        committer: sig,
        encoding: None,
        message: BString::from(message),
        extra_headers: Vec::new(),
    };
    Ok(repo.inner.write_object(&commit).map_err(g)?.detach().into())
}

/// Decode a commit, including its trailers.
pub fn read_commit(repo: &Repo, id: ObjectId) -> Result<Commit, SharpError> {
    let commit = repo.inner.find_commit(id.0).map_err(g)?;
    let decoded = commit.decode().map_err(g)?;
    let message = decoded.message.to_str_lossy().into_owned();
    let msg = decoded.message();
    let summary = msg.title.to_str_lossy().trim().to_string();
    let trailers = msg
        .body
        .map(|b| {
            gix::objs::commit::message::BodyRef::from_bytes(b)
                .trailers()
                .map(|t| {
                    (
                        t.token.to_str_lossy().into_owned(),
                        t.value.to_str_lossy().trim().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let sig = |s: gix::actor::SignatureRef<'_>| Signature {
        name: s.name.to_str_lossy().trim().to_string(),
        email: s.email.to_str_lossy().trim().to_string(),
    };
    let author = decoded.author().map_err(g)?;
    let committer = decoded.committer().map_err(g)?;
    let time = author.time().map(|t| t.seconds).unwrap_or(0);
    Ok(Commit {
        id,
        tree: decoded.tree().into(),
        parents: decoded.parents().map(Into::into).collect(),
        message,
        summary,
        trailers,
        author: sig(author),
        committer: sig(committer),
        time,
    })
}

// ── Refs ────────────────────────────────────────────────────────────────────

/// Resolve a revision spec (`HEAD`, `main`, `refs/heads/x`, `abc123`, `x~2`)
/// to an object id.
pub fn resolve(repo: &Repo, revspec: &str) -> Result<ObjectId, SharpError> {
    repo.inner
        .rev_parse_single(BStr::new(revspec.as_bytes()))
        .map(|id| id.detach().into())
        .map_err(|e| SharpError::RefNotFound(format!("{revspec}: {e}")))
}

/// Resolve a revision spec to the commit it names, peeling tags.
pub fn resolve_commit(repo: &Repo, revspec: &str) -> Result<ObjectId, SharpError> {
    let id = resolve(repo, revspec)?;
    let obj = repo.inner.find_object(id.0).map_err(g)?;
    let commit = obj.peel_to_kind(gix::objs::Kind::Commit).map_err(g)?;
    Ok(commit.id.into())
}

/// The tree of the commit `revspec` names, or the tree itself when it names one.
pub fn resolve_tree(repo: &Repo, revspec: &str) -> Result<ObjectId, SharpError> {
    let id = resolve(repo, revspec)?;
    let obj = repo.inner.find_object(id.0).map_err(g)?;
    Ok(obj.peel_to_tree().map_err(g)?.id.into())
}

/// The peeled target of a ref, or `None` when the ref does not exist.
pub fn ref_target(repo: &Repo, refname: &str) -> Result<Option<ObjectId>, SharpError> {
    match repo.inner.try_find_reference(refname).map_err(g)? {
        Some(r) => Ok(Some(r.into_fully_peeled_id().map_err(g)?.detach().into())),
        None => Ok(None),
    }
}

/// The object a ref holds, following symbolic refs but not peeling tag
/// objects, so an annotated tag keeps its tag object. Transport uses this so
/// a clone, fetch or push carries the tag object the way git does. `None`
/// when the ref does not exist.
pub fn ref_target_direct(repo: &Repo, refname: &str) -> Result<Option<ObjectId>, SharpError> {
    let mut name = refname.to_string();
    for _ in 0..16 {
        let Some(r) = repo.inner.try_find_reference(name.as_str()).map_err(g)? else {
            return Ok(None);
        };
        match r.target() {
            gix::refs::TargetRef::Object(id) => return Ok(Some(ObjectId(id.to_owned()))),
            gix::refs::TargetRef::Symbolic(n) => name = n.as_bstr().to_str_lossy().into_owned(),
        }
    }
    Err(SharpError::Git(format!(
        "{refname}: symbolic ref chain is too deep"
    )))
}

/// Move `refname` to `new` only if it currently holds `expected` (`None`:
/// the ref must not exist). One ref transaction with a reflog line
/// `sharp: <log>`. On mismatch returns [`SharpError::RefCasFailed`] carrying
/// the observed value.
pub fn update_ref_cas(
    repo: &Repo,
    refname: &str,
    new: ObjectId,
    expected: Option<ObjectId>,
    log: &str,
) -> Result<(), SharpError> {
    let name = full_name(refname)?;
    let previous = match expected {
        Some(id) => PreviousValue::MustExistAndMatch(Target::Object(id.0)),
        None => PreviousValue::MustNotExist,
    };
    let edit = RefEdit {
        change: Change::Update {
            log: LogChange {
                mode: RefLog::AndReference,
                force_create_reflog: true,
                message: BString::from(format!("sharp: {log}")),
            },
            expected: previous,
            new: Target::Object(new.0),
        },
        name,
        deref: false,
    };
    match repo.inner.edit_reference(edit) {
        Ok(edits) => {
            // The library accepts "must not exist" when the ref already
            // holds `new`, and hands back the value it saw under the lock.
            // That is not a move, so a caller expecting absence lost the
            // swap: without this, two processes creating one ref both log
            // a move and the operation log (§8.1) holds one move twice.
            let already_held = expected.is_none()
                && edits.iter().any(|e| {
                    matches!(
                        &e.change,
                        Change::Update {
                            expected: PreviousValue::MustExistAndMatch(_),
                            ..
                        }
                    )
                });
            if already_held {
                return Err(SharpError::RefCasFailed {
                    ref_name: refname.to_string(),
                    expected: "<absent>".into(),
                    observed: new.to_string(),
                });
            }
            Ok(())
        }
        Err(e) => Err(cas_error(repo, refname, expected, e)),
    }
}

/// Delete `refname` only if it currently holds `expected`.
pub fn delete_ref_cas(repo: &Repo, refname: &str, expected: ObjectId) -> Result<(), SharpError> {
    let name = full_name(refname)?;
    let edit = RefEdit {
        change: Change::Delete {
            expected: PreviousValue::MustExistAndMatch(Target::Object(expected.0)),
            log: RefLog::AndReference,
        },
        name,
        deref: false,
    };
    match repo.inner.edit_reference(edit) {
        Ok(_) => Ok(()),
        Err(e) => Err(cas_error(repo, refname, Some(expected), e)),
    }
}

/// One ref change inside a multi-ref transaction (§8.1 `undo`). `expected`
/// of `None` requires the ref to be absent; `new` of `None` deletes it.
#[derive(Debug, Clone)]
pub struct RefChange {
    pub name: String,
    pub expected: Option<ObjectId>,
    pub new: Option<ObjectId>,
}

/// Apply every change in one ref transaction: each ref is locked and checked
/// against its expected value, then all are written, or none is. A ref may
/// appear once. On a mismatch returns [`SharpError::RefCasFailed`] naming the
/// first ref whose current value differs from what was expected.
pub fn update_refs_cas(repo: &Repo, changes: &[RefChange], log: &str) -> Result<(), SharpError> {
    let mut edits = Vec::with_capacity(changes.len());
    for c in changes {
        let expected = match c.expected {
            Some(id) => PreviousValue::MustExistAndMatch(Target::Object(id.0)),
            None => PreviousValue::MustNotExist,
        };
        let change = match c.new {
            Some(id) => Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: true,
                    message: BString::from(format!("sharp: {log}")),
                },
                expected,
                new: Target::Object(id.0),
            },
            None => Change::Delete {
                expected,
                log: RefLog::AndReference,
            },
        };
        edits.push(RefEdit {
            change,
            name: full_name(&c.name)?,
            deref: false,
        });
    }
    match repo.inner.edit_references(edits) {
        Ok(_) => Ok(()),
        Err(e) => {
            for c in changes {
                let observed = ref_target(repo, &c.name).ok().flatten();
                if observed != c.expected {
                    return Err(cas_error(repo, &c.name, c.expected, &e));
                }
            }
            Err(g(e))
        }
    }
}

fn cas_error<E: std::fmt::Display>(
    repo: &Repo,
    refname: &str,
    expected: Option<ObjectId>,
    e: E,
) -> SharpError {
    let observed = ref_target(repo, refname).ok().flatten();
    if observed != expected {
        SharpError::RefCasFailed {
            ref_name: refname.to_string(),
            expected: expected
                .map(|i| i.to_string())
                .unwrap_or_else(|| "<absent>".into()),
            observed: observed
                .map(|i| i.to_string())
                .unwrap_or_else(|| "<absent>".into()),
        }
    } else {
        g(e)
    }
}

/// Every ref whose full name starts with `prefix`, with its peeled target,
/// sorted by name.
pub fn list_refs(repo: &Repo, prefix: &str) -> Result<Vec<(String, ObjectId)>, SharpError> {
    let platform = repo.inner.references().map_err(g)?;
    let mut out = Vec::new();
    for r in platform.all().map_err(g)? {
        let mut r = r.map_err(g)?;
        let name = r.name().as_bstr().to_str_lossy().into_owned();
        if !name.starts_with(prefix) {
            continue;
        }
        let id = r.peel_to_id().map_err(g)?.detach().into();
        out.push((name, id));
    }
    out.sort();
    Ok(out)
}

/// Like [`list_refs`] but each ref's own target: a tag ref holding an
/// annotated tag reports the tag object, not the commit under it.
pub fn list_refs_direct(repo: &Repo, prefix: &str) -> Result<Vec<(String, ObjectId)>, SharpError> {
    let mut out = Vec::new();
    for (name, _) in list_refs(repo, prefix)? {
        if let Some(id) = ref_target_direct(repo, &name)? {
            out.push((name, id));
        }
    }
    Ok(out)
}

// ── Notes ───────────────────────────────────────────────────────────────────
//
// A notes ref points at a commit whose tree is keyed by the annotated object's
// hex id. Sharp writes a 2-character fanout (`ab/cdef...`) and reads any mix
// of flat and fanned-out layouts, which is what git's own reader accepts.

fn notes_ref_name(notes_ref: &str) -> String {
    if notes_ref.starts_with("refs/") {
        notes_ref.to_string()
    } else {
        format!("refs/notes/{notes_ref}")
    }
}

fn note_fanout_path(object: ObjectId) -> String {
    let hex = object.to_string();
    format!("{}/{}", &hex[..2], &hex[2..])
}

fn note_lookup(
    repo: &Repo,
    tree_id: ObjectId,
    hex: &str,
) -> Result<Option<(String, ObjectId)>, SharpError> {
    // Returns the path inside the notes tree and the blob id.
    let mut tree = repo.inner.find_tree(tree_id.0).map_err(g)?;
    let mut rest = hex;
    let mut prefix = String::new();
    loop {
        let decoded = tree.decode().map_err(g)?;
        let mut leaf = None;
        let mut sub = None;
        for e in decoded.entries.iter() {
            let name = e.filename.to_str_lossy();
            if name == rest && e.mode.is_blob() {
                leaf = Some(ObjectId(e.oid.to_owned()));
            } else if rest.len() > 2 && name == rest[..2] && e.mode.is_tree() {
                sub = Some(e.oid.to_owned());
            }
        }
        if let Some(id) = leaf {
            return Ok(Some((format!("{prefix}{rest}"), id)));
        }
        match sub {
            Some(id) => {
                prefix.push_str(&rest[..2]);
                prefix.push('/');
                rest = &rest[2..];
                tree = repo.inner.find_tree(id).map_err(g)?;
            }
            None => return Ok(None),
        }
    }
}

/// Read the note attached to `object` under `notes_ref` (`refs/notes/<name>`
/// or just `<name>`).
pub fn notes_get(
    repo: &Repo,
    notes_ref: &str,
    object: ObjectId,
) -> Result<Option<Vec<u8>>, SharpError> {
    let name = notes_ref_name(notes_ref);
    let Some(tip) = ref_target(repo, &name)? else {
        return Ok(None);
    };
    let tree = read_commit(repo, tip)?.tree;
    match note_lookup(repo, tree, &object.to_string())? {
        Some((_, blob)) => Ok(Some(read_blob(repo, blob)?)),
        None => Ok(None),
    }
}

/// Attach `bytes` to `object` under `notes_ref`, replacing any existing note.
/// One commit per write, compare-and-swapped on the notes ref with retries.
pub fn notes_set(
    repo: &Repo,
    notes_ref: &str,
    object: ObjectId,
    bytes: &[u8],
) -> Result<(), SharpError> {
    notes_update(repo, notes_ref, object, |_| Ok(Some(bytes.to_vec()))).map(|_| ())
}

/// [`notes_set`] with the text made from the note that is there: its blob id and its bytes. `None` from `text`
/// writes nothing. The look and the write are one compare-and-swap, so `text` runs again when another writer
/// comes between. The note it replaces stays in the history of the notes ref. Returns whether it wrote.
pub fn notes_update(
    repo: &Repo,
    notes_ref: &str,
    object: ObjectId,
    text: impl Fn(Option<(ObjectId, &[u8])>) -> Result<Option<Vec<u8>>, SharpError>,
) -> Result<bool, SharpError> {
    let name = notes_ref_name(notes_ref);
    let hex = object.to_string();
    let new_path = note_fanout_path(object);
    let mut last_err = None;
    for _ in 0..8 {
        let tip = ref_target(repo, &name)?;
        let base_tree = match tip {
            Some(t) => Some(read_commit(repo, t)?.tree),
            None => None,
        };
        let mut deletes = Vec::new();
        let there = match base_tree {
            Some(t) => note_lookup(repo, t, &hex)?,
            None => None,
        };
        let bytes = match there {
            Some((old_path, old)) => {
                if old_path != new_path {
                    deletes.push(old_path);
                }
                text(Some((old, &read_blob(repo, old)?)))?
            }
            None => text(None)?,
        };
        let Some(bytes) = bytes else {
            return Ok(false);
        };
        let blob = write_blob(repo, &bytes)?;
        let tree = edit_tree(
            repo,
            base_tree,
            &[(new_path.clone(), "100644".into(), blob)],
            &deletes,
        )?;
        let parents: Vec<ObjectId> = tip.into_iter().collect();
        let commit = write_commit(
            repo,
            tree,
            &parents,
            &format!("Notes added by 'sharp' for {hex}\n"),
        )?;
        match update_ref_cas(repo, &name, commit, tip, &format!("notes add {hex}")) {
            Ok(()) => return Ok(true),
            Err(e @ SharpError::RefCasFailed { .. }) => last_err = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| SharpError::Git("notes_set: no attempt made".into())))
}

// ── Diff ────────────────────────────────────────────────────────────────────

/// The changes that turn tree `a` into tree `b`, with rename detection, sorted
/// by path. Directory entries are not reported, only leaves.
pub fn diff_trees(repo: &Repo, a: ObjectId, b: ObjectId) -> Result<Vec<DiffChange>, SharpError> {
    let ta = repo.inner.find_tree(a.0).map_err(g)?;
    let tb = repo.inner.find_tree(b.0).map_err(g)?;
    let mut platform = ta.changes().map_err(g)?;
    platform.options(|o| {
        o.track_path();
        o.track_rewrites(Some(gix::diff::Rewrites::default()));
    });
    let mut out = Vec::new();
    platform
        .for_each_to_obtain_tree(&tb, |change| {
            use gix::object::tree::diff::Change as C;
            let item = match change {
                C::Addition {
                    location,
                    entry_mode,
                    id,
                    ..
                } => (!entry_mode.is_tree()).then(|| DiffChange {
                    path: location.to_str_lossy().into_owned(),
                    kind: ChangeKind::Added,
                    old_id: None,
                    new_id: Some(id.detach().into()),
                }),
                C::Deletion {
                    location,
                    entry_mode,
                    id,
                    ..
                } => (!entry_mode.is_tree()).then(|| DiffChange {
                    path: location.to_str_lossy().into_owned(),
                    kind: ChangeKind::Deleted,
                    old_id: Some(id.detach().into()),
                    new_id: None,
                }),
                C::Modification {
                    location,
                    previous_id,
                    id,
                    entry_mode,
                    ..
                } => (!entry_mode.is_tree()).then(|| DiffChange {
                    path: location.to_str_lossy().into_owned(),
                    kind: ChangeKind::Modified,
                    old_id: Some(previous_id.detach().into()),
                    new_id: Some(id.detach().into()),
                }),
                C::Rewrite {
                    source_location,
                    source_id,
                    location,
                    id,
                    copy,
                    entry_mode,
                    ..
                } => (!entry_mode.is_tree()).then(|| {
                    if copy {
                        DiffChange {
                            path: location.to_str_lossy().into_owned(),
                            kind: ChangeKind::Added,
                            old_id: None,
                            new_id: Some(id.detach().into()),
                        }
                    } else {
                        DiffChange {
                            path: location.to_str_lossy().into_owned(),
                            kind: ChangeKind::Renamed {
                                from: source_location.to_str_lossy().into_owned(),
                            },
                            old_id: Some(source_id.detach().into()),
                            new_id: Some(id.detach().into()),
                        }
                    }
                }),
            };
            if let Some(item) = item {
                out.push(item);
            }
            Ok(gix::object::tree::diff::Action::Continue(()))
        })
        .map_err(g)?;
    out.sort_by(|x, y| x.path.cmp(&y.path));
    Ok(out)
}

// ── Revision walking ────────────────────────────────────────────────────────

/// Every commit reachable from `tips` and not from `exclude`, in topological
/// order, newest first: a commit always precedes its parents, and among
/// commits with no unlisted children the newest commit time comes first.
pub fn rev_walk(
    repo: &Repo,
    tips: &[ObjectId],
    exclude: &[ObjectId],
) -> Result<Vec<ObjectId>, SharpError> {
    let walk = repo
        .inner
        .rev_walk(tips.iter().map(|t| t.0))
        .with_hidden(exclude.iter().map(|t| t.0))
        .sorting(gix::revision::walk::Sorting::ByCommitTime(
            gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
        ))
        .all()
        .map_err(g)?;
    let mut parents: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
    let mut time: HashMap<ObjectId, i64> = HashMap::new();
    for info in walk {
        let info = info.map_err(g)?;
        let id: ObjectId = info.id().detach().into();
        time.insert(id, info.commit_time());
        parents.insert(id, info.parent_ids().map(|p| p.detach().into()).collect());
    }
    let in_set: HashSet<ObjectId> = parents.keys().copied().collect();
    let mut pending_children: HashMap<ObjectId, usize> = HashMap::new();
    for ps in parents.values() {
        for p in ps {
            if in_set.contains(p) {
                *pending_children.entry(*p).or_insert(0) += 1;
            }
        }
    }
    let mut ready: BinaryHeap<(i64, ObjectId)> = in_set
        .iter()
        .filter(|id| pending_children.get(*id).copied().unwrap_or(0) == 0)
        .map(|id| (time[id], *id))
        .collect();
    let mut out = Vec::with_capacity(in_set.len());
    while let Some((_, id)) = ready.pop() {
        out.push(id);
        for p in &parents[&id] {
            if let Some(n) = pending_children.get_mut(p) {
                *n -= 1;
                if *n == 0 {
                    ready.push((time[p], *p));
                }
            }
        }
    }
    Ok(out)
}

/// The best common ancestor of `a` and `b`, or `None` when they share none.
pub fn merge_base(repo: &Repo, a: ObjectId, b: ObjectId) -> Result<Option<ObjectId>, SharpError> {
    Ok(repo
        .inner
        .merge_base(a.0, b.0)
        .map_err(g)?
        .map(|id| id.detach().into()))
}

// ── Scratch checkout (§7: the only tree that touches disk) ──────────────────

/// Extract `tree_id` into `dir`, creating it. Symlinks are written as plain
/// files holding their target, so no entry can point outside `dir`, and the
/// library rejects `..` and `.git` components.
pub fn checkout_tree(repo: &Repo, tree_id: ObjectId, dir: &Path) -> Result<(), SharpError> {
    std::fs::create_dir_all(dir)?;
    let mut index = repo.inner.index_from_tree(&tree_id.0).map_err(g)?;
    let mut opts = repo
        .inner
        .checkout_options(gix::worktree::stack::state::attributes::Source::IdMapping)
        .map_err(g)?;
    opts.destination_is_initially_empty = true;
    opts.overwrite_existing = false;
    opts.keep_going = false;
    opts.fs.symlink = false;
    let objects = repo.inner.objects.clone().into_arc().map_err(g)?;
    let outcome = gix::worktree::state::checkout(
        &mut index,
        dir,
        objects,
        &gix::progress::Discard,
        &gix::progress::Discard,
        &AtomicBool::new(false),
        opts,
    )
    .map_err(g)?;
    if let Some(err) = outcome.errors.first() {
        return Err(SharpError::Git(format!(
            "checkout of {}: {}",
            err.path, err.error
        )));
    }
    if let Some(c) = outcome.collisions.first() {
        return Err(SharpError::Git(format!(
            "checkout collision at {}: {:?}",
            c.path, c.error_kind
        )));
    }
    Ok(())
}

// ── Blob diff ───────────────────────────────────────────────────────────────

/// Whether a blob looks binary to git: a NUL byte in the first 8000 bytes.
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8000)].contains(&0)
}

/// Renders hunks the way `git diff` prints them: `@@ -a[,n] +b[,m] @@`,
/// a `0` start for an empty side, and the no-newline marker.
struct GitHunks(String);

impl gix::diff::blob::unified_diff::ConsumeHunk for GitHunks {
    type Out = String;

    fn consume_hunk(
        &mut self,
        header: gix::diff::blob::unified_diff::HunkHeader,
        lines: &[(gix::diff::blob::unified_diff::DiffLineKind, &[u8])],
    ) -> std::io::Result<()> {
        use std::fmt::Write as _;
        // The library's start is the 1-based first line of the hunk. For an
        // empty range git prints the line before it (`-3,0` for an insertion
        // after line 3, `-0,0` at the top of an empty file).
        let range = |start: u32, len: u32| match len {
            0 => format!("{},0", start.saturating_sub(1)),
            1 => start.to_string(),
            n => format!("{start},{n}"),
        };
        let _ = writeln!(
            self.0,
            "@@ -{} +{} @@",
            range(header.before_hunk_start, header.before_hunk_len),
            range(header.after_hunk_start, header.after_hunk_len)
        );
        for (kind, line) in lines {
            self.0.push(kind.to_prefix());
            self.0.push_str(&line.to_str_lossy());
            if !line.ends_with(b"\n") {
                self.0.push_str("\n\\ No newline at end of file\n");
            }
        }
        Ok(())
    }

    fn finish(self) -> String {
        self.0
    }
}

/// A unified patch (`@@` hunks only, no `---`/`+++` header) turning `old`
/// into `new`, with `context` lines around each hunk, using the repository's
/// configured diff algorithm and git's hunk header format. `None` when either
/// side is binary. A missing side is the empty file.
pub fn diff_blobs_unified(
    repo: &Repo,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    context: u32,
) -> Result<Option<String>, SharpError> {
    use gix::diff::blob::unified_diff::ContextSize;
    use gix::diff::blob::{
        diff_with_slider_heuristics, sources::byte_lines, InternedInput, UnifiedDiff,
    };
    let old_bytes = match old {
        Some(id) => read_blob(repo, id)?,
        None => Vec::new(),
    };
    let new_bytes = match new {
        Some(id) => read_blob(repo, id)?,
        None => Vec::new(),
    };
    if is_binary(&old_bytes) || is_binary(&new_bytes) {
        return Ok(None);
    }
    let algorithm = repo.inner.diff_algorithm().map_err(g)?;
    let input = InternedInput::new(byte_lines(&old_bytes), byte_lines(&new_bytes));
    let diff = diff_with_slider_heuristics(algorithm, &input);
    let out = UnifiedDiff::new(
        &diff,
        &input,
        GitHunks(String::new()),
        ContextSize::symmetrical(context),
    )
    .consume()
    .map_err(g)?;
    Ok(Some(out))
}

/// The id of the empty tree. Nothing is written; the library serves it
/// without an object on disk.
pub fn empty_tree(repo: &Repo) -> ObjectId {
    repo.inner.empty_tree().id().detach().into()
}

// ── Merge ───────────────────────────────────────────────────────────────────

fn change_location(c: &gix::diff::tree_with_rewrites::Change) -> String {
    use gix::diff::tree_with_rewrites::Change as C;
    match c {
        C::Addition { location, .. }
        | C::Deletion { location, .. }
        | C::Modification { location, .. }
        | C::Rewrite { location, .. } => location.to_str_lossy().into_owned(),
    }
}

/// One side of a conflict as an index entry: the mode and object id git would stage.
#[derive(Clone, Copy)]
struct SideEntry {
    mode: gix::objs::tree::EntryMode,
    id: gix::hash::ObjectId,
}

/// The base, ours and theirs entries of a conflict, in the order of `changes_in_resolution`.
/// gix-merge 0.24 dropped `Conflict::entries`, so they are read from the two changes. The base
/// is the state before either change. A side that deleted the path has no entry.
fn conflict_entries(c: &gix::merge::tree::Conflict) -> [Option<SideEntry>; 3] {
    use gix::diff::tree_with_rewrites::Change as C;
    let before = |x: &C| match x {
        C::Addition { .. } => None,
        C::Deletion { entry_mode, id, .. } => Some(SideEntry {
            mode: *entry_mode,
            id: *id,
        }),
        C::Modification {
            previous_entry_mode,
            previous_id,
            ..
        } => Some(SideEntry {
            mode: *previous_entry_mode,
            id: *previous_id,
        }),
        C::Rewrite {
            source_entry_mode,
            source_id,
            ..
        } => Some(SideEntry {
            mode: *source_entry_mode,
            id: *source_id,
        }),
    };
    let after = |x: &C| match x {
        C::Deletion { .. } => None,
        C::Addition { entry_mode, id, .. }
        | C::Modification { entry_mode, id, .. }
        | C::Rewrite { entry_mode, id, .. } => Some(SideEntry {
            mode: *entry_mode,
            id: *id,
        }),
    };
    let (ours, theirs) = c.changes_in_resolution();
    [
        before(ours).or_else(|| before(theirs)),
        after(ours),
        after(theirs),
    ]
}

fn conflict_kind(c: &gix::merge::tree::Conflict) -> String {
    use gix::diff::tree_with_rewrites::Change as C;
    use gix::merge::tree::{Resolution, ResolutionFailure as F};
    let (ours, theirs) = c.changes_in_resolution();
    let is_rename = |x: &C| matches!(x, C::Rewrite { .. });
    let both_added = matches!(ours, C::Addition { .. }) && matches!(theirs, C::Addition { .. });
    match &c.resolution {
        Ok(Resolution::OursModifiedTheirsModifiedThenBlobContentMerge { .. })
        | Ok(Resolution::OursModifiedTheirsModifiedThenAncestor)
        | Err(F::ModeConflict { .. })
        | Err(F::DistinctTypes { .. }) => {
            if both_added {
                "add-add".into()
            } else if is_rename(ours) || is_rename(theirs) {
                "rename-related".into()
            } else {
                "both-modified".into()
            }
        }
        Ok(Resolution::OursModifiedTheirsRenamedAndChangedThenRename { .. })
        | Ok(Resolution::SourceLocationAffectedByRename { .. })
        | Err(F::OursRenamedTheirsRenamedToSameLocation)
        | Err(F::OursRenamedTheirsRenamedDifferently { .. })
        | Err(F::OursModifiedTheirsRenamedTypeMismatch)
        | Err(F::OursDeletedTheirsRenamed)
        | Err(F::OursModifiedTheirsDirectoryThenOursRenamed { .. })
        | Err(F::OursDirectoryTheirsNonDirectoryTheirsRenamed { .. })
        | Err(F::DirectoryRename { .. })
        | Err(F::DirectoryRenameSplit { .. })
        | Err(F::DirectoryRenameBlocked { .. })
        | Err(F::DirectoryRenameCollision { .. }) => "rename-related".into(),
        Err(F::OursModifiedTheirsDeleted) => "modify-delete".into(),
        Err(F::OursAddedTheirsAddedTypeMismatch { .. }) => "add-add".into(),
        Err(F::SubmoduleMerge) | Err(F::SubmoduleAddAdd) => "submodule".into(),
        Ok(Resolution::Forced(f)) => format!("forced:{f:?}"),
        Err(F::Unknown) => "unknown".into(),
    }
}

/// Three-way merge of `ours` and `theirs` over `base` (the empty tree when
/// `None`) without a working copy. Returns the merged tree and every path git
/// would still consider conflicted (§6). Where the library produced a merged
/// blob with conflict markers, the returned tree holds it at the conflicted
/// path and [`Conflict::merged_id`] names it; callers replace those entries.
/// A modify/delete keeps the modified side in the tree. Rename detection is
/// on, so an edit on one side of a file renamed on the other merges clean at
/// the new path and is not listed.
pub fn merge_trees(
    repo: &Repo,
    base: Option<ObjectId>,
    ours: ObjectId,
    theirs: ObjectId,
) -> Result<MergeOutcome, SharpError> {
    use gix::merge::tree::TreatAsUnresolved;
    let ancestor = base
        .map(|t| t.0)
        .unwrap_or_else(|| repo.inner.empty_tree().id().detach());
    let labels = gix::merge::blob::builtin_driver::text::Labels {
        ancestor: Some(BStr::new(b"base")),
        current: Some(BStr::new(b"ours")),
        other: Some(BStr::new(b"theirs")),
    };
    let options = repo.inner.tree_merge_options().map_err(g)?;
    let mut outcome = repo
        .inner
        .merge_trees(ancestor, ours.0, theirs.0, labels, options)
        .map_err(g)?;
    let tree: ObjectId = outcome.tree.write().map_err(g)?.detach().into();
    let how = TreatAsUnresolved::git();
    let mut conflicts = Vec::new();
    for c in outcome.conflicts.iter().filter(|c| c.is_unresolved(how)) {
        let (ours_change, theirs_change) = c.changes_in_resolution();
        let path = change_location(ours_change);
        let [base_e, ours_e, theirs_e] = conflict_entries(c);
        let merged_id = c.content_merge().map(|m| ObjectId(m.merged_blob_id));
        conflicts.push(Conflict {
            path,
            theirs_path: change_location(theirs_change),
            base_id: base_e.map(|e| ObjectId(e.id)),
            ours_id: ours_e.map(|e| ObjectId(e.id)),
            theirs_id: theirs_e.map(|e| ObjectId(e.id)),
            base_mode: base_e.map(|e| mode_string(e.mode)),
            ours_mode: ours_e.map(|e| mode_string(e.mode)),
            theirs_mode: theirs_e.map(|e| mode_string(e.mode)),
            merged_id,
            kind: conflict_kind(c),
        });
    }
    conflicts.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(MergeOutcome { tree, conflicts })
}

// ── Blame ───────────────────────────────────────────────────────────────────

/// Line attribution of `path` at `commit`, one entry per line in order, with
/// whole-file renames followed. The author is the introducing commit's author
/// name.
pub fn blame(repo: &Repo, commit: ObjectId, path: &str) -> Result<Vec<BlameLine>, SharpError> {
    let path = path.trim_matches('/');
    let options = gix::repository::blame_file::Options {
        rewrites: Some(gix::diff::Rewrites::default()),
        ..Default::default()
    };
    let outcome = repo
        .inner
        .blame_file(BStr::new(path.as_bytes()), commit.0, options)
        .map_err(g)?;
    let mut authors: HashMap<ObjectId, (String, i64)> = HashMap::new();
    let mut out = Vec::new();
    for entry in &outcome.entries {
        let id: ObjectId = entry.commit_id.into();
        if let std::collections::hash_map::Entry::Vacant(slot) = authors.entry(id) {
            let c = read_commit(repo, id)?;
            slot.insert((c.author.name, c.time));
        }
        let (author, time) = &authors[&id];
        let source_path = entry
            .source_file_name
            .as_ref()
            .map(|p| p.to_str_lossy().into_owned());
        for (i, line) in entry.range_in_blamed_file().enumerate() {
            out.push(BlameLine {
                line: line as u32 + 1,
                source_line: entry.start_in_source_file + i as u32 + 1,
                commit: id,
                author: author.clone(),
                time: *time,
                source_path: source_path.clone(),
            });
        }
    }
    out.sort_by_key(|l| l.line);
    Ok(out)
}

// ── Small helpers other modules share ───────────────────────────────────────

/// Group `(path, ...)` pairs by their first path component. Used by the
/// monorepo projection (§11) and by footprints.
pub fn group_by_top_level<'a, T>(
    items: impl IntoIterator<Item = (&'a str, T)>,
) -> BTreeMap<String, Vec<(&'a str, T)>> {
    let mut out: BTreeMap<String, Vec<(&'a str, T)>> = BTreeMap::new();
    for (path, item) in items {
        let top = path.split('/').next().unwrap_or("").to_string();
        out.entry(top).or_default().push((path, item));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_repo() -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().unwrap();
        gix::init_bare(dir.path().join("r.git")).unwrap();
        let repo = open(Some(&dir.path().join("r.git"))).unwrap();
        (dir, repo)
    }

    #[test]
    fn blob_tree_commit_roundtrip() {
        let (_d, repo) = temp_repo();
        let b = write_blob(&repo, b"hello\n").unwrap();
        assert_eq!(read_blob(&repo, b).unwrap(), b"hello\n");
        assert_eq!(object_kind(&repo, b).unwrap(), "blob");
        let t = edit_tree(
            &repo,
            None,
            &[
                ("a/b/c.txt".into(), "100644".into(), b),
                ("top.txt".into(), "100755".into(), b),
            ],
            &[],
        )
        .unwrap();
        let entries = read_tree(&repo, t).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, "a/b/c.txt");
        assert_eq!(entries[1].mode, "100755");
        let shallow = read_tree_shallow(&repo, t).unwrap();
        assert_eq!(shallow[0].path, "a");
        assert_eq!(shallow[0].mode, "040000");
        // Removing the only file under a/b drops the empty directories.
        let t2 = edit_tree(&repo, Some(t), &[], &["a/b/c.txt".into()]).unwrap();
        let shallow2 = read_tree_shallow(&repo, t2).unwrap();
        assert_eq!(shallow2.len(), 1);
        assert_eq!(shallow2[0].path, "top.txt");

        let c = write_commit(&repo, t, &[], "title\n\nChange: abc\nAgent: me\n").unwrap();
        let commit = read_commit(&repo, c).unwrap();
        assert_eq!(commit.tree, t);
        assert_eq!(commit.summary, "title");
        assert_eq!(
            commit.trailers,
            vec![
                ("Change".into(), "abc".into()),
                ("Agent".into(), "me".into())
            ]
        );

        let diff = diff_trees(&repo, t2, t).unwrap();
        assert_eq!(diff.len(), 1);
        assert_eq!(diff[0].kind, ChangeKind::Added);
        assert_eq!(diff[0].path, "a/b/c.txt");
    }

    #[test]
    fn refs_cas_and_notes() {
        let (_d, repo) = temp_repo();
        let t = edit_tree(&repo, None, &[], &[]).unwrap();
        let c1 = write_commit(&repo, t, &[], "one\n").unwrap();
        let c2 = write_commit(&repo, t, &[c1], "two\n").unwrap();
        update_ref_cas(&repo, "refs/heads/main", c1, None, "create").unwrap();
        assert_eq!(ref_target(&repo, "refs/heads/main").unwrap(), Some(c1));
        let err = update_ref_cas(&repo, "refs/heads/main", c2, None, "wrong").unwrap_err();
        assert!(matches!(err, SharpError::RefCasFailed { .. }), "{err}");
        // Creating a ref that already holds the same value is a lost swap,
        // not a move, even though the library accepts it.
        let err = update_ref_cas(&repo, "refs/heads/main", c1, None, "again").unwrap_err();
        assert!(matches!(err, SharpError::RefCasFailed { .. }), "{err}");
        let err = update_ref_cas(&repo, "refs/heads/main", c2, Some(c2), "wrong").unwrap_err();
        assert!(matches!(err, SharpError::RefCasFailed { .. }), "{err}");
        update_ref_cas(&repo, "refs/heads/main", c2, Some(c1), "advance").unwrap();
        assert_eq!(resolve(&repo, "main").unwrap(), c2);
        assert_eq!(resolve(&repo, "main~1").unwrap(), c1);
        assert_eq!(
            list_refs(&repo, "refs/heads/").unwrap(),
            vec![("refs/heads/main".to_string(), c2)]
        );
        assert_eq!(rev_walk(&repo, &[c2], &[]).unwrap(), vec![c2, c1]);
        assert_eq!(rev_walk(&repo, &[c2], &[c1]).unwrap(), vec![c2]);
        assert_eq!(merge_base(&repo, c1, c2).unwrap(), Some(c1));

        assert!(notes_get(&repo, "sharp/footprint", c1).unwrap().is_none());
        notes_set(&repo, "sharp/footprint", c1, b"{\"a\":1}").unwrap();
        notes_set(&repo, "sharp/footprint", c2, b"{\"b\":2}").unwrap();
        notes_set(&repo, "sharp/footprint", c1, b"{\"a\":3}").unwrap();
        assert_eq!(
            notes_get(&repo, "sharp/footprint", c1).unwrap().unwrap(),
            b"{\"a\":3}"
        );
        assert_eq!(
            notes_get(&repo, "refs/notes/sharp/footprint", c2)
                .unwrap()
                .unwrap(),
            b"{\"b\":2}"
        );
        let tip = ref_target(&repo, "refs/notes/sharp/footprint")
            .unwrap()
            .unwrap();
        assert_eq!(rev_walk(&repo, &[tip], &[]).unwrap().len(), 3);

        delete_ref_cas(&repo, "refs/heads/main", c2).unwrap();
        assert_eq!(ref_target(&repo, "refs/heads/main").unwrap(), None);
    }

    fn tree_of(repo: &Repo, files: &[(&str, &str)]) -> ObjectId {
        let ups: Vec<(String, String, ObjectId)> = files
            .iter()
            .map(|(p, c)| {
                (
                    p.to_string(),
                    "100644".to_string(),
                    write_blob(repo, c.as_bytes()).unwrap(),
                )
            })
            .collect();
        edit_tree(repo, None, &ups, &[]).unwrap()
    }

    #[test]
    fn merge_clean_conflict_modify_delete_and_rename_edit() {
        let (_d, repo) = temp_repo();
        let base = tree_of(&repo, &[("a.txt", "1\n2\n3\n4\n5\n"), ("keep.txt", "k\n")]);

        // Clean: ours edits line 1, theirs edits line 5.
        let ours = tree_of(
            &repo,
            &[("a.txt", "one\n2\n3\n4\n5\n"), ("keep.txt", "k\n")],
        );
        let theirs = tree_of(
            &repo,
            &[("a.txt", "1\n2\n3\n4\nfive\n"), ("keep.txt", "k\n")],
        );
        let out = merge_trees(&repo, Some(base), ours, theirs).unwrap();
        assert!(out.conflicts.is_empty(), "{:?}", out.conflicts);
        let merged = tree_lookup(&repo, out.tree, "a.txt").unwrap().unwrap();
        assert_eq!(
            read_blob(&repo, merged.id).unwrap(),
            b"one\n2\n3\n4\nfive\n"
        );

        // Same-line conflict.
        let theirs2 = tree_of(
            &repo,
            &[("a.txt", "uno\n2\n3\n4\n5\n"), ("keep.txt", "k\n")],
        );
        let out = merge_trees(&repo, Some(base), ours, theirs2).unwrap();
        assert_eq!(out.conflicts.len(), 1);
        let c = &out.conflicts[0];
        assert_eq!(c.path, "a.txt");
        assert_eq!(c.kind, "both-modified");
        assert!(c.base_id.is_some() && c.ours_id.is_some() && c.theirs_id.is_some());
        let merged = tree_lookup(&repo, out.tree, "a.txt").unwrap().unwrap();
        assert_eq!(Some(merged.id), c.merged_id);
        let body = read_blob(&repo, merged.id).unwrap();
        assert!(
            body.starts_with(b"<<<<<<< ours\n"),
            "{}",
            String::from_utf8_lossy(&body)
        );

        // Modify/delete: ours edits, theirs deletes. The edited side stays.
        let theirs3 = tree_of(&repo, &[("keep.txt", "k\n")]);
        let out = merge_trees(&repo, Some(base), ours, theirs3).unwrap();
        assert_eq!(out.conflicts.len(), 1);
        let c = &out.conflicts[0];
        assert_eq!(
            (c.path.as_str(), c.kind.as_str()),
            ("a.txt", "modify-delete")
        );
        assert!(c.theirs_id.is_none());
        assert!(tree_lookup(&repo, out.tree, "a.txt").unwrap().is_some());

        // Rename on ours, edit on theirs: clean at the new path.
        let ours4 = tree_of(&repo, &[("b.txt", "1\n2\n3\n4\n5\n"), ("keep.txt", "k\n")]);
        let out = merge_trees(&repo, Some(base), ours4, theirs).unwrap();
        assert!(out.conflicts.is_empty(), "{:?}", out.conflicts);
        assert!(tree_lookup(&repo, out.tree, "a.txt").unwrap().is_none());
        let moved = tree_lookup(&repo, out.tree, "b.txt").unwrap().unwrap();
        assert_eq!(read_blob(&repo, moved.id).unwrap(), b"1\n2\n3\n4\nfive\n");

        // No base: two unrelated trees adding the same path differently.
        let out = merge_trees(&repo, None, ours, theirs2).unwrap();
        assert_eq!(out.conflicts.len(), 1);
        assert_eq!(out.conflicts[0].kind, "add-add");
    }

    #[test]
    fn blame_attributes_lines_and_diff_is_unified() {
        let (_d, repo) = temp_repo();
        let t1 = tree_of(&repo, &[("f.txt", "a\nb\nc\n")]);
        let c1 = write_commit(&repo, t1, &[], "one\n").unwrap();
        let t2 = tree_of(&repo, &[("f.txt", "a\nB\nc\nd\n")]);
        let c2 = write_commit(&repo, t2, &[c1], "two\n").unwrap();
        let lines = blame(&repo, c2, "f.txt").unwrap();
        let by: Vec<(u32, ObjectId)> = lines.iter().map(|l| (l.line, l.commit)).collect();
        assert_eq!(by, vec![(1, c1), (2, c2), (3, c1), (4, c2)]);
        assert_eq!(lines[0].author, "sharp");

        let old = tree_lookup(&repo, t1, "f.txt").unwrap().unwrap().id;
        let new = tree_lookup(&repo, t2, "f.txt").unwrap().unwrap().id;
        let patch = diff_blobs_unified(&repo, Some(old), Some(new), 3)
            .unwrap()
            .unwrap();
        assert_eq!(patch, "@@ -1,3 +1,4 @@\n a\n-b\n+B\n c\n+d\n");
        let nl = write_blob(&repo, b"x").unwrap();
        let patch = diff_blobs_unified(&repo, None, Some(nl), 3)
            .unwrap()
            .unwrap();
        assert_eq!(patch, "@@ -0,0 +1 @@\n+x\n\\ No newline at end of file\n");
        // No context: an empty old range names the line before it, as git does.
        let patch = diff_blobs_unified(&repo, Some(old), Some(new), 0)
            .unwrap()
            .unwrap();
        assert_eq!(patch, "@@ -2 +2 @@\n-b\n+B\n@@ -3,0 +4 @@\n+d\n");
        let bin = write_blob(&repo, b"\0\x01").unwrap();
        assert!(diff_blobs_unified(&repo, Some(old), Some(bin), 3)
            .unwrap()
            .is_none());
    }

    #[test]
    fn checkout_and_rename_diff() {
        let (d, repo) = temp_repo();
        let b1 = write_blob(
            &repo,
            b"a long enough body to be tracked as a rename\n"
                .repeat(4)
                .as_slice(),
        )
        .unwrap();
        let link = write_blob(&repo, b"../../etc/passwd").unwrap();
        let t1 = edit_tree(
            &repo,
            None,
            &[
                ("old/name.txt".into(), "100644".into(), b1),
                ("ln".into(), "120000".into(), link),
            ],
            &[],
        )
        .unwrap();
        let t2 = edit_tree(
            &repo,
            Some(t1),
            &[("new/name.txt".into(), "100644".into(), b1)],
            &["old/name.txt".into()],
        )
        .unwrap();
        let diff = diff_trees(&repo, t1, t2).unwrap();
        assert_eq!(diff.len(), 1, "{diff:?}");
        assert_eq!(diff[0].path, "new/name.txt");
        assert_eq!(
            diff[0].kind,
            ChangeKind::Renamed {
                from: "old/name.txt".into()
            }
        );

        let out = d.path().join("scratch");
        checkout_tree(&repo, t2, &out).unwrap();
        assert!(out.join("new/name.txt").is_file());
        let ln = out.join("ln");
        assert!(ln.is_file(), "symlinks are written as plain files");
        assert!(!std::fs::symlink_metadata(&ln)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&ln).unwrap(), b"../../etc/passwd");
    }
}

// ── Appended by the projection work ─────────────────────────────────────────

/// Create an empty bare repository at `path` and open it. Used by tests and
/// by callers that need a scratch object store.
pub fn init_bare(path: &Path) -> Result<Repo, SharpError> {
    Ok(Repo::new(gix::init_bare(path).map_err(g)?))
}

// ── Appended by the mono verb (§11) ─────────────────────────────────────────

/// The working directory of a non-bare repository, `None` for a bare one.
/// Sharp never writes there (§2.3); the monorepo projection only reads
/// `.sharp/mono.toml` from it when the file is not committed yet.
pub fn work_dir(repo: &Repo) -> Option<PathBuf> {
    repo.inner.workdir().map(Path::to_path_buf)
}

/// The loose and packed object directory, `<git-dir>/objects`.
pub fn objects_dir(repo: &Repo) -> PathBuf {
    repo.inner.objects.store_ref().path().to_path_buf()
}

/// Open the same repository again so the object database reads a freshly
/// written `objects/info/alternates`.
pub fn reopen(repo: &Repo) -> Result<Repo, SharpError> {
    open(Some(repo.git_dir()))
}

/// Write the empty tree as a real object. The library and git both serve the
/// empty tree without one on disk, but a tree that names it as a subtree is
/// otherwise dangling to `fsck`, to tree diffs and to any clone.
pub fn write_empty_tree(repo: &Repo) -> Result<ObjectId, SharpError> {
    Ok(repo
        .inner
        .write_object(gix::objs::Tree::empty())
        .map_err(g)?
        .detach()
        .into())
}

// ── Transport (§3, §16) ─────────────────────────────────────────────────────
//
// Two paths. A remote that is a directory on this machine (a plain path or a
// `file://` URL) is opened as a second repository: objects are copied between
// the two object databases and refs move by compare-and-swap, with no
// subprocess at all, so the `git` program is never needed (§2.4). Any other
// URL goes through the library's transport: fetch and clone use the library's
// own negotiation, and push uses Sharp's send-pack below, because the library
// has none (§16). Push only ever fast-forwards the remote ref. There is no
// force update and none may be added.

/// One ref moved by a transfer.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RefUpdate {
    /// The full name of the ref that moved, in the repository that moved it.
    pub name: String,
    pub before: Option<ObjectId>,
    pub after: Option<ObjectId>,
    /// `new`, `fast-forward`, `up-to-date`, or `rewound` (remote-tracking
    /// refs only: the remote itself moved backwards).
    pub mode: String,
}

/// The result of a clone or fetch.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Transfer {
    pub url: String,
    /// Whether the remote was a directory on this machine.
    pub local: bool,
    /// Objects received.
    pub objects: usize,
    pub updates: Vec<RefUpdate>,
}

/// The result of a push.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PushOutcome {
    pub url: String,
    pub local: bool,
    /// The full name of the ref moved on the remote.
    pub refname: String,
    pub before: Option<ObjectId>,
    pub after: ObjectId,
    /// Objects sent.
    pub objects: usize,
    /// `new`, `fast-forward` or `up-to-date`.
    pub mode: String,
}

/// The directory a remote names when it is on this machine: a plain path or
/// a `file://` URL. `None` for every other scheme, including scp-like
/// `host:path`.
pub fn local_repo_path(url: &str) -> Option<PathBuf> {
    if let Some(rest) = url.strip_prefix("file://") {
        return Some(PathBuf::from(rest));
    }
    if url.contains("://") {
        return None;
    }
    // scp-like: a colon before any slash.
    let slash = url.find('/').unwrap_or(url.len());
    if url[..slash].contains(':') {
        return None;
    }
    Some(PathBuf::from(url))
}

fn open_local_remote(path: &Path) -> Result<Repo, SharpError> {
    gix::open(path)
        .map(Repo::new)
        .map_err(|e| SharpError::RepoNotFound(format!("{}: {e}", path.display())))
}

fn object_data(repo: &Repo, id: ObjectId) -> Result<(gix::objs::Kind, Vec<u8>), SharpError> {
    let obj = repo
        .inner
        .try_find_object(id.0)
        .map_err(g)?
        .ok_or_else(|| SharpError::ObjectNotFound(id.to_string()))?;
    let detached = obj.detach();
    Ok((detached.kind, detached.data))
}

/// Whether the object database holds `id`.
pub fn has_object(repo: &Repo, id: ObjectId) -> bool {
    repo.inner.has_object(id.0)
}

/// Every object under `tree` (the tree itself, nested trees, blobs) that
/// `has` does not already report, in traversal order. Subtrees `has` knows
/// are not entered.
fn tree_objects(
    repo: &Repo,
    tree: ObjectId,
    has: &dyn Fn(ObjectId) -> bool,
    seen: &mut HashSet<ObjectId>,
    out: &mut Vec<ObjectId>,
) -> Result<(), SharpError> {
    if !seen.insert(tree) || has(tree) {
        return Ok(());
    }
    out.push(tree);
    for e in read_tree_shallow(repo, tree)? {
        match e.mode.as_str() {
            "040000" => tree_objects(repo, e.id, has, seen, out)?,
            "160000" => {} // a submodule commit lives in another repository
            _ => {
                if seen.insert(e.id) && !has(e.id) {
                    out.push(e.id);
                }
            }
        }
    }
    Ok(())
}

/// Every object reachable from `tips` that `has` does not report: annotated
/// tags, commits, trees and blobs. A commit `has` knows is assumed complete,
/// so its ancestors are not visited.
fn missing_objects(
    repo: &Repo,
    tips: &[ObjectId],
    has: &dyn Fn(ObjectId) -> bool,
) -> Result<Vec<ObjectId>, SharpError> {
    let mut out = Vec::new();
    let mut seen: HashSet<ObjectId> = HashSet::new();
    let mut commits: Vec<ObjectId> = Vec::new();
    for &tip in tips {
        let mut id = tip;
        loop {
            if has(id) || !seen.insert(id) {
                break;
            }
            match object_kind(repo, id)?.as_str() {
                "tag" => {
                    out.push(id);
                    let obj = repo.inner.find_object(id.0).map_err(g)?;
                    let tag = obj.into_tag();
                    id = tag.target_id().map_err(g)?.detach().into();
                }
                "commit" => {
                    seen.remove(&id);
                    commits.push(id);
                    break;
                }
                "tree" => {
                    seen.remove(&id);
                    tree_objects(repo, id, has, &mut seen, &mut out)?;
                    break;
                }
                _ => {
                    out.push(id);
                    break;
                }
            }
        }
    }
    let mut queue = commits;
    let mut commit_seen: HashSet<ObjectId> = HashSet::new();
    while let Some(id) = queue.pop() {
        if !commit_seen.insert(id) || has(id) {
            continue;
        }
        out.push(id);
        let c = read_commit(repo, id)?;
        tree_objects(repo, c.tree, has, &mut seen, &mut out)?;
        queue.extend(c.parents);
    }
    Ok(out)
}

fn copy_objects(src: &Repo, dst: &Repo, ids: &[ObjectId]) -> Result<usize, SharpError> {
    use gix::prelude::Write as _;
    let mut n = 0;
    for &id in ids {
        if dst.inner.has_object(id.0) {
            continue;
        }
        let (kind, data) = object_data(src, id)?;
        let written: ObjectId = dst.inner.objects.write_buf(kind, &data).map_err(g)?.into();
        if written != id {
            return Err(SharpError::Git(format!(
                "object {id} hashed to {written} when copied"
            )));
        }
        n += 1;
    }
    Ok(n)
}

/// Make `dir` a working copy of the last of `commits`: its files, and a repository of its own that holds each
/// commit and its tree. No earlier history comes along, and `src` is only read.
pub fn export_working_copy(src: &Repo, dir: &Path, commits: &[ObjectId]) -> Result<(), SharpError> {
    let Some(last) = commits.last() else {
        return Err(SharpError::Usage("no commit to export".into()));
    };
    checkout_tree(src, read_commit(src, *last)?.tree, dir)?;
    let dst = Repo::new(gix::init(dir).map_err(g)?);
    let has = |id: ObjectId| dst.inner.has_object(id.0);
    let mut ids = commits.to_vec();
    let mut seen = HashSet::new();
    for c in commits {
        tree_objects(src, read_commit(src, *c)?.tree, &has, &mut seen, &mut ids)?;
    }
    copy_objects(src, &dst, &ids).map(|_| ())
}

fn set_head_symbolic(repo: &Repo, target: &str) -> Result<(), SharpError> {
    let edit = RefEdit {
        change: Change::Update {
            log: LogChange {
                mode: RefLog::AndReference,
                force_create_reflog: false,
                message: BString::from("sharp: clone"),
            },
            expected: PreviousValue::Any,
            new: Target::Symbolic(full_name(target)?),
        },
        name: full_name("HEAD")?,
        deref: false,
    };
    repo.inner.edit_reference(edit).map_err(g)?;
    Ok(())
}

fn write_remote_config(repo: &Repo, name: &str, url: &str) -> Result<(), SharpError> {
    let path = repo.git_dir().join("config");
    let mut cfg =
        gix::config::File::from_path_no_includes(path.clone(), gix::config::Source::Local)
            .map_err(g)?;
    cfg.set_raw_value_by("remote", Some(BStr::new(name.as_bytes())), "url", url)
        .map_err(g)?;
    cfg.set_raw_value_by(
        "remote",
        Some(BStr::new(name.as_bytes())),
        "fetch",
        format!("+refs/heads/*:refs/remotes/{name}/*").as_str(),
    )
    .map_err(g)?;
    std::fs::write(&path, cfg.to_bstring())?;
    Ok(())
}

/// Whether git refuses a push to every one of `prefixes` here, by `receive.hideRefs` in the repository's own
/// configuration. A value that shows a ref again (`!`) makes the answer no, whatever it names.
pub fn push_refuses(repo: &Repo, prefixes: &[&str]) -> Result<bool, SharpError> {
    let path = repo.config_path();
    let cfg =
        gix::config::File::from_path_no_includes(path, gix::config::Source::Local).map_err(g)?;
    let values = |key: &str| cfg.raw_values(key).unwrap_or_default();
    let hidden = values("receive.hideRefs");
    let shown_again = hidden
        .iter()
        .chain(values("transfer.hideRefs").iter())
        .any(|v| v.starts_with(b"!"));
    Ok(!shown_again && prefixes.iter().all(|p| hidden.iter().any(|v| v == *p)))
}

/// Make git refuse a push to every one of `prefixes`. The file is replaced in one rename, so a concurrent `git`
/// reads the old configuration or the new one.
pub fn refuse_push(repo: &Repo, prefixes: &[&str]) -> Result<(), SharpError> {
    let path = repo.config_path();
    let mut cfg =
        gix::config::File::from_path_no_includes(path.clone(), gix::config::Source::Local)
            .map_err(g)?;
    let have = cfg.raw_values("receive.hideRefs").unwrap_or_default();
    let mut section = cfg
        .section_mut_or_create_new("receive", None::<&BStr>)
        .map_err(g)?;
    for p in prefixes {
        if !have.iter().any(|v| v == *p) {
            section.push("hideRefs", Some(BStr::new(p))).map_err(g)?;
        }
    }
    let tmp = path.with_file_name(format!("config.sharp.{}", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, cfg.to_bstring())?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// How moving `name` from `before` to `after` classifies, for refs Sharp
/// owns on this side (remote-tracking refs and tags).
fn tracking_mode(
    repo: &Repo,
    before: Option<ObjectId>,
    after: ObjectId,
) -> Result<String, SharpError> {
    Ok(match before {
        None => "new".into(),
        Some(b) if b == after => "up-to-date".into(),
        Some(b) => {
            if merge_base(repo, b, after)? == Some(b) {
                "fast-forward".into()
            } else {
                "rewound".into()
            }
        }
    })
}

/// Move `name` to `after` by compare-and-swap against `before`, which the
/// caller observed, and report the move. A tracking ref follows the remote
/// wherever it went, so when a sibling process moved the ref first (§8:
/// several agents share one repository) the swap is retried against the
/// value it observes now, and a ref that already holds `after` is reported
/// `up-to-date` rather than a lost swap.
fn apply_tracking_update(
    repo: &Repo,
    name: &str,
    before: Option<ObjectId>,
    after: ObjectId,
    log: &str,
) -> Result<Option<RefUpdate>, SharpError> {
    let mut before = before;
    let mut last = None;
    for _ in 0..8 {
        let mode = tracking_mode(repo, before, after)?;
        if mode == "up-to-date" {
            break;
        }
        match update_ref_cas(repo, name, after, before, log) {
            Ok(()) => {
                return Ok(Some(RefUpdate {
                    name: name.to_string(),
                    before,
                    after: Some(after),
                    mode,
                }))
            }
            Err(e @ SharpError::RefCasFailed { .. }) => {
                last = Some(e);
                before = ref_target(repo, name)?;
            }
            Err(e) => return Err(e),
        }
    }
    if before != Some(after) {
        return Err(
            last.unwrap_or_else(|| SharpError::Git("tracking update: no attempt made".into()))
        );
    }
    Ok(Some(RefUpdate {
        name: name.to_string(),
        before,
        after: Some(after),
        mode: "up-to-date".into(),
    }))
}

/// The URL of the remote `name` from the repository's configuration
/// (`remote.<name>.pushurl` when `push` and present, else `remote.<name>.url`).
pub fn remote_url(repo: &Repo, name: &str, push: bool) -> Result<Option<String>, SharpError> {
    let cfg = repo.inner.config_snapshot();
    let get = |key: &str| {
        cfg.string(key.to_string().as_str())
            .map(|v| v.to_str_lossy().into_owned())
    };
    if push {
        if let Some(u) = get(&format!("remote.{name}.pushurl")) {
            return Ok(Some(u));
        }
    }
    Ok(get(&format!("remote.{name}.url")))
}

/// The branch `HEAD` names, as a full ref name, or `None` when detached.
pub fn head_ref(repo: &Repo) -> Result<Option<String>, SharpError> {
    Ok(repo
        .inner
        .head_name()
        .map_err(g)?
        .map(|n| n.as_bstr().to_str_lossy().into_owned()))
}

/// The committer the library needs for reflogs, defaulting the same way
/// [`write_commit`] does when nothing is configured.
fn with_identity(repo: &Repo) -> Result<gix::Repository, SharpError> {
    let mut inner = repo.inner.clone();
    if inner.committer().is_none() {
        let sig = signature_from_env();
        let mut snap = inner.config_snapshot_mut();
        snap.set_raw_value_by("user", None::<&BStr>, "name", sig.name.as_bstr())
            .map_err(g)?;
        snap.set_raw_value_by("user", None::<&BStr>, "email", sig.email.as_bstr())
            .map_err(g)?;
        snap.commit().map_err(g)?;
    }
    Ok(inner)
}

fn fetch_updates(
    before: &HashMap<String, ObjectId>,
    outcome: &gix::remote::fetch::Outcome,
) -> (usize, Vec<RefUpdate>) {
    use gix::remote::fetch::refs::update::Mode;
    use gix::remote::fetch::Status;
    let (objects, update_refs) = match &outcome.status {
        Status::NoPackReceived { update_refs, .. } => (0usize, update_refs),
        Status::Change {
            write_pack_bundle,
            update_refs,
            ..
        } => (write_pack_bundle.index.num_objects as usize, update_refs),
    };
    let mut updates = Vec::new();
    for (mapping, update) in outcome
        .ref_map
        .mappings
        .iter()
        .zip(update_refs.updates.iter())
    {
        let Some(local) = mapping.local.as_ref() else {
            continue;
        };
        let name = local.to_str_lossy().into_owned();
        let after = mapping.remote.as_id().map(|id| ObjectId(id.to_owned()));
        let mode = match &update.mode {
            Mode::NoChangeNeeded => "up-to-date".to_string(),
            Mode::FastForward => "fast-forward".to_string(),
            Mode::Forced => "rewound".to_string(),
            Mode::New => "new".to_string(),
            other => format!("{other:?}"),
        };
        let prior = before.get(&name).copied();
        updates.push(RefUpdate {
            name,
            before: prior,
            after,
            mode,
        });
    }
    (objects, updates)
}

/// Clone `url` into the new bare repository `dest` (§2.3: no working copy).
/// Branches land under `refs/remotes/origin/*`, tags under `refs/tags/*`,
/// and `HEAD` plus a local branch follow the remote's `HEAD`.
pub fn clone_bare(url: &str, dest: &Path) -> Result<(Repo, Transfer), SharpError> {
    if dest.exists() && std::fs::read_dir(dest)?.next().is_some() {
        return Err(SharpError::Usage(format!(
            "{} exists and is not empty",
            dest.display()
        )));
    }
    if let Some(path) = local_repo_path(url) {
        let src = open_local_remote(&path)?;
        let dst = Repo::new(gix::init_bare(dest).map_err(g)?);
        write_remote_config(&dst, "origin", url)?;
        let heads = list_refs(&src, "refs/heads/")?;
        let tags = list_refs_direct(&src, "refs/tags/")?;
        let tips: Vec<ObjectId> = heads.iter().chain(tags.iter()).map(|(_, id)| *id).collect();
        let has = |id: ObjectId| dst.inner.has_object(id.0);
        let ids = missing_objects(&src, &tips, &has)?;
        let objects = copy_objects(&src, &dst, &ids)?;
        let mut updates = Vec::new();
        for (name, id) in &heads {
            let local = format!("refs/remotes/origin/{}", &name["refs/heads/".len()..]);
            update_ref_cas(&dst, &local, *id, None, "clone")?;
            updates.push(RefUpdate {
                name: local,
                before: None,
                after: Some(*id),
                mode: "new".into(),
            });
        }
        for (name, id) in &tags {
            update_ref_cas(&dst, name, *id, None, "clone")?;
            updates.push(RefUpdate {
                name: name.clone(),
                before: None,
                after: Some(*id),
                mode: "new".into(),
            });
        }
        // The local branch follows the remote's HEAD. When that HEAD is
        // unborn (a bare `git init` whose only branch has another name) and
        // the remote has exactly one branch, follow that branch instead.
        let head = match head_ref(&src)? {
            Some(h) if heads.iter().any(|(n, _)| *n == h) => Some(h),
            _ if heads.len() == 1 => Some(heads[0].0.clone()),
            _ => None,
        };
        if let Some(head) = head {
            if let Some((_, id)) = heads.iter().find(|(n, _)| *n == head) {
                update_ref_cas(&dst, &head, *id, None, "clone")?;
                set_head_symbolic(&dst, &head)?;
                updates.push(RefUpdate {
                    name: head,
                    before: None,
                    after: Some(*id),
                    mode: "new".into(),
                });
            }
        }
        let transfer = Transfer {
            url: url.to_string(),
            local: true,
            objects,
            updates,
        };
        // Reopen so the new refs and config are what the caller sees.
        let repo = open(Some(dest))?;
        return Ok((repo, transfer));
    }
    let interrupt = AtomicBool::new(false);
    let mut prepare = gix::prepare_clone_bare(url, dest).map_err(g)?;
    let (inner, outcome) = prepare
        .fetch_only(gix::progress::Discard, &interrupt)
        .map_err(g)?;
    let repo = Repo::new(inner);
    let (objects, updates) = fetch_updates(&HashMap::new(), &outcome);
    Ok((
        repo,
        Transfer {
            url: url.to_string(),
            local: false,
            objects,
            updates,
        },
    ))
}

/// Fetch every branch of the configured remote `name` into
/// `refs/remotes/<name>/*`, and new tags into `refs/tags/*`. Remote-tracking
/// refs follow the remote wherever it went; tags already present never move.
pub fn fetch(repo: &Repo, name: &str) -> Result<Transfer, SharpError> {
    let url = remote_url(repo, name, false)?
        .ok_or_else(|| SharpError::Usage(format!("no remote named {name:?} is configured")))?;
    let prefix = format!("refs/remotes/{name}/");
    if let Some(path) = local_repo_path(&url) {
        let src = open_local_remote(&path)?;
        let heads = list_refs(&src, "refs/heads/")?;
        let tags = list_refs_direct(&src, "refs/tags/")?;
        let tips: Vec<ObjectId> = heads.iter().chain(tags.iter()).map(|(_, id)| *id).collect();
        let has = |id: ObjectId| repo.inner.has_object(id.0);
        let ids = missing_objects(&src, &tips, &has)?;
        let objects = copy_objects(&src, repo, &ids)?;
        let mut updates = Vec::new();
        for (remote_name, id) in &heads {
            let local = format!("{prefix}{}", &remote_name["refs/heads/".len()..]);
            let before = ref_target(repo, &local)?;
            if let Some(u) = apply_tracking_update(repo, &local, before, *id, "fetch")? {
                updates.push(u);
            }
        }
        for (tag, id) in &tags {
            if ref_target_direct(repo, tag)?.is_none() {
                match update_ref_cas(repo, tag, *id, None, "fetch") {
                    Ok(()) => updates.push(RefUpdate {
                        name: tag.clone(),
                        before: None,
                        after: Some(*id),
                        mode: "new".into(),
                    }),
                    // A sibling fetch wrote the same tag first.
                    Err(SharpError::RefCasFailed { .. })
                        if ref_target_direct(repo, tag)? == Some(*id) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        return Ok(Transfer {
            url,
            local: true,
            objects,
            updates,
        });
    }
    let before: HashMap<String, ObjectId> = list_refs(repo, &prefix)?.into_iter().collect();
    let inner = with_identity(repo)?;
    let remote = inner.find_remote(name).map_err(g)?;
    let interrupt = AtomicBool::new(false);
    let outcome = remote
        .connect(gix::remote::Direction::Fetch)
        .map_err(g)?
        .prepare_fetch(gix::progress::Discard, Default::default())
        .map_err(g)?
        .with_reflog_message(gix::remote::fetch::RefLogMessage::Override {
            message: BString::from("sharp: fetch"),
        })
        .receive(gix::progress::Discard, &interrupt)
        .map_err(g)?;
    let (objects, updates) = fetch_updates(&before, &outcome);
    Ok(Transfer {
        url,
        local: false,
        objects,
        updates,
    })
}

/// Whether moving the remote ref from `before` to `tip` is a fast-forward,
/// as `new`, `up-to-date` or `fast-forward`. Anything else is refused: there
/// is no force push (§2.4).
fn fast_forward_mode(
    repo: &Repo,
    refname: &str,
    before: Option<ObjectId>,
    tip: ObjectId,
) -> Result<String, SharpError> {
    Ok(match before {
        None => "new".into(),
        Some(b) if b == tip => "up-to-date".into(),
        Some(b) => {
            if !repo.inner.has_object(b.0) {
                return Err(SharpError::Refused(format!(
                    "remote {refname} is at {b}, which this repository does not have; fetch first"
                )));
            }
            // Only commits fast-forward. A tag object (an annotated tag) or
            // any other object already on the remote never moves (§2.4).
            if object_kind(repo, b)? != "commit" || object_kind(repo, tip)? != "commit" {
                return Err(SharpError::Refused(format!(
                    "{refname} already exists on the remote at {b}; only a commit can fast-forward another commit, so a tag object is never replaced"
                )));
            }
            if merge_base(repo, b, tip)? != Some(b) {
                return Err(SharpError::Refused(format!(
                    "non-fast-forward: remote {refname} is at {b}, which is not an ancestor of {tip}; fetch, project and land instead"
                )));
            }
            "fast-forward".into()
        }
    })
}

/// A version-2 packfile holding exactly `ids`, each as a full (non-delta)
/// entry, in the given order. The trailer checksum is included.
pub fn write_pack(repo: &Repo, ids: &[ObjectId]) -> Result<Vec<u8>, SharpError> {
    use gix::odb::pack::data::output::{bytes::FromEntriesIter, count::PackLocation, Count, Entry};
    let hash = repo.inner.object_hash();
    let mut entries = Vec::with_capacity(ids.len());
    for &id in ids {
        let (kind, data) = object_data(repo, id)?;
        let count = Count {
            id: id.0,
            entry_pack_location: PackLocation::NotLookedUp,
        };
        let obj = gix::objs::Data::new(&data, kind, hash);
        entries.push(Entry::from_data(&count, &obj, gix_zlib::Compression::DEFAULT).map_err(g)?);
    }
    let n = u32::try_from(ids.len())
        .map_err(|_| SharpError::Refused("too many objects for one pack".into()))?;
    let mut writer = FromEntriesIter::new(
        std::iter::once(Ok(entries)),
        Vec::new(),
        n,
        gix::odb::pack::data::Version::V2,
        hash,
    );
    for step in &mut writer {
        step.map_err(g)?;
    }
    Ok(writer.into_write())
}

/// Push `tip` to `refname` at `url`. The remote ref must be absent, equal to
/// `tip`, or an ancestor of `tip`; otherwise the push is refused and nothing
/// is sent. A directory remote is updated in place by compare-and-swap. Any
/// other URL gets a packfile over the smart protocol with one
/// fast-forward update command and `report-status`.
pub fn push(
    repo: &Repo,
    url: &str,
    refname: &str,
    tip: ObjectId,
) -> Result<PushOutcome, SharpError> {
    if let Some(path) = local_repo_path(url) {
        let dst = open_local_remote(&path)?;
        let before = ref_target_direct(&dst, refname)?;
        let mode = fast_forward_mode(repo, refname, before, tip)?;
        let mut objects = 0;
        if mode != "up-to-date" {
            let has = |id: ObjectId| dst.inner.has_object(id.0);
            let ids = missing_objects(repo, &[tip], &has)?;
            objects = copy_objects(repo, &dst, &ids)?;
            update_ref_cas(&dst, refname, tip, before, "push")?;
        }
        return Ok(PushOutcome {
            url: url.to_string(),
            local: true,
            refname: refname.to_string(),
            before,
            after: tip,
            objects,
            mode,
        });
    }
    push_smart(repo, url, refname, tip)
}

fn push_smart(
    repo: &Repo,
    url: &str,
    refname: &str,
    tip: ObjectId,
) -> Result<PushOutcome, SharpError> {
    use gix::protocol::transport::client::blocking_io::Transport as _;
    use gix::protocol::transport::client::{MessageKind, WriteMode};
    use gix::protocol::transport::{Protocol, Service};
    use std::io::Write as _;

    let gix_url = gix::url::parse(BStr::new(url.as_bytes())).map_err(g)?;
    let ssh = if gix_url.scheme == gix::url::Scheme::Ssh {
        repo.inner.ssh_connect_options().map_err(g)?
    } else {
        Default::default()
    };
    let mut transport = gix::protocol::transport::client::blocking_io::connect::connect(
        gix_url,
        gix::protocol::transport::client::blocking_io::connect::Options {
            version: Protocol::V1,
            ssh,
            trace: false,
        },
    )
    .map_err(g)?;
    let handshake = gix::protocol::handshake(
        &mut transport,
        Service::ReceivePack,
        |_action| Ok(None),
        Vec::new(),
        &mut gix::progress::Discard,
    )
    .map_err(g)?;
    if !handshake.capabilities.contains("report-status") {
        return Err(SharpError::Refused(
            "remote does not offer report-status; refusing to push blind".into(),
        ));
    }
    let mut remote_tips: Vec<ObjectId> = Vec::new();
    let mut before = None;
    for r in handshake.refs.iter().flatten() {
        let (name, id, _) = r.unpack();
        if let Some(id) = id {
            let id = ObjectId(id.to_owned());
            remote_tips.push(id);
            if name == refname.as_bytes() {
                before = Some(id);
            }
        }
    }
    let mode = fast_forward_mode(repo, refname, before, tip)?;
    if mode == "up-to-date" {
        return Ok(PushOutcome {
            url: url.to_string(),
            local: false,
            refname: refname.to_string(),
            before,
            after: tip,
            objects: 0,
            mode,
        });
    }

    // Objects to send: commits the remote lacks, plus everything under their
    // trees that is not under the trees of the boundary commits the remote has.
    let known: Vec<ObjectId> = remote_tips
        .iter()
        .copied()
        .filter(|id| repo.inner.has_object(id.0))
        .collect();
    let commits = rev_walk(repo, &[tip], &known)?;
    let new_set: HashSet<ObjectId> = commits.iter().copied().collect();
    let mut have: HashSet<ObjectId> = known.iter().copied().collect();
    let mut boundary: Vec<ObjectId> = Vec::new();
    for &c in &commits {
        for p in read_commit(repo, c)?.parents {
            if !new_set.contains(&p) {
                boundary.push(p);
            }
        }
    }
    let nothing = |_: ObjectId| false;
    let mut seen = HashSet::new();
    let mut have_objs = Vec::new();
    for b in boundary {
        have.insert(b);
        if repo.inner.has_object(b.0) {
            let t = read_commit(repo, b)?.tree;
            tree_objects(repo, t, &nothing, &mut seen, &mut have_objs)?;
        }
    }
    have.extend(have_objs);
    let has = |id: ObjectId| have.contains(&id);
    let ids = missing_objects(repo, &[tip], &has)?;
    let pack = write_pack(repo, &ids)?;

    let zero = "0".repeat(tip.to_hex().len());
    let old = before.map(|b| b.to_hex()).unwrap_or(zero);
    let mut request = transport
        .request(
            WriteMode::OneLfTerminatedLinePerWriteCall,
            MessageKind::Flush,
            false,
        )
        .map_err(g)?;
    request.write_all(format!("{old} {} {refname}\0report-status", tip.to_hex()).as_bytes())?;
    let (mut raw, mut reader) = request.into_parts();
    raw.write_all(b"0000")?; // the flush packet that ends the command list
    raw.write_all(&pack)?;
    raw.flush()?;
    drop(raw);

    reader.reset(Protocol::V1);
    let mut unpack_ok = false;
    let mut ref_status: Option<Result<(), String>> = None;
    while let Some(line) = reader.readline() {
        let line = line?.map_err(g)?;
        let Some(data) = line.as_slice() else { break };
        let text = data.to_str_lossy();
        let text = text.trim_end();
        if let Some(rest) = text.strip_prefix("unpack ") {
            if rest == "ok" {
                unpack_ok = true;
            } else {
                return Err(SharpError::Git(format!("remote failed to unpack: {rest}")));
            }
        } else if let Some(rest) = text.strip_prefix("ok ") {
            if rest == refname {
                ref_status = Some(Ok(()));
            }
        } else if let Some(rest) = text.strip_prefix("ng ") {
            let (name, reason) = rest.split_once(' ').unwrap_or((rest, ""));
            if name == refname {
                ref_status = Some(Err(reason.to_string()));
            }
        }
    }
    drop(reader);
    if !unpack_ok {
        return Err(SharpError::Git("remote sent no unpack status".into()));
    }
    match ref_status {
        Some(Ok(())) => Ok(PushOutcome {
            url: url.to_string(),
            local: false,
            refname: refname.to_string(),
            before,
            after: tip,
            objects: ids.len(),
            mode,
        }),
        Some(Err(reason)) => {
            let lower = reason.to_ascii_lowercase();
            if lower.contains("fetch first")
                || lower.contains("non-fast-forward")
                || lower.contains("lock")
                || lower.contains("failed to update")
            {
                Err(SharpError::RefCasFailed {
                    ref_name: refname.to_string(),
                    expected: before
                        .map(|b| b.to_string())
                        .unwrap_or_else(|| "<absent>".into()),
                    observed: format!("<remote: {reason}>"),
                })
            } else {
                Err(SharpError::Refused(format!(
                    "remote rejected {refname}: {reason}"
                )))
            }
        }
        None => Err(SharpError::Git(format!(
            "remote reported no status for {refname}"
        ))),
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    #[test]
    fn local_paths_are_detected() {
        assert_eq!(local_repo_path("/a/b.git"), Some(PathBuf::from("/a/b.git")));
        assert_eq!(
            local_repo_path("file:///a/b.git"),
            Some(PathBuf::from("/a/b.git"))
        );
        assert_eq!(local_repo_path("../x"), Some(PathBuf::from("../x")));
        assert_eq!(local_repo_path("https://h/x.git"), None);
        assert_eq!(local_repo_path("ssh://h/x.git"), None);
        assert_eq!(local_repo_path("git@h:x/y.git"), None);
    }

    #[test]
    fn clone_fetch_push_between_directories() {
        let dir = tempfile::tempdir().unwrap();
        let origin_path = dir.path().join("origin.git");
        gix::init_bare(&origin_path).unwrap();
        let origin = open(Some(&origin_path)).unwrap();
        let b = write_blob(&origin, b"one\n").unwrap();
        let t = edit_tree(&origin, None, &[("f.txt".into(), "100644".into(), b)], &[]).unwrap();
        let c1 = write_commit(&origin, t, &[], "one\n").unwrap();
        update_ref_cas(&origin, "refs/heads/main", c1, None, "init").unwrap();
        set_head_symbolic(&origin, "refs/heads/main").unwrap();

        let clone_path = dir.path().join("clone.git");
        let (clone, transfer) = clone_bare(origin_path.to_str().unwrap(), &clone_path).unwrap();
        assert!(transfer.local);
        assert_eq!(transfer.objects, 3);
        assert_eq!(
            ref_target(&clone, "refs/remotes/origin/main").unwrap(),
            Some(c1)
        );
        assert_eq!(ref_target(&clone, "refs/heads/main").unwrap(), Some(c1));
        assert_eq!(
            head_ref(&clone).unwrap().as_deref(),
            Some("refs/heads/main")
        );
        assert_eq!(
            remote_url(&clone, "origin", false).unwrap().as_deref(),
            origin_path.to_str()
        );

        // A new commit in the clone pushes as a fast-forward.
        let b2 = write_blob(&clone, b"two\n").unwrap();
        let t2 = edit_tree(
            &clone,
            Some(t),
            &[("g.txt".into(), "100644".into(), b2)],
            &[],
        )
        .unwrap();
        let c2 = write_commit(&clone, t2, &[c1], "two\n").unwrap();
        let out = push(&clone, origin_path.to_str().unwrap(), "refs/heads/main", c2).unwrap();
        assert_eq!((out.mode.as_str(), out.objects), ("fast-forward", 3));
        assert_eq!(ref_target(&origin, "refs/heads/main").unwrap(), Some(c2));
        assert_eq!(read_blob(&origin, b2).unwrap(), b"two\n");
        let again = push(&clone, origin_path.to_str().unwrap(), "refs/heads/main", c2).unwrap();
        assert_eq!(again.mode, "up-to-date");

        // A sibling of c2 is not a fast-forward and is refused before any write.
        let c3 = write_commit(&clone, t2, &[c1], "three\n").unwrap();
        let err = push(&clone, origin_path.to_str().unwrap(), "refs/heads/main", c3).unwrap_err();
        assert!(matches!(err, SharpError::Refused(_)), "{err}");
        assert_eq!(ref_target(&origin, "refs/heads/main").unwrap(), Some(c2));

        // Fetch brings the tracking ref forward.
        let b3 = write_blob(&origin, b"three\n").unwrap();
        let t3 = edit_tree(
            &origin,
            Some(t2),
            &[("h.txt".into(), "100644".into(), b3)],
            &[],
        )
        .unwrap();
        let c4 = write_commit(&origin, t3, &[c2], "four\n").unwrap();
        update_ref_cas(&origin, "refs/heads/main", c4, Some(c2), "advance").unwrap();
        update_ref_cas(&origin, "refs/tags/v1", c4, None, "tag").unwrap();
        let f = fetch(&clone, "origin").unwrap();
        assert_eq!(f.objects, 3);
        let main = f
            .updates
            .iter()
            .find(|u| u.name == "refs/remotes/origin/main")
            .unwrap();
        assert_eq!(
            (main.before, main.after, main.mode.as_str()),
            (Some(c1), Some(c4), "fast-forward")
        );
        assert_eq!(ref_target(&clone, "refs/tags/v1").unwrap(), Some(c4));

        // The pack writer produces a pack the library can read back.
        let pack = write_pack(&clone, &[c2, t2, b2]).unwrap();
        assert_eq!(&pack[..4], b"PACK");
        assert!(pack.len() > 12 + 20);

        // An annotated tag travels as its tag object, and never moves once
        // the remote holds it.
        let tag = gix::objs::Tag {
            target: c4.0,
            target_kind: gix::objs::Kind::Commit,
            name: BString::from("ann"),
            tagger: Some(signature_from_env()),
            message: BString::from("annotated\n"),
            signature: None,
        };
        let tag_id: ObjectId = origin.inner.write_object(&tag).unwrap().detach().into();
        update_ref_cas(&origin, "refs/tags/ann", tag_id, None, "tag").unwrap();
        let f = fetch(&clone, "origin").unwrap();
        assert_eq!(f.objects, 1);
        assert_eq!(
            ref_target_direct(&clone, "refs/tags/ann").unwrap(),
            Some(tag_id)
        );
        assert_eq!(ref_target(&clone, "refs/tags/ann").unwrap(), Some(c4));
        assert_eq!(object_kind(&clone, tag_id).unwrap(), "tag");
        let again = push(
            &clone,
            origin_path.to_str().unwrap(),
            "refs/tags/ann",
            tag_id,
        )
        .unwrap();
        assert_eq!(again.mode, "up-to-date");
        let err = push(&clone, origin_path.to_str().unwrap(), "refs/tags/ann", c4).unwrap_err();
        assert!(matches!(err, SharpError::Refused(_)), "{err}");
        let clone2_path = dir.path().join("clone2.git");
        let (clone2, _) = clone_bare(origin_path.to_str().unwrap(), &clone2_path).unwrap();
        assert_eq!(
            ref_target_direct(&clone2, "refs/tags/ann").unwrap(),
            Some(tag_id)
        );
    }
}
