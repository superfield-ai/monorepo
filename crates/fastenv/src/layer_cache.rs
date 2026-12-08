// layer_cache.rs — the authorized layer cache of the fastenv runtime.
//
// Canonical docs:
//   - docs/technical/runtime-architecture/04-fastenv-service.md ("Registry and cache",
//     "Admission and quotas")
//   - docs/technical/runtime-architecture/09-security.md (cache-based authorization bypass)
//   - crates/fastenv/docs/service-seam.md ("Layer cache, as implemented")
//
// A caller asks for an expanded layer by (repository, digest). The cache:
//
//   1. authorizes the request through a `DescriptorSource` on EVERY call, a warm
//      hit included. The source is the shape of the checked registry API
//      (`forge-oci` `Registry::describe`, ctl/crates/oci/src/descriptor.rs). It
//      returns an open, verified file handle, never a path under `blobs/sha256/`.
//   2. pins the layer BEFORE it extracts or reuses anything, so GC cannot select it.
//   3. extracts into a private staging directory, bounded in bytes, files and
//      time, with every path and link validated, hashing the compressed bytes
//      against the digest. Nothing is published until all checks pass.
//   4. publishes the tree atomically as an immutable, read-only tree with a
//      manifest of content and metadata kept outside the tree.
//   5. re-verifies a published tree against its manifest before every reuse.
//
// Fail closed: an unavailable authorizer, a stale policy, a tampered tree, a
// missing manifest or an unparsable GC journal is a refusal, never a pass.
//
// A source may also name an image's manifest (`DescriptorSource::layers`). The
// cache then expands every layer, bottom first, into the one tree the image's
// digest names, applying whiteouts, with the same checks and one set of bounds.
//
// Not here: this crate does not link ctl. `DescriptorSource` is a local trait.
// Its implementations are `registry_source` (the descriptor transport) and
// `node_registry` (the node registry over loopback HTTP). These unit tests use
// an in-process fixture source. See the service-seam "Layer cache, as
// implemented" section for the full list.

use std::cell::Cell;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{symlink, DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rustix::fs::{flock, FlockOperation};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

// ---- the authorization seam ---------------------------------------------------

/// One authorization question. `digest` is text so a malformed one is refused
/// by name and never reaches the source.
#[derive(Debug, Clone, Copy)]
pub struct SourceRequest<'a> {
    pub repository: &'a str,
    pub digest: &'a str,
    pub policy_revision: u64,
    /// When this preparation ends (`ExpansionLimits::max_time` from its
    /// start). A source that waits on a network stops waiting then. `None`: the
    /// question belongs to no preparation.
    pub deadline: Option<Instant>,
}

/// What an allowed request returns: an open file whose content matched
/// `digest` when the source read it. The cache never learns the blob's path.
#[derive(Debug)]
pub struct Described {
    pub digest: String,
    pub size: u64,
    pub file: File,
}

/// Why the source refused. The names equal `forge-oci`'s `Refusal::name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceRefusal {
    GrantRevoked,
    GrantExpired,
    AuthorityUnavailable,
    StalePolicy { current: u64 },
    RepositoryNotGranted,
    MalformedDigest,
    NotFound,
    Corrupt,
    Other(String),
}

impl SourceRefusal {
    pub fn name(&self) -> &'static str {
        match self {
            SourceRefusal::GrantRevoked => "grant-revoked",
            SourceRefusal::GrantExpired => "grant-expired",
            SourceRefusal::AuthorityUnavailable => "authority-unavailable",
            SourceRefusal::StalePolicy { .. } => "stale-policy-revision",
            SourceRefusal::RepositoryNotGranted => "repository-not-granted",
            SourceRefusal::MalformedDigest => "malformed-digest",
            SourceRefusal::NotFound => "not-found",
            SourceRefusal::Corrupt => "corrupt",
            SourceRefusal::Other(_) => "source-error",
        }
    }
}

/// One filesystem layer of an image, as its verified manifest lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageLayer {
    /// `sha256:<hex>` of the compressed layer blob.
    pub digest: String,
    /// The compressed size the manifest names.
    pub size: u64,
}

/// The checked registry API as the cache needs it. `now` is unix seconds.
/// Any `Err` is a refusal. There is no "allow when unsure".
pub trait DescriptorSource {
    type Grant;
    fn describe(
        &self,
        grant: &Self::Grant,
        req: &SourceRequest<'_>,
        now: u64,
    ) -> Result<Described, SourceRefusal>;

    /// When `req.digest` names an image manifest, its layers, bottom first,
    /// read from bytes the source verified against that digest. `None`, the
    /// default, means the described file is itself the one layer. Asked only
    /// when the tree has to be expanded, after `describe` allowed the request.
    fn layers(
        &self,
        _grant: &Self::Grant,
        _req: &SourceRequest<'_>,
        _now: u64,
    ) -> Result<Option<Vec<ImageLayer>>, SourceRefusal> {
        Ok(None)
    }

    /// The compressed bytes of one layer `layers` named. The cache hashes
    /// them against `layer.digest`, so the stream is not trusted.
    fn open_layer(
        &self,
        _grant: &Self::Grant,
        _req: &SourceRequest<'_>,
        _layer: &ImageLayer,
        _now: u64,
    ) -> Result<Box<dyn Read + '_>, SourceRefusal> {
        Err(SourceRefusal::NotFound)
    }
}

// ---- refusals ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheRefusal {
    /// The source refused. Nothing was pinned, staged or published.
    Source(SourceRefusal),
    MalformedDigest,
    HolderInvalid,
    /// The source answered for another digest than the one asked.
    SourceDigestMismatch,
    /// The compressed bytes do not hash to the digest.
    BlobDigestMismatch,
    /// A bound was crossed: `bytes`, `files` or `time`.
    ExpansionExceeded(&'static str),
    UnsafePath(String),
    UnsupportedEntry(String),
    DuplicateEntry(String),
    /// The archive is not a readable gzip or tar stream.
    BadArchive(String),
    /// A published tree or its manifest does not match.
    TreeIntegrity(String),
    /// The pin the caller named does not exist (released, or never made).
    PinLost,
    GcJournalCorrupt(String),
    Io(String),
}

impl CacheRefusal {
    pub fn name(&self) -> &'static str {
        match self {
            CacheRefusal::Source(s) => s.name(),
            CacheRefusal::MalformedDigest => "malformed-digest",
            CacheRefusal::HolderInvalid => "holder-invalid",
            CacheRefusal::SourceDigestMismatch => "source-digest-mismatch",
            CacheRefusal::BlobDigestMismatch => "blob-digest-mismatch",
            CacheRefusal::ExpansionExceeded(_) => "expansion-exceeded",
            CacheRefusal::UnsafePath(_) => "unsafe-path",
            CacheRefusal::UnsupportedEntry(_) => "unsupported-entry",
            CacheRefusal::DuplicateEntry(_) => "duplicate-entry",
            CacheRefusal::BadArchive(_) => "bad-archive",
            CacheRefusal::TreeIntegrity(_) => "tree-integrity",
            CacheRefusal::PinLost => "pin-lost",
            CacheRefusal::GcJournalCorrupt(_) => "gc-journal-corrupt",
            CacheRefusal::Io(_) => "io",
        }
    }
}

impl std::fmt::Display for CacheRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {:?}", self.name(), self)
    }
}

impl std::error::Error for CacheRefusal {}

impl From<io::Error> for CacheRefusal {
    fn from(e: io::Error) -> Self {
        CacheRefusal::Io(e.to_string())
    }
}

type Res<T> = Result<T, CacheRefusal>;

// ---- limits and requests --------------------------------------------------------

/// Every bound is required. There is no default and no "unlimited".
#[derive(Debug, Clone, Copy)]
pub struct ExpansionLimits {
    /// Regular-file content bytes after decompression.
    pub max_bytes: u64,
    /// Files, directories and links, implicit parents included.
    pub max_files: u64,
    /// Wall-clock budget for one preparation: the source's answers and the
    /// whole extraction.
    pub max_time: Duration,
}

const MAX_PATH_BYTES: usize = 4096;
const MAX_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy)]
pub struct LaunchRequest<'a> {
    /// The enrolled principal. Recorded on the pin for audit. Authority is the grant.
    pub principal: &'a str,
    /// The incarnation or rollback reference that owns the pin.
    pub holder: &'a str,
    pub repository: &'a str,
    pub digest: &'a str,
    pub policy_revision: u64,
    pub limits: ExpansionLimits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PinKind {
    /// Taken before extraction. Becomes `Live` when the launch returns.
    Launching,
    Live,
    Prepared,
    Rollback,
    Retained,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinRecord {
    pub id: String,
    pub layer: String,
    pub holder: String,
    pub principal: String,
    pub kind: PinKind,
}

/// A pinned, verified, read-only layer tree. Dropping this does NOT release
/// the pin: a launched process outlives the handle. Release it explicitly.
#[derive(Debug, Clone)]
pub struct PinnedLayer {
    layer: String,
    pin_id: String,
    kind: PinKind,
    tree: PathBuf,
}

impl PinnedLayer {
    /// `sha256:<hex>` of the compressed layer blob.
    pub fn digest(&self) -> String {
        format!("sha256:{}", self.layer)
    }
    pub fn pin_id(&self) -> &str {
        &self.pin_id
    }
    pub fn kind(&self) -> PinKind {
        self.kind
    }
    /// The expanded, immutable tree. This is never a blob path.
    pub fn tree(&self) -> &Path {
        &self.tree
    }
}

// ---- GC ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcReport {
    pub removed: Vec<String>,
    pub kept_pinned: Vec<String>,
}

/// A point at which `gc_with_fault` stops as if the process died. A test hook
/// for the restart proof. Production callers use `gc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcStep {
    AfterIntent,
    AfterTrash,
    MidRemove,
    BeforeDone,
}

#[derive(Serialize, Deserialize)]
struct JournalLine {
    op: String,
    layer: String,
}

// ---- the manifest -------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    path: String,
    kind: String,
    mode: u32,
    size: u64,
    sha256: Option<String>,
    target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ManifestBody {
    layer: String,
    files: u64,
    bytes: u64,
    entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
struct ManifestFile {
    body: ManifestBody,
    body_sha256: String,
}

// ---- the cache ----------------------------------------------------------------------------

#[cfg(test)]
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Faults {
    /// Defeat run: reuse a cached tree without asking the source.
    pub skip_auth_on_warm: bool,
    /// Defeat run: launch without taking a pin.
    pub skip_pin: bool,
}

pub struct LayerCache {
    root: PathBuf,
    #[cfg(test)]
    pub(crate) faults: Faults,
}

/// Holds the flock until dropped.
struct Lock(#[allow(dead_code)] File);

static SEQ: AtomicU64 = AtomicU64::new(0);

fn unique() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!(
        "{}-{}-{:08x}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
        nanos
    )
}

/// `sha256:<64 lowercase hex>` and nothing else. Returns the hex.
fn parse_digest(s: &str) -> Option<&str> {
    let hex = s.strip_prefix("sha256:")?;
    (hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(hex)
}

impl LayerCache {
    /// Open the cache at `root` and finish any GC a crash left half done.
    /// A GC journal that cannot be read refuses the open.
    pub fn open(root: impl Into<PathBuf>) -> Res<Self> {
        let root = root.into();
        for d in ["trees", "manifests", "pins", "staging"] {
            fs::create_dir_all(root.join(d))?;
        }
        let cache = LayerCache {
            root,
            #[cfg(test)]
            faults: Faults::default(),
        };
        let lock = cache.lock()?;
        cache.recover_locked(&lock)?;
        cache.sweep_staging();
        Ok(cache)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn tree_dir(&self, hex: &str) -> PathBuf {
        self.root.join("trees").join(hex)
    }
    fn manifest_path(&self, hex: &str) -> PathBuf {
        self.root.join("manifests").join(format!("{hex}.json"))
    }
    fn pins_dir(&self, hex: &str) -> PathBuf {
        self.root.join("pins").join(hex)
    }
    fn journal_path(&self) -> PathBuf {
        self.root.join("gc.journal")
    }

    fn lock(&self) -> Res<Lock> {
        let f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join("cache.lock"))?;
        flock(&f, FlockOperation::LockExclusive)
            .map_err(|e| io::Error::from_raw_os_error(e.raw_os_error()))?;
        Ok(Lock(f))
    }

    // ---- launch ------------------------------------------------------------------------

    /// Authorize, pin, expand (or verify) and return the layer. Order matters:
    /// the source is asked first on every call, then the pin is taken, then
    /// any byte is extracted or trusted.
    pub fn launch<S: DescriptorSource>(
        &self,
        source: &S,
        grant: &S::Grant,
        req: &LaunchRequest<'_>,
        now: u64,
    ) -> Res<PinnedLayer> {
        let hex = parse_digest(req.digest)
            .ok_or(CacheRefusal::MalformedDigest)?
            .to_string();
        if req.holder.is_empty() || req.holder.len() > 256 || req.principal.len() > 256 {
            return Err(CacheRefusal::HolderInvalid);
        }

        // The one deadline of this preparation.
        let deadline = Instant::now() + req.limits.max_time;
        let ask = SourceRequest {
            repository: req.repository,
            digest: req.digest,
            policy_revision: req.policy_revision,
            deadline: Some(deadline),
        };
        // A source cut off by the deadline is the time bound, not its own refusal.
        let refused = |r: SourceRefusal| {
            if Instant::now() >= deadline {
                CacheRefusal::ExpansionExceeded("time")
            } else {
                CacheRefusal::Source(r)
            }
        };
        let described = if self.skip_auth_for(&hex) {
            None
        } else {
            let d = source.describe(grant, &ask, now).map_err(refused)?;
            if d.digest != req.digest {
                return Err(CacheRefusal::SourceDigestMismatch);
            }
            Some(d)
        };

        let pin_id = self.take_pin(&hex, req.holder, req.principal, PinKind::Launching)?;
        let outcome = self.ensure_tree(&hex, described, |d, stage| {
            match source.layers(grant, &ask, now).map_err(refused)? {
                None => extract(d.file, &hex, &req.limits, deadline, stage),
                Some(layers) => extract_image(&layers, &req.limits, deadline, stage, |layer| {
                    source.open_layer(grant, &ask, layer, now).map_err(refused)
                }),
            }
        });
        if let Err(e) = outcome {
            self.drop_pin(&hex, &pin_id);
            return Err(e);
        }
        let mut pinned = PinnedLayer {
            layer: hex.clone(),
            pin_id,
            kind: PinKind::Launching,
            tree: self.tree_dir(&hex),
        };
        if let Err(e) = self.promote(&mut pinned, PinKind::Live) {
            self.drop_pin(&hex, &pinned.pin_id);
            return Err(e);
        }
        Ok(pinned)
    }

    #[cfg(test)]
    fn skip_auth_for(&self, hex: &str) -> bool {
        self.faults.skip_auth_on_warm && self.tree_dir(hex).is_dir()
    }
    #[cfg(not(test))]
    fn skip_auth_for(&self, _hex: &str) -> bool {
        false
    }

    #[cfg(test)]
    fn skip_pin(&self) -> bool {
        self.faults.skip_pin
    }
    #[cfg(not(test))]
    fn skip_pin(&self) -> bool {
        false
    }

    /// Re-check, immediately before exec, that the pin still exists and the
    /// tree still matches its manifest.
    pub fn recheck(&self, p: &PinnedLayer) -> Res<()> {
        if !self.pin_path(&p.layer, &p.pin_id).is_file() {
            return Err(CacheRefusal::PinLost);
        }
        self.verify_tree(&p.layer)
    }

    // ---- pins -----------------------------------------------------------------------------

    fn pin_path(&self, hex: &str, id: &str) -> PathBuf {
        self.pins_dir(hex).join(id)
    }

    fn take_pin(&self, hex: &str, holder: &str, principal: &str, kind: PinKind) -> Res<String> {
        if self.skip_pin() {
            return Ok("no-pin".into());
        }
        let _l = self.lock()?;
        self.write_pin_locked(hex, holder, principal, kind)
    }

    fn write_pin_locked(
        &self,
        hex: &str,
        holder: &str,
        principal: &str,
        kind: PinKind,
    ) -> Res<String> {
        let dir = self.pins_dir(hex);
        fs::create_dir_all(&dir)?;
        let id = unique();
        let rec = PinRecord {
            id: id.clone(),
            layer: hex.to_string(),
            holder: holder.to_string(),
            principal: principal.to_string(),
            kind,
        };
        write_file_atomic(&dir, &id, &serde_json::to_vec(&rec).map_err(io_other)?)?;
        Ok(id)
    }

    fn drop_pin(&self, hex: &str, id: &str) {
        if let Ok(_l) = self.lock() {
            let _ = fs::remove_file(self.pin_path(hex, id));
            let _ = fs::remove_dir(self.pins_dir(hex));
        }
    }

    /// Change a pin's kind. The pin must still exist.
    pub fn promote(&self, p: &mut PinnedLayer, kind: PinKind) -> Res<()> {
        if self.skip_pin() {
            p.kind = kind;
            return Ok(());
        }
        let _l = self.lock()?;
        let path = self.pin_path(&p.layer, &p.pin_id);
        let mut rec: PinRecord =
            serde_json::from_slice(&fs::read(&path).map_err(|_| CacheRefusal::PinLost)?)
                .map_err(io_other)?;
        rec.kind = kind;
        write_file_atomic(
            &self.pins_dir(&p.layer),
            &p.pin_id,
            &serde_json::to_vec(&rec).map_err(io_other)?,
        )?;
        p.kind = kind;
        Ok(())
    }

    /// Take another pin on a layer the caller already holds, for a rollback
    /// or retained-volume reference. Holding a pin is the proof of authority.
    pub fn retain(&self, p: &PinnedLayer, holder: &str, kind: PinKind) -> Res<PinnedLayer> {
        if holder.is_empty() || holder.len() > 256 {
            return Err(CacheRefusal::HolderInvalid);
        }
        let _l = self.lock()?;
        let existing = self.pin_path(&p.layer, &p.pin_id);
        let rec: PinRecord =
            serde_json::from_slice(&fs::read(&existing).map_err(|_| CacheRefusal::PinLost)?)
                .map_err(io_other)?;
        let id = self.write_pin_locked(&p.layer, holder, &rec.principal, kind)?;
        Ok(PinnedLayer {
            layer: p.layer.clone(),
            pin_id: id,
            kind,
            tree: p.tree.clone(),
        })
    }

    /// Release one pin. The layer becomes collectable when no pin is left.
    pub fn release(&self, p: &PinnedLayer) -> Res<()> {
        let _l = self.lock()?;
        let _ = fs::remove_file(self.pin_path(&p.layer, &p.pin_id));
        let _ = fs::remove_dir(self.pins_dir(&p.layer));
        Ok(())
    }

    /// Release every pin owned by `holder`. Returns how many.
    pub fn release_holder(&self, holder: &str) -> Res<usize> {
        let _l = self.lock()?;
        let mut n = 0;
        for layer in self.layer_names("pins")? {
            for rec in self.pins_locked(&layer) {
                if rec.holder == holder {
                    let _ = fs::remove_file(self.pin_path(&layer, &rec.id));
                    n += 1;
                }
            }
            let _ = fs::remove_dir(self.pins_dir(&layer));
        }
        Ok(n)
    }

    /// The pins on a layer. An unreadable pin file is reported as `Live` with
    /// an empty holder: unreadable means pinned.
    pub fn pins_of(&self, digest: &str) -> Res<Vec<PinRecord>> {
        let hex = parse_digest(digest).ok_or(CacheRefusal::MalformedDigest)?;
        let _l = self.lock()?;
        Ok(self.pins_locked(hex))
    }

    fn pins_locked(&self, hex: &str) -> Vec<PinRecord> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(self.pins_dir(hex)) else {
            return out;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with(".tmp-") {
                continue;
            }
            let rec = fs::read(e.path())
                .ok()
                .and_then(|b| serde_json::from_slice::<PinRecord>(&b).ok())
                .unwrap_or(PinRecord {
                    id: name,
                    layer: hex.to_string(),
                    holder: String::new(),
                    principal: String::new(),
                    kind: PinKind::Live,
                });
            out.push(rec);
        }
        out
    }

    fn layer_names(&self, sub: &str) -> Res<Vec<String>> {
        let mut v = Vec::new();
        for e in fs::read_dir(self.root.join(sub))? {
            let name = e?.file_name().to_string_lossy().into_owned();
            if parse_digest(&format!("sha256:{name}")).is_some() {
                v.push(name);
            }
        }
        v.sort();
        Ok(v)
    }

    // ---- the tree ---------------------------------------------------------------------------

    /// Verify the published tree, or build it with `expand` and publish it.
    fn ensure_tree(
        &self,
        hex: &str,
        described: Option<Described>,
        expand: impl FnOnce(Described, &Path) -> Res<()>,
    ) -> Res<()> {
        let tree = self.tree_dir(hex);
        match fs::symlink_metadata(&tree) {
            Ok(m) if m.is_dir() => return self.verify_tree(hex),
            Ok(_) => {
                return Err(CacheRefusal::TreeIntegrity(
                    "tree is not a directory".into(),
                ))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let Some(d) = described else {
            // Only the defeat run gets here: the tree vanished after the skip.
            return Err(CacheRefusal::TreeIntegrity("tree vanished".into()));
        };
        // Staged beside the final name so the publishing rename keeps its
        // parent. Renaming a sealed (0555) directory to a new parent would
        // need write permission on it.
        let stage = self.root.join("trees").join(format!(".stage-{}", unique()));
        fs::DirBuilder::new().mode(0o700).create(&stage)?;
        let outcome = expand(d, &stage).and_then(|()| self.publish(hex, &stage));
        let _ = force_remove_tree(&stage);
        outcome
    }

    fn publish(&self, hex: &str, stage: &Path) -> Res<()> {
        let tree = stage.to_path_buf();
        let body = finalize_and_scan(&tree, hex)?;
        let body_sha256 = hex::encode(Sha256::digest(serde_json::to_vec(&body).map_err(io_other)?));
        let mf = serde_json::to_vec(&ManifestFile { body, body_sha256 }).map_err(io_other)?;

        // Publish under the lock so GC and recovery never see a half pair.
        let _l = self.lock()?;
        let dest = self.tree_dir(hex);
        if fs::symlink_metadata(&dest).is_ok() {
            // Another launch published first. Keep theirs, verify it.
            return self.verify_tree(hex);
        }
        write_file_atomic(&self.root.join("manifests"), &format!("{hex}.json"), &mf)?;
        fs::rename(&tree, &dest)?;
        sync_dir(&self.root.join("trees"));
        Ok(())
    }

    /// Compare the tree on disk to its manifest, entry by entry.
    fn verify_tree(&self, hex: &str) -> Res<()> {
        let bad = |m: &str| CacheRefusal::TreeIntegrity(m.to_string());
        let raw = fs::read(self.manifest_path(hex)).map_err(|_| bad("manifest missing"))?;
        let mf: ManifestFile =
            serde_json::from_slice(&raw).map_err(|_| bad("manifest unreadable"))?;
        let want = hex::encode(Sha256::digest(
            serde_json::to_vec(&mf.body).map_err(io_other)?,
        ));
        if want != mf.body_sha256 || mf.body.layer != hex {
            return Err(bad("manifest digest mismatch"));
        }
        let tree = self.tree_dir(hex);
        let root_meta = fs::symlink_metadata(&tree).map_err(|_| bad("tree missing"))?;
        if !root_meta.is_dir() || root_meta.permissions().mode() & 0o7777 != 0o555 {
            return Err(bad("tree root mode"));
        }
        let have = scan(&tree).map_err(|e| bad(&format!("scan failed: {e}")))?;
        if have.len() != mf.body.entries.len() {
            return Err(bad("entry count differs"));
        }
        for (h, w) in have.iter().zip(mf.body.entries.iter()) {
            if h != w {
                return Err(CacheRefusal::TreeIntegrity(format!(
                    "entry differs: {}",
                    w.path
                )));
            }
        }
        Ok(())
    }

    // ---- GC -----------------------------------------------------------------------------------

    /// Delete every layer no pin names. Journals each step. Restart safe.
    pub fn gc(&self) -> Res<GcReport> {
        self.gc_with_fault(None)
    }

    /// As `gc`, stopping at `fault` as if the process died there.
    pub fn gc_with_fault(&self, fault: Option<GcStep>) -> Res<GcReport> {
        let lock = self.lock()?;
        let mut report = GcReport::default();
        for hex in self.layer_names("trees")? {
            if !self.pins_locked(&hex).is_empty() {
                report.kept_pinned.push(hex);
                continue;
            }
            self.remove_layer_locked(&lock, &hex, fault)?;
            report.removed.push(hex);
        }
        // A fully finished sweep leaves nothing to replay.
        let _ = fs::remove_file(self.journal_path());
        Ok(report)
    }

    fn journal(&self, _l: &Lock, op: &str, layer: &str) -> Res<()> {
        let line = serde_json::to_string(&JournalLine {
            op: op.into(),
            layer: layer.into(),
        })
        .map_err(io_other)?;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.journal_path())?;
        writeln!(f, "{line}")?;
        f.sync_all()?;
        Ok(())
    }

    fn remove_layer_locked(&self, l: &Lock, hex: &str, fault: Option<GcStep>) -> Res<()> {
        let crash = |step: GcStep| -> Res<()> {
            if fault == Some(step) {
                Err(CacheRefusal::Io(format!("injected crash at {step:?}")))
            } else {
                Ok(())
            }
        };
        self.journal(l, "intent", hex)?;
        crash(GcStep::AfterIntent)?;
        // Detached by a rename inside `trees/`: a sealed directory keeps its parent.
        let trash = self
            .root
            .join("trees")
            .join(format!(".trash-{hex}.{}", unique()));
        match fs::rename(self.tree_dir(hex), &trash) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        sync_dir(&self.root.join("trees"));
        self.journal(l, "trashed", hex)?;
        crash(GcStep::AfterTrash)?;
        if trash.exists() {
            if fault == Some(GcStep::MidRemove) {
                remove_one_file(&trash);
                return Err(CacheRefusal::Io("injected crash at MidRemove".into()));
            }
            force_remove_tree(&trash)?;
        }
        match fs::remove_file(self.manifest_path(hex)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        crash(GcStep::BeforeDone)?;
        self.journal(l, "done", hex)?;
        let _ = fs::remove_dir(self.pins_dir(hex));
        Ok(())
    }

    /// Finish what a crashed GC began. Runs at `open`, under the lock.
    fn recover_locked(&self, l: &Lock) -> Res<()> {
        let jp = self.journal_path();
        let mut pending: Vec<String> = Vec::new();
        match fs::read_to_string(&jp) {
            Ok(text) => {
                let lines: Vec<&str> = text.split('\n').collect();
                let last = lines.len().saturating_sub(1);
                for (i, line) in lines.iter().enumerate() {
                    if line.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<JournalLine>(line) {
                        Ok(j) => match j.op.as_str() {
                            "intent" => pending.push(j.layer),
                            "done" => pending.retain(|x| x != &j.layer),
                            "trashed" => {}
                            other => {
                                return Err(CacheRefusal::GcJournalCorrupt(format!(
                                    "unknown op {other}"
                                )))
                            }
                        },
                        // A torn final line is a write that never finished.
                        Err(_) if i == last => {}
                        Err(_) => {
                            return Err(CacheRefusal::GcJournalCorrupt(format!(
                                "line {} unreadable",
                                i + 1
                            )))
                        }
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        for hex in pending {
            if parse_digest(&format!("sha256:{hex}")).is_none() {
                return Err(CacheRefusal::GcJournalCorrupt("bad layer name".into()));
            }
            if self.tree_dir(&hex).exists() && !self.pins_locked(&hex).is_empty() {
                // Pinned since the crash. The pin wins, the tree stays.
                continue;
            }
            self.remove_layer_locked(l, &hex, None)?;
        }
        // Everything named `.trash-*` is already detached from the cache.
        for e in fs::read_dir(self.root.join("trees"))? {
            let e = e?;
            if e.file_name().to_string_lossy().starts_with(".trash-") {
                force_remove_tree(&e.path())?;
            }
        }
        // A manifest with no tree is a half-published pair. Publish holds the lock.
        for e in fs::read_dir(self.root.join("manifests"))? {
            let p = e?.path();
            let stem = p
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !self.tree_dir(&stem).exists() {
                let _ = fs::remove_file(&p);
            }
        }
        let _ = fs::remove_file(&jp);
        Ok(())
    }

    /// Remove staging directories whose owner process is gone.
    fn sweep_staging(&self) {
        for sub in ["staging", "trees"] {
            self.sweep_staging_in(&self.root.join(sub));
        }
    }

    fn sweep_staging_in(&self, dir: &Path) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let name = match name.strip_prefix(".stage-") {
                Some(rest) => rest.to_string(),
                None if dir.ends_with("staging") => name,
                None => continue,
            };
            let pid = name.split('-').next().unwrap_or("");
            let alive = pid.parse::<u32>().is_ok() && Path::new("/proc").join(pid).exists();
            if !alive {
                let _ = force_remove_tree(&e.path());
            }
        }
    }
}

// ---- extraction -------------------------------------------------------------------------------

struct Guard {
    deadline: Instant,
    tripped: Cell<Option<&'static str>>,
}

impl Guard {
    fn new(deadline: Instant) -> Rc<Guard> {
        Rc::new(Guard {
            deadline,
            tripped: Cell::new(None),
        })
    }

    fn trip(&self, what: &'static str) -> io::Error {
        self.tripped.set(Some(what));
        io::Error::other(format!("expansion bound: {what}"))
    }
}

/// The time bound directly around the layer's own bytes, under the gzip
/// decoder: a stream that decodes to nothing, or trickles, never returns to a
/// reader above the decoder.
struct DeadlineRead<R> {
    inner: R,
    guard: Rc<Guard>,
}

impl<R: Read> Read for DeadlineRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if Instant::now() >= self.guard.deadline {
            return Err(self.guard.trip("time"));
        }
        match self.inner.read(buf) {
            // A transport timeout set to the same deadline.
            Err(_) if Instant::now() >= self.guard.deadline => Err(self.guard.trip("time")),
            r => r,
        }
    }
}

struct HashRead<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> Read for HashRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

struct BoundRead<R> {
    inner: R,
    guard: Rc<Guard>,
    left: u64,
}

impl<R: Read> Read for BoundRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if Instant::now() >= self.guard.deadline {
            return Err(self.guard.trip("time"));
        }
        let cap = (self.left.saturating_add(1)).min(buf.len() as u64) as usize;
        let n = self.inner.read(&mut buf[..cap])?;
        if n as u64 > self.left {
            return Err(self.guard.trip("bytes"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

struct Counters<'a> {
    limits: &'a ExpansionLimits,
    guard: &'a Guard,
    files: u64,
    bytes: u64,
}

impl<'a> Counters<'a> {
    fn new(limits: &'a ExpansionLimits, guard: &'a Guard) -> Counters<'a> {
        Counters {
            limits,
            guard,
            files: 0,
            bytes: 0,
        }
    }

    fn add_file(&mut self) -> Res<()> {
        self.files += 1;
        if self.files > self.limits.max_files {
            return Err(CacheRefusal::ExpansionExceeded("files"));
        }
        if Instant::now() >= self.guard.deadline {
            return Err(CacheRefusal::ExpansionExceeded("time"));
        }
        Ok(())
    }
    fn add_bytes(&mut self, n: u64) -> Res<()> {
        self.bytes = self.bytes.saturating_add(n);
        if self.bytes > self.limits.max_bytes {
            return Err(CacheRefusal::ExpansionExceeded("bytes"));
        }
        Ok(())
    }
}

/// Expand `file` into the empty `tree`. Hashes the compressed bytes and
/// compares them with `hex` before returning Ok.
fn extract(
    file: File,
    hex: &str,
    limits: &ExpansionLimits,
    deadline: Instant,
    tree: &Path,
) -> Res<()> {
    let guard = Guard::new(deadline);
    let mut c = Counters::new(limits, &guard);
    extract_layer(file, hex, tree, &guard, &mut c, false)?;
    check_on_disk(tree, limits)
}

/// The directories fastenv-ns mounts on. It creates none in a pinned root.
const LAUNCHER_MOUNT_POINTS: [&str; 3] = ["proc", "dev", "tmp"];

/// Expand an image's layers, bottom first, into the one empty `tree`, applying
/// each layer's whiteouts to the layers below it. Every layer's compressed
/// bytes are hashed against its digest. The byte, file and time bounds cover
/// the whole image. A launcher mount point the image lacks is added, so the
/// published manifest covers it. One that is not a directory is refused `unsafe-path`.
fn extract_image<'s>(
    layers: &[ImageLayer],
    limits: &ExpansionLimits,
    deadline: Instant,
    tree: &Path,
    mut open: impl FnMut(&ImageLayer) -> Res<Box<dyn Read + 's>>,
) -> Res<()> {
    let guard = Guard::new(deadline);
    let mut c = Counters::new(limits, &guard);
    for layer in layers {
        let hex = parse_digest(&layer.digest).ok_or(CacheRefusal::MalformedDigest)?;
        // One byte past the manifest's size is enough to make the hash differ.
        let body = open(layer)?.take(layer.size.saturating_add(1));
        extract_layer(body, hex, tree, &guard, &mut c, true)?;
    }
    for name in LAUNCHER_MOUNT_POINTS {
        let dir = tree.join(name);
        match fs::symlink_metadata(&dir) {
            Err(_) => {
                c.add_file()?;
                fs::DirBuilder::new().mode(0o700).create(&dir)?;
            }
            // A link or a file there cannot take the launcher's mount, so the image is refused now, by name,
            // not at launch with no name.
            Ok(m) if !m.is_dir() => {
                return Err(CacheRefusal::UnsafePath(format!(
                    "launcher mount point {name} is not a directory"
                )))
            }
            Ok(_) => {}
        }
    }
    check_on_disk(tree, limits)
}

/// Re-check the bounds on what is really on disk.
fn check_on_disk(tree: &Path, limits: &ExpansionLimits) -> Res<()> {
    let entries = scan(tree)?;
    if entries.iter().map(|e| e.size).sum::<u64>() > limits.max_bytes {
        return Err(CacheRefusal::ExpansionExceeded("bytes"));
    }
    if entries.len() as u64 > limits.max_files {
        return Err(CacheRefusal::ExpansionExceeded("files"));
    }
    Ok(())
}

/// A failed read of a layer: the time bound when it tripped.
fn read_err(guard: &Guard, e: io::Error) -> CacheRefusal {
    match guard.tripped.get() {
        Some(w) => CacheRefusal::ExpansionExceeded(w),
        None => e.into(),
    }
}

/// One layer stream, gzip or plain tar, hashed against `hex`. With `merge`
/// the layer is applied over what `tree` already holds.
fn extract_layer(
    input: impl Read,
    hex: &str,
    tree: &Path,
    guard: &Rc<Guard>,
    c: &mut Counters<'_>,
    merge: bool,
) -> Res<()> {
    let mut input = DeadlineRead {
        inner: input,
        guard: Rc::clone(guard),
    };
    let mut magic = Vec::with_capacity(2);
    (&mut input)
        .take(2)
        .read_to_end(&mut magic)
        .map_err(|e| read_err(guard, e))?;
    let gzip = magic == [0x1f, 0x8b];

    let mut hashed = HashRead {
        inner: io::Cursor::new(magic).chain(input),
        hasher: Sha256::new(),
    };
    // Headers and extension records ride in the stream beside the content.
    let stream_cap = c
        .limits
        .max_bytes
        .saturating_add(c.limits.max_files.saturating_mul(2048))
        .saturating_add(4096);

    let result = {
        let src: Box<dyn Read + '_> = match (gzip, merge) {
            // An image layer may be several gzip members (estargz). Stopping
            // at the first would expand part of the layer.
            (true, true) => Box::new(flate2::read::MultiGzDecoder::new(&mut hashed)),
            (true, false) => Box::new(flate2::read::GzDecoder::new(&mut hashed)),
            (false, _) => Box::new(&mut hashed),
        };
        let bound = BoundRead {
            inner: src,
            guard: Rc::clone(guard),
            left: stream_cap,
        };
        let mut archive = tar::Archive::new(bound);
        let r = unpack_entries(&mut archive, tree, c, guard, merge);
        // Read the stream to its end: this verifies the gzip trailer too.
        let mut rest = archive.into_inner();
        let drained = io::copy(&mut rest, &mut io::sink());
        (r, drained)
    };
    let (r, drained) = result;
    if let Some(what) = guard.tripped.get() {
        return Err(CacheRefusal::ExpansionExceeded(what));
    }
    r?;
    drained.map_err(|e| CacheRefusal::BadArchive(e.to_string()))?;
    // Whatever the decoder left unread still counts toward the digest.
    io::copy(&mut hashed, &mut io::sink()).map_err(|e| read_err(guard, e))?;
    if hex::encode(hashed.hasher.finalize()) != hex {
        return Err(CacheRefusal::BlobDigestMismatch);
    }
    Ok(())
}

fn tar_err(guard: &Guard, e: io::Error) -> CacheRefusal {
    match guard.tripped.get() {
        Some(w) => CacheRefusal::ExpansionExceeded(w),
        None => CacheRefusal::BadArchive(e.to_string()),
    }
}

/// Reduce an archive path to normal components. Anything else is unsafe.
fn clean_rel(raw: &[u8]) -> Res<Vec<String>> {
    if raw.len() > MAX_PATH_BYTES {
        return Err(CacheRefusal::UnsafePath("path too long".into()));
    }
    if raw.contains(&0) {
        return Err(CacheRefusal::UnsafePath("NUL in path".into()));
    }
    let s =
        std::str::from_utf8(raw).map_err(|_| CacheRefusal::UnsafePath("non-UTF-8 path".into()))?;
    let mut out = Vec::new();
    for c in Path::new(s).components() {
        match c {
            Component::Normal(n) => out.push(n.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => return Err(CacheRefusal::UnsafePath("`..` in path".into())),
            Component::RootDir | Component::Prefix(_) => {
                return Err(CacheRefusal::UnsafePath("absolute path".into()))
            }
        }
    }
    if out.len() > MAX_DEPTH {
        return Err(CacheRefusal::UnsafePath("path too deep".into()));
    }
    Ok(out)
}

/// A deliberate fault for the defeat runs. `None` in every real use.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Defeat {
    #[default]
    None,
    /// Refuse an absolute link target, as the cache did before it rewrote one.
    RefuseAbsoluteLinks,
}

impl Defeat {
    /// The grant-host defeat run drives the shipped `fastenv serve`, so it selects the fault by variable. Debug
    /// builds only.
    fn selected() -> Defeat {
        #[cfg(debug_assertions)]
        if std::env::var_os("FASTENV_DEFEAT_REFUSE_ABSOLUTE_LINKS").is_some() {
            return Defeat::RefuseAbsoluteLinks;
        }
        Defeat::None
    }
}

/// The target to write for a link at an entry `parent_depth` directories deep. An absolute `/a/b` becomes `../`
/// repeated `parent_depth` times then `a/b`: inside the job's pinned root, which is the tree, both name the same
/// file, and on the host the relative one cannot leave the tree. A relative target is kept. The result then passes
/// the one rule for every link: it may climb with leading `..` only, never past the tree root, and never use `..`
/// after a name. With that rule every link resolves inside the tree even when links chain, because no `..` is
/// evaluated after a link.
fn check_link_target(raw: &[u8], parent_depth: usize) -> Res<String> {
    if raw.len() > MAX_PATH_BYTES || raw.is_empty() {
        return Err(CacheRefusal::UnsafePath("link target length".into()));
    }
    if raw.contains(&0) {
        return Err(CacheRefusal::UnsafePath("NUL in link target".into()));
    }
    let s = std::str::from_utf8(raw)
        .map_err(|_| CacheRefusal::UnsafePath("non-UTF-8 link target".into()))?;
    let s = match s.strip_prefix('/') {
        None => s.to_string(),
        Some(_) if Defeat::selected() == Defeat::RefuseAbsoluteLinks => {
            return Err(CacheRefusal::UnsafePath("absolute link target".into()));
        }
        Some(rest) => "../".repeat(parent_depth) + rest.trim_start_matches('/'),
    };
    if s.len() > MAX_PATH_BYTES {
        return Err(CacheRefusal::UnsafePath("link target length".into()));
    }
    let (mut up, mut seen_name, mut parts) = (0usize, false, 0usize);
    for c in s.split('/') {
        match c {
            "" | "." => {}
            ".." if !seen_name => up += 1,
            ".." => return Err(CacheRefusal::UnsafePath("`..` after a name in link".into())),
            _ => {
                seen_name = true;
                parts += 1;
            }
        }
    }
    if up > parent_depth {
        return Err(CacheRefusal::UnsafePath(
            "link climbs above the tree".into(),
        ));
    }
    if up + parts == 0 {
        return Err(CacheRefusal::UnsafePath("empty link target".into()));
    }
    Ok(s)
}

/// Remove what the layers below left at `rel`, keeping every path this layer
/// (`current`) wrote. Never follows a link.
fn remove_lower(tree: &Path, rel: &Path, current: &HashSet<PathBuf>) -> Res<()> {
    let path = tree.join(rel);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if !current.contains(rel) {
        force_remove_tree(&path)?;
    } else if meta.is_dir() {
        for e in fs::read_dir(&path)? {
            remove_lower(tree, &rel.join(e?.file_name()), current)?;
        }
    }
    Ok(())
}

/// Whether every ancestor in `parents` is a real directory. A missing one or a
/// file means there is nothing below to delete. A link is refused.
fn parents_present(tree: &Path, parents: &[String]) -> Res<bool> {
    let mut cur = tree.to_path_buf();
    for p in parents {
        cur.push(p);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.is_dir() => {}
            Ok(m) if m.file_type().is_symlink() => {
                return Err(CacheRefusal::UnsafePath(
                    "a parent is not a directory".into(),
                ))
            }
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

/// Apply the whiteout `<parents>/<name>`: `.wh..wh..opq` empties the directory
/// of lower entries, `.wh.<x>` removes the lower `<x>`.
fn apply_whiteout(
    tree: &Path,
    parents: &[String],
    name: &str,
    current: &HashSet<PathBuf>,
) -> Res<()> {
    let dir: PathBuf = parents.iter().collect();
    if !parents_present(tree, parents)? {
        return Ok(());
    }
    if name == ".wh..wh..opq" {
        for e in fs::read_dir(tree.join(&dir))? {
            remove_lower(tree, &dir.join(e?.file_name()), current)?;
        }
        return Ok(());
    }
    let target = &name[".wh.".len()..];
    if matches!(target, "" | "." | "..") || target.starts_with(".wh.") {
        return Err(CacheRefusal::UnsupportedEntry(format!("whiteout {name}")));
    }
    remove_lower(tree, &dir.join(target), current)
}

fn unpack_entries<R: Read>(
    archive: &mut tar::Archive<R>,
    tree: &Path,
    c: &mut Counters<'_>,
    guard: &Guard,
    merge: bool,
) -> Res<()> {
    // What this layer wrote, ancestors included: its whiteouts spare these.
    let mut current: HashSet<PathBuf> = HashSet::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut regular: HashSet<PathBuf> = HashSet::new();
    let entries = archive.entries().map_err(|e| tar_err(guard, e))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| tar_err(guard, e))?;
        if entry.header().entry_type() == tar::EntryType::XGlobalHeader {
            continue;
        }
        let raw = entry.path_bytes().into_owned();
        let parts = clean_rel(&raw)?;
        let Some(name) = parts.last() else {
            continue; // the root entry `./`
        };
        if name.starts_with(".wh.") {
            if !merge {
                return Err(CacheRefusal::UnsupportedEntry(
                    "whiteout (a single layer blob has nothing below to delete)".into(),
                ));
            }
            apply_whiteout(tree, &parts[..parts.len() - 1], name, &current)?;
            continue;
        }
        let rel: PathBuf = parts.iter().collect();
        let dest = tree.join(&rel);
        let kind = entry.header().entry_type();
        let mode = entry.header().mode().unwrap_or(0o644);
        let size = entry.header().size().unwrap_or(0);

        use tar::EntryType as T;
        if merge {
            // This layer's entry replaces a lower one, except that two
            // directories merge. A link or a file on the way is still refused
            // below, so nothing is written or removed through it.
            if parents_present(tree, &parts[..parts.len() - 1]).unwrap_or(false)
                && !current.contains(&rel)
            {
                if let Ok(m) = fs::symlink_metadata(&dest) {
                    if !(m.is_dir() && kind == T::Directory) {
                        force_remove_tree(&dest)?;
                    }
                }
            }
            current.extend(rel.ancestors().map(Path::to_path_buf));
        }
        match kind {
            T::Directory => {
                ensure_parents(tree, &parts[..parts.len() - 1], c)?;
                match fs::symlink_metadata(&dest) {
                    Ok(m) if m.is_dir() => {} // implicit parent, or repeated directory
                    Ok(_) => return Err(CacheRefusal::DuplicateEntry(rel.display().to_string())),
                    Err(_) => {
                        c.add_file()?;
                        fs::DirBuilder::new().mode(0o700).create(&dest)?;
                    }
                }
            }
            T::Regular | T::Continuous => {
                ensure_parents(tree, &parts[..parts.len() - 1], c)?;
                if !seen.insert(rel.clone()) {
                    return Err(CacheRefusal::DuplicateEntry(rel.display().to_string()));
                }
                c.add_file()?;
                c.add_bytes(size)?;
                let exec = mode & 0o111 != 0;
                let mut f = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&dest)
                    .map_err(|e| dup_or_io(e, &rel))?;
                let n = io::copy(&mut entry, &mut f).map_err(|e| tar_err(guard, e))?;
                if n != size {
                    return Err(CacheRefusal::BadArchive("short entry".into()));
                }
                f.set_permissions(fs::Permissions::from_mode(if exec { 0o755 } else { 0o644 }))?;
                regular.insert(rel);
            }
            T::Symlink => {
                ensure_parents(tree, &parts[..parts.len() - 1], c)?;
                let target = entry
                    .link_name_bytes()
                    .ok_or_else(|| CacheRefusal::UnsafePath("symlink without target".into()))?
                    .into_owned();
                let target = check_link_target(&target, parts.len() - 1)?;
                if !seen.insert(rel.clone()) {
                    return Err(CacheRefusal::DuplicateEntry(rel.display().to_string()));
                }
                c.add_file()?;
                symlink(&target, &dest).map_err(|e| dup_or_io(e, &rel))?;
            }
            T::Link => {
                ensure_parents(tree, &parts[..parts.len() - 1], c)?;
                let target = entry
                    .link_name_bytes()
                    .ok_or_else(|| CacheRefusal::UnsafePath("hardlink without target".into()))?
                    .into_owned();
                let tparts = clean_rel(&target)?;
                let trel: PathBuf = tparts.iter().collect();
                if tparts.is_empty() || !regular.contains(&trel) {
                    return Err(CacheRefusal::UnsupportedEntry(
                        "hardlink to anything but an earlier regular file of this layer".into(),
                    ));
                }
                if !seen.insert(rel.clone()) {
                    return Err(CacheRefusal::DuplicateEntry(rel.display().to_string()));
                }
                c.add_file()?;
                fs::hard_link(tree.join(&trel), &dest).map_err(|e| dup_or_io(e, &rel))?;
                regular.insert(rel);
            }
            other => {
                return Err(CacheRefusal::UnsupportedEntry(format!("{other:?}")));
            }
        }
    }
    Ok(())
}

fn dup_or_io(e: io::Error, rel: &Path) -> CacheRefusal {
    if e.kind() == io::ErrorKind::AlreadyExists {
        CacheRefusal::DuplicateEntry(rel.display().to_string())
    } else {
        CacheRefusal::Io(e.to_string())
    }
}

/// Every ancestor must be a real directory inside the tree. A missing one is
/// created. A symlink or file in the way is refused, so nothing is ever
/// written through a link.
fn ensure_parents(tree: &Path, parents: &[String], c: &mut Counters<'_>) -> Res<()> {
    let mut cur = tree.to_path_buf();
    for p in parents {
        cur.push(p);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(CacheRefusal::UnsafePath(
                    "a parent is not a directory".into(),
                ))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                c.add_file()?;
                fs::DirBuilder::new().mode(0o700).create(&cur)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

// ---- manifest scan and finalize -----------------------------------------------------------------

fn scan(tree: &Path) -> io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    scan_into(tree, tree, &mut out)?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn scan_into(root: &Path, dir: &Path, out: &mut Vec<Entry>) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        let rel = p
            .strip_prefix(root)
            .map_err(io::Error::other)?
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF-8 name"))?
            .to_string();
        let m = fs::symlink_metadata(&p)?;
        let mode = m.permissions().mode() & 0o7777;
        if m.file_type().is_symlink() {
            let t = fs::read_link(&p)?;
            out.push(Entry {
                path: rel,
                kind: "symlink".into(),
                mode: 0,
                size: 0,
                sha256: None,
                target: Some(
                    t.to_str()
                        .ok_or_else(|| io::Error::other("non-UTF-8 link"))?
                        .into(),
                ),
            });
        } else if m.is_dir() {
            out.push(Entry {
                path: rel,
                kind: "dir".into(),
                mode,
                size: 0,
                sha256: None,
                target: None,
            });
            scan_into(root, &p, out)?;
        } else if m.is_file() {
            let mut f = File::open(&p)?;
            let mut h = Sha256::new();
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
            }
            out.push(Entry {
                path: rel,
                kind: "file".into(),
                mode,
                size: m.len(),
                sha256: Some(hex::encode(h.finalize())),
                target: None,
            });
        } else {
            out.push(Entry {
                path: rel,
                kind: "other".into(),
                mode,
                size: 0,
                sha256: None,
                target: None,
            });
        }
    }
    Ok(())
}

/// Make the tree read-only (files 0444 or 0555, directories 0555) and build
/// its manifest. Directories are sealed deepest first.
fn finalize_and_scan(tree: &Path, layer: &str) -> Res<ManifestBody> {
    seal(tree)?;
    let entries = scan(tree)?;
    let (mut files, mut bytes) = (0u64, 0u64);
    for e in &entries {
        files += 1;
        bytes += e.size;
    }
    Ok(ManifestBody {
        layer: layer.to_string(),
        files,
        bytes,
        entries,
    })
}

fn seal(dir: &Path) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        let m = fs::symlink_metadata(&p)?;
        if m.is_dir() {
            seal(&p)?;
        } else if m.is_file() {
            let exec = m.permissions().mode() & 0o111 != 0;
            fs::set_permissions(
                &p,
                fs::Permissions::from_mode(if exec { 0o555 } else { 0o444 }),
            )?;
        }
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o555))
}

// ---- file helpers ----------------------------------------------------------------------------------

fn io_other<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::other(e.to_string())
}

fn write_file_atomic(dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!(".tmp-{}", unique()));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, dir.join(name))?;
    sync_dir(dir);
    Ok(())
}

fn sync_dir(dir: &Path) {
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
}

/// Remove a tree whose directories are read-only, without following links.
pub(crate) fn force_remove_tree(path: &Path) -> io::Result<()> {
    fn unlock(p: &Path) {
        if let Ok(m) = fs::symlink_metadata(p) {
            if m.is_dir() {
                let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
                if let Ok(rd) = fs::read_dir(p) {
                    for e in rd.flatten() {
                        unlock(&e.path());
                    }
                }
            }
        }
    }
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(m) if !m.is_dir() => return fs::remove_file(path),
        Ok(_) => {}
    }
    unlock(path);
    fs::remove_dir_all(path)
}

/// Delete the first regular file found, to leave a tree half removed.
fn remove_one_file(dir: &Path) -> bool {
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    for e in rd.flatten() {
        let p = e.path();
        match fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => {
                if remove_one_file(&p) {
                    return true;
                }
            }
            Ok(_) => {
                return fs::remove_file(&p).is_ok();
            }
            Err(_) => {}
        }
    }
    false
}

#[cfg(test)]
mod tests;
