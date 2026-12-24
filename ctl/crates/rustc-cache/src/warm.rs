//! A trunk-only store and the one way into it
//! (`rustc-cache-warm-from-landed-candidate`).
//!
//! A trunk-only store names one repository and one branch, set when the store
//! is made. No wrapper writes such a store. A job reads it, and writes a store
//! of its own. [`warm`] copies a job store's entries in, and only when:
//!
//! - this store's own record says which commit the job built, and that the
//!   build passed. The record is written by [`open_build`] and
//!   [`close_build`], outside the job, in the store the job cannot write;
//! - the branch, read from the repository at that moment, names that commit.
//!
//! No argument says that a commit landed. The caller names a build, and Git
//! answers. Keeping the store read-only inside a job is the job runner's part:
//! a process that can write the store's files needs no wrapper to do it.

// Plan: rustc-cache-warm-from-landed-candidate (forge plan section 4.7 items 1 and 3, section 5 ctl)
// Status: implemented, compile only, untested (Hero Pass mode). `tests/warm_from_landed.rs` was never run. Off unless
//         a store is made trunk-only by name. The feature id is not filed in the plan store. The runner
//         that opens, closes and warms on a hosted store is Platform's (`platform/src/forge/trunk_build.rs`). The read-only attach
//         of the store in the job is FastEnv's.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use crate::store::{self, Meta, Store, COMPRESSED_SUFFIX, META};
use crate::uses;

/// The file that makes a store trunk-only.
pub const TRUNK_FILE: &str = "trunk-only.json";
/// The largest `meta.json` a job's entry may have. It holds rustc's messages.
const META_MAX: u64 = 64 << 20;

/// The branch whose commits may fill the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrunkBinding {
    pub repository: PathBuf,
    /// A full ref name, `refs/heads/<branch>`.
    pub trunk: String,
}

/// One job's build, as the runner recorded it outside the job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildRecord {
    /// The commit the checkout named when the build was opened.
    pub commit: String,
    /// The store the job wrote.
    pub job_store: PathBuf,
    pub outcome: Option<Outcome>,
    /// The entries the job used are recorded in the trunk-only store.
    pub uses_recorded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Passed,
    Failed,
}

/// Why a call on a trunk-only store did nothing.
#[derive(Debug)]
pub enum WarmRefused {
    NotTrunkOnly(PathBuf),
    /// Entries of unknown origin, or another branch's, are already there.
    StoreInUse(String),
    BadArgument(String),
    /// The checkout is not exactly its commit.
    DirtyCheckout(PathBuf),
    UnknownBuild(String),
    /// The build was closed with the other outcome.
    AlreadyClosed(String),
    NotClosed(String),
    DidNotPass(String),
    /// The job's wrapper compiled and never said what it used.
    NoUseRecord(String),
    /// Trunk does not name the build's commit.
    NotTrunk {
        built: String,
        trunk: String,
    },
    Git(String),
    Io(io::Error),
}

impl fmt::Display for WarmRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use WarmRefused::*;
        match self {
            NotTrunkOnly(p) => write!(f, "{} is not a trunk-only store", p.display()),
            StoreInUse(why) => write!(f, "the store cannot become trunk-only: {why}"),
            BadArgument(why) => f.write_str(why),
            DirtyCheckout(p) => write!(
                f,
                "{} has changes or untracked files, so its build is not its commit's",
                p.display()
            ),
            UnknownBuild(id) => write!(f, "no build {id:?} was opened on this store"),
            AlreadyClosed(id) => write!(f, "build {id:?} was closed with another outcome"),
            NotClosed(id) => write!(f, "build {id:?} is not closed"),
            DidNotPass(id) => write!(f, "build {id:?} did not pass"),
            NoUseRecord(id) => write!(
                f,
                "build {id:?} compiled and did not record what it used; run its wrapper with {} set to \
                 the build's commit",
                uses::COMMIT_ENV
            ),
            NotTrunk { built, trunk } => {
                write!(f, "the build is of {built}, and trunk is {trunk}")
            }
            Git(why) => write!(f, "git: {why}"),
            Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for WarmRefused {}

impl From<io::Error> for WarmRefused {
    fn from(e: io::Error) -> Self {
        WarmRefused::Io(e)
    }
}

type Result<T> = std::result::Result<T, WarmRefused>;

/// Whether no build may write `store`. An unreadable binding still counts.
pub fn is_trunk_only(store: &Path) -> bool {
    std::fs::symlink_metadata(store.join(TRUNK_FILE)).is_ok()
}

fn binding(store: &Path) -> Result<TrunkBinding> {
    let bytes = std::fs::read(store.join(TRUNK_FILE))
        .map_err(|_| WarmRefused::NotTrunkOnly(store.to_path_buf()))?;
    serde_json::from_slice(&bytes).map_err(|_| WarmRefused::NotTrunkOnly(store.to_path_buf()))
}

/// Git with none of the caller's repository settings, and no hook that a
/// checkout's own configuration could name for these reads.
fn git(at: &Path, args: &[&str]) -> Result<String> {
    let mut c = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            c.env_remove(name);
        }
    }
    let out = c
        .arg("-C")
        .arg(at)
        .args(["-c", "core.fsmonitor=false"])
        .args(args)
        .output()
        .map_err(|e| WarmRefused::Git(e.to_string()))?;
    if !out.status.success() {
        return Err(WarmRefused::Git(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

fn trunk_commit(b: &TrunkBinding) -> Result<String> {
    // `--verify` on a full ref name: a tag or a file of the same short name
    // is never read in its place.
    git(
        &b.repository,
        &["rev-parse", "--verify", &format!("{}^{{commit}}", b.trunk)],
    )
}

/// Make `store` trunk-only, bound to `trunk` in `repository`. Repeating the
/// same call changes nothing.
pub fn make_trunk_only(store: &Path, repository: &Path, trunk: &str) -> Result<()> {
    let ok = trunk
        .strip_prefix("refs/heads/")
        .is_some_and(|b| !b.is_empty() && !b.contains([' ', '^', '~', ':', '@']));
    if !ok {
        return Err(WarmRefused::BadArgument(format!(
            "trunk {trunk:?} is not a full branch name (refs/heads/<branch>)"
        )));
    }
    let want = TrunkBinding {
        repository: repository.canonicalize()?,
        trunk: trunk.to_string(),
    };
    if is_trunk_only(store) {
        return if binding(store)? == want {
            Ok(())
        } else {
            Err(WarmRefused::StoreInUse(
                "it is bound to another branch".into(),
            ))
        };
    }
    if !crate::evict::entries(store).is_empty() {
        return Err(WarmRefused::StoreInUse(
            "it holds entries, and nothing says which builds wrote them".into(),
        ));
    }
    trunk_commit(&want)?;
    let bytes = serde_json::to_vec_pretty(&want).map_err(io::Error::from)?;
    Ok(uses::write_whole(&store.join(TRUNK_FILE), &bytes)?)
}

fn build_path(store: &Path, id: &str) -> Result<PathBuf> {
    let plain = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if !plain {
        return Err(WarmRefused::BadArgument(format!(
            "build id {id:?} is not letters, digits, '-' or '_'"
        )));
    }
    Ok(store.join("builds").join(format!("{id}.json")))
}

fn read_build(store: &Path, id: &str) -> Result<BuildRecord> {
    let bytes = std::fs::read(build_path(store, id)?)
        .map_err(|_| WarmRefused::UnknownBuild(id.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|_| WarmRefused::UnknownBuild(id.to_string()))
}

fn write_build(store: &Path, id: &str, b: &BuildRecord) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(b).map_err(io::Error::from)?;
    Ok(uses::write_whole(&build_path(store, id)?, &bytes)?)
}

/// The builds whose uses are not recorded yet, each with its commit.
pub fn unsettled_builds(store: &Path) -> std::result::Result<Vec<(String, String)>, String> {
    let rd = match std::fs::read_dir(store.join("builds")) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    let mut out = Vec::new();
    for e in rd {
        let name = e.map_err(|e| e.to_string())?.file_name();
        let name = name.to_string_lossy();
        let Some(id) = name.strip_suffix(".json").filter(|n| !n.starts_with('.')) else {
            continue;
        };
        let b = read_build(store, id).map_err(|e| e.to_string())?;
        if !b.uses_recorded {
            out.push((id.to_string(), b.commit));
        }
    }
    out.sort();
    Ok(out)
}

/// Open a build of the commit `checkout` has checked out, before the job
/// starts. `job_store` is created and must not exist. Returns the commit,
/// which the job's wrapper needs as [`uses::COMMIT_ENV`].
pub fn open_build(store: &Path, id: &str, checkout: &Path, job_store: &Path) -> Result<String> {
    binding(store)?;
    let record = build_path(store, id)?;
    if record.exists() {
        return Err(WarmRefused::BadArgument(format!(
            "build {id:?} was opened before"
        )));
    }
    let commit = git(checkout, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    if !git(
        checkout,
        &["status", "--porcelain", "--untracked-files=all"],
    )?
    .is_empty()
    {
        return Err(WarmRefused::DirtyCheckout(checkout.to_path_buf()));
    }
    std::fs::create_dir(job_store).map_err(|e| {
        WarmRefused::BadArgument(format!(
            "cannot create the job's store {}: {e}",
            job_store.display()
        ))
    })?;
    let job_store = job_store.canonicalize()?;
    let shared = store.canonicalize()?;
    if job_store.starts_with(&shared) || shared.starts_with(&job_store) {
        let _ = std::fs::remove_dir(&job_store);
        return Err(WarmRefused::BadArgument(
            "the job's store and the trunk-only store must not hold each other".into(),
        ));
    }
    write_build(
        store,
        id,
        &BuildRecord {
            commit: commit.clone(),
            job_store,
            outcome: None,
            uses_recorded: false,
        },
    )?;
    Ok(commit)
}

/// Close a build with its outcome, once nothing of the job is alive, and
/// record which of this store's entries it used. Every build is closed: a
/// ticket's and a failed one too. A repeat with the same outcome is allowed.
///
/// The keys come from the job, so a job can only claim uses for its own
/// commit. That keeps entries, and never frees one.
pub fn close_build(store: &Path, id: &str, outcome: Outcome) -> Result<BuildRecord> {
    binding(store)?;
    let mut b = read_build(store, id)?;
    if b.outcome.is_some_and(|o| o != outcome) {
        return Err(WarmRefused::AlreadyClosed(id.to_string()));
    }
    b.outcome = Some(outcome);
    write_build(store, id, &b)?;
    uses::record_job(store, &b.job_store, &b.commit).map_err(|e| match e.kind() {
        io::ErrorKind::InvalidInput => WarmRefused::NoUseRecord(id.to_string()),
        _ => WarmRefused::Io(e),
    })?;
    b.uses_recorded = true;
    write_build(store, id, &b)?;
    Ok(b)
}

/// What one warm-up copied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Warmed {
    pub added: u64,
    pub added_bytes: u64,
    /// Already in the store. An entry is never replaced.
    pub present: u64,
    /// Not a whole, plain entry, so not copied.
    pub refused: u64,
}

/// Copy the entries of the closed, passed build `id` into the store, when
/// trunk names its commit right now.
pub fn warm(store: &Path, id: &str) -> Result<Warmed> {
    let bound = binding(store)?;
    let b = read_build(store, id)?;
    match b.outcome {
        None => return Err(WarmRefused::NotClosed(id.to_string())),
        Some(Outcome::Failed) => return Err(WarmRefused::DidNotPass(id.to_string())),
        Some(Outcome::Passed) if !b.uses_recorded => {
            return Err(WarmRefused::NotClosed(id.to_string()))
        }
        Some(Outcome::Passed) => {}
    }
    let trunk = trunk_commit(&bound)?;
    if trunk != b.commit {
        return Err(WarmRefused::NotTrunk {
            built: b.commit,
            trunk,
        });
    }
    let mut out = Warmed::default();
    for (key, dir) in job_entries(&b.job_store)? {
        if Store::new(store).lookup(&key).is_some() {
            uses::record_use(store, &key, Some(&b.commit))?;
            out.present += 1;
            continue;
        }
        match copy_entry(&dir, store, &key) {
            Ok(Some((bytes, stamp))) => {
                uses::record_stored(store, &key, &b.commit, stamp)?;
                out.added += 1;
                out.added_bytes += bytes;
            }
            Ok(None) => out.present += 1,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => out.refused += 1,
            Err(e) => return Err(e.into()),
        }
    }
    let _ = crate::evict::maybe_evict(store);
    Ok(out)
}

fn real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// Every `entries/<aa>/<key>` that is a real directory with a real key.
fn job_entries(job_store: &Path) -> Result<Vec<(String, PathBuf)>> {
    let root = job_store.join("entries");
    let mut out = Vec::new();
    if !real_dir(&root) {
        return Ok(out);
    }
    for shard in std::fs::read_dir(&root)? {
        let shard = shard?.path();
        if !real_dir(&shard) {
            continue;
        }
        for e in std::fs::read_dir(&shard)? {
            let dir = e?.path();
            let key = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if uses::is_key(key) && shard.ends_with(&key[..2]) && real_dir(&dir) {
                out.push((key.to_string(), dir));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Open a file a job wrote: a plain file, never through a link and never a
/// pipe that would block.
fn open_plain(p: &Path) -> io::Result<std::fs::File> {
    let bad = |_| io::Error::from(io::ErrorKind::InvalidData);
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)
        .map_err(bad)?;
    if f.metadata()?.is_file() {
        Ok(f)
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

/// Copy one job entry in, file by file, and make it visible by one rename.
/// `None` when another process stored the key first. `InvalidData` when the
/// entry is not whole and plain.
fn copy_entry(dir: &Path, store: &Path, key: &str) -> io::Result<Option<(u64, SystemTime)>> {
    let mut text = Vec::new();
    open_plain(&dir.join(META))?
        .take(META_MAX)
        .read_to_end(&mut text)?;
    let meta: Meta =
        serde_json::from_slice(&text).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    if meta.outputs.is_empty()
        || !meta
            .outputs
            .iter()
            .all(|o| store::plain_output_name(o) && o != META)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let tmp = store
        .join("tmp")
        .join(format!("warm-{}-{}", std::process::id(), &key[..16]));
    std::fs::create_dir_all(&tmp)?;
    let result = (|| {
        let mut bytes = 0;
        for name in &meta.outputs {
            let packed = format!("{name}{COMPRESSED_SUFFIX}");
            let name = if std::fs::symlink_metadata(dir.join(&packed)).is_ok() {
                &packed
            } else {
                name
            };
            let mut from = open_plain(&dir.join(name))?;
            let to = tmp.join(name);
            // Always a new inode: the job may still hold the old one.
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&to)?;
            if !store::reflink(&from, &file) {
                io::copy(&mut from, &mut file)?;
            }
            bytes += file.metadata()?.len();
            store::set_readonly(&to)?;
        }
        std::fs::write(tmp.join(META), &text)?;
        let stamp = SystemTime::now();
        std::fs::File::open(tmp.join(META))?.set_modified(stamp)?;
        let dest = Store::new(store).entry_dir(key);
        std::fs::create_dir_all(dest.parent().expect("entry has a parent"))?;
        match std::fs::rename(&tmp, &dest) {
            Ok(()) => Ok(Some((bytes, stamp))),
            Err(_) if dest.exists() => Ok(None),
            Err(e) => Err(e),
        }
    })();
    if !matches!(result, Ok(Some(_))) {
        crate::evict::remove_tree(&tmp);
    }
    result
}
