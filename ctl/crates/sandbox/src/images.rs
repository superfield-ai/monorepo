//! Superseded sandbox images are removed (`ctl-docker-image-retention`), and
//! a tag a live run holds is never one of them
//! (`ctl-sandbox-build-prunes-live-run-tags`).
//!
//! [`crate::resolve_image_in`] tags every build `forge-sandbox/<fnv of the
//! Dockerfile bytes>`. A Dockerfile edit therefore leaves the old tag behind,
//! about 3.9 GB each, and nothing removed it. The retention policy is one
//! rule: after a build, and under `forgectl ci prune`, every `forge-sandbox/*`
//! tag except the ones the current Dockerfiles resolve to, and the ones a
//! live run holds, is removed. A tag a container still uses is kept too:
//! `docker rmi` refuses it (no `-f` here), and the refusal is read as "keep",
//! never as an error.
//!
//! A hold ([`ImageHold`]) covers the gap docker's refusal leaves: a run that
//! resolved its tag and has no container yet. On 27 October 2026 a build for
//! one branch removed the tag another run had resolved a moment before, and
//! that run failed with `No such image`. A hold is a file in the hold
//! directory, `flock`ed by the process that took it. The kernel drops the lock
//! when that process exits by any path, a crash or `kill -9` included, so a
//! dead holder holds nothing and its file is swept by the next prune. A prune
//! takes the directory's gate exclusively while it reads the holds and removes
//! tags. Taking a hold takes the same gate shared, so a hold is either seen by
//! a prune or taken after it, and a resolver takes its hold before it builds.
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Repository prefix of every tag [`crate::resolve_image_in`] builds.
pub const SANDBOX_IMAGE_PREFIX: &str = "forge-sandbox/";

/// What a prune did, or with `dry_run` would do.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ImagePrune {
    /// Superseded tags that were (or would be) removed.
    pub removed: Vec<String>,
    /// Superseded tags docker refused to remove, with its reason (in use).
    pub kept: Vec<(String, String)>,
}

/// The tag a Dockerfile's bytes resolve to.
pub(crate) fn tag_for_bytes(bytes: &[u8]) -> String {
    format!("{SANDBOX_IMAGE_PREFIX}{:016x}", crate::fnv1a(bytes))
}

/// The tag an `image` spec resolves to, without building it. `None` when the
/// spec is not a `dockerfile:` one or its file cannot be read. Paths resolve
/// against `dir` the way [`crate::resolve_image_in`] resolves them.
pub fn current_tag(image: &str, dir: Option<&str>) -> Option<String> {
    let spec = image.strip_prefix(crate::DOCKERFILE_PREFIX)?;
    let path = spec.split_once(':').map_or(spec, |(p, _)| p);
    let path = match dir {
        Some(base) => Path::new(base).join(path),
        None => path.into(),
    };
    std::fs::read(path).ok().map(|b| tag_for_bytes(&b))
}

/// Of the `listed` image references, the sandbox ones not in `keep`.
/// A reference is `repo:tag`; `keep` names repos (`forge-sandbox/<hash>`) or
/// full references, and either spelling protects the image.
pub fn superseded(listed: &[String], keep: &[String]) -> Vec<String> {
    superseded_in(SANDBOX_IMAGE_PREFIX, listed, keep)
}

/// [`superseded`] over the repositories under `prefix`.
fn superseded_in(prefix: &str, listed: &[String], keep: &[String]) -> Vec<String> {
    let mut out: Vec<String> = listed
        .iter()
        .filter(|r| r.starts_with(prefix))
        .filter(|r| !names_any(keep, r))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Does one of `names` (a repo or a full reference) name `reference`?
fn names_any(names: &[String], reference: &str) -> bool {
    let repo = reference
        .rsplit_once(':')
        .map_or(reference, |(repo, _)| repo);
    names.iter().any(|n| n == repo || n == reference)
}

/// The policy over an injected docker: `list` names every image reference,
/// `rmi` removes one and returns docker's refusal on failure.
pub fn prune_with(
    keep: &[String],
    dry_run: bool,
    list: &dyn Fn() -> Vec<String>,
    rmi: &dyn Fn(&str) -> Result<(), String>,
) -> ImagePrune {
    prune_policy(SANDBOX_IMAGE_PREFIX, keep, &[], dry_run, list, rmi)
}

/// [`prune_with`] under `prefix`, keeping every tag in `held` as well and
/// saying so in [`ImagePrune::kept`].
fn prune_policy(
    prefix: &str,
    keep: &[String],
    held: &[String],
    dry_run: bool,
    list: &dyn Fn() -> Vec<String>,
    rmi: &dyn Fn(&str) -> Result<(), String>,
) -> ImagePrune {
    let mut report = ImagePrune::default();
    for image in superseded_in(prefix, &list(), keep) {
        if names_any(held, &image) {
            report.kept.push((image, HELD_REASON.to_string()));
            continue;
        }
        if dry_run {
            report.removed.push(image);
            continue;
        }
        match rmi(&image) {
            Ok(()) => report.removed.push(image),
            Err(why) => report.kept.push((image, why)),
        }
    }
    report
}

/// Why [`ImagePrune::kept`] names a tag a live run holds.
pub const HELD_REASON: &str = "held by a live run (image hold)";

fn docker_list(prefix: &str) -> Vec<String> {
    let out = Command::new("docker")
        .args(["image", "ls", "--format", "{{.Repository}}:{{.Tag}}"])
        .args(["--filter", &format!("reference={prefix}*")])
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    }
}

fn docker_rmi(image: &str) -> Result<(), String> {
    let out = Command::new("docker")
        .args(["rmi", image])
        .output()
        .map_err(|e| format!("cannot run docker rmi: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Remove every superseded `forge-sandbox/*` image from the local docker,
/// keeping the ones named in `keep` and every tag a live run holds. Never
/// forces, so an image a container uses stays. When the holds cannot be read
/// it removes nothing and says why for each tag it would have removed.
pub fn prune_superseded(keep: &[String], dry_run: bool) -> ImagePrune {
    match Retention::system() {
        Ok(retention) => retention.prune_docker(keep, dry_run),
        Err(why) => refuse_all(SANDBOX_IMAGE_PREFIX, keep, &why, &|| {
            docker_list(SANDBOX_IMAGE_PREFIX)
        }),
    }
}

/// Fail closed: a prune that cannot read the holds removes nothing.
fn refuse_all(
    prefix: &str,
    keep: &[String],
    why: &str,
    list: &dyn Fn() -> Vec<String>,
) -> ImagePrune {
    ImagePrune {
        removed: Vec::new(),
        kept: superseded_in(prefix, &list(), keep)
            .into_iter()
            .map(|image| {
                (
                    image,
                    format!("not removed, the image holds are unreadable: {why}"),
                )
            })
            .collect(),
    }
}

// --- Holds (`ctl-sandbox-build-prunes-live-run-tags`) ---

/// The gate file in the hold directory. A prune locks it exclusively; taking
/// a hold locks it shared.
const GATE_FILE: &str = ".prune.lock";
/// Every hold file ends in this.
const HOLD_SUFFIX: &str = ".hold";

/// The longest a hold or a prune waits for the gate. A prune removes tags one
/// by one, so the bound is generous, and a gate held past it is refused by name
/// (`flowd-tenant-isolation-and-merge-lock-leak`).
pub const GATE_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

static NEXT_HOLD: AtomicU64 = AtomicU64::new(0);

/// The directory where holds live. Every process that resolves or prunes
/// sandbox images on this host under the same state home uses the same one.
#[derive(Debug, Clone)]
pub struct ImageHolds {
    dir: PathBuf,
}

/// One live run's claim on a tag. Dropping it releases the claim, and so does
/// the end of the process that took it, by any path.
#[derive(Debug)]
pub struct ImageHold {
    tag: String,
    path: PathBuf,
    // Holds the `flock` for as long as the hold lives.
    _file: File,
}

impl ImageHold {
    /// The tag this hold keeps.
    pub fn tag(&self) -> &str {
        &self.tag
    }
}

impl Drop for ImageHold {
    fn drop(&mut self) {
        // The file goes first, then the lock with the descriptor. A prune
        // that opened the file in between sees it locked and keeps the tag
        // once more, which is the safe side.
        let _ = std::fs::remove_file(&self.path);
    }
}

impl ImageHolds {
    /// Holds kept in `dir`.
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        ImageHolds { dir: dir.into() }
    }

    /// The host's hold directory: `$XDG_STATE_HOME/forge-sandbox/image-holds`,
    /// or `~/.local/state/forge-sandbox/image-holds`.
    pub fn system() -> Result<Self, String> {
        let state = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
            Some(state) => PathBuf::from(state),
            None => match std::env::var_os("HOME").filter(|v| !v.is_empty()) {
                Some(home) => PathBuf::from(home).join(".local/state"),
                None => {
                    return Err("neither XDG_STATE_HOME nor HOME is set, so there is no \
                                directory for sandbox image holds"
                        .to_string())
                }
            },
        };
        Ok(Self::at(state.join("forge-sandbox/image-holds")))
    }

    /// The directory itself.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn gate(&self) -> Result<File, String> {
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| format!("cannot create {}: {e}", self.dir.display()))?;
        let path = self.dir.join(GATE_FILE);
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))
    }

    /// Hold `tag` until the returned [`ImageHold`] drops or this process
    /// ends. Waits while a prune is removing tags.
    pub fn hold(&self, tag: &str) -> Result<ImageHold, String> {
        self.hold_waiting(tag, GATE_WAIT)
    }

    /// [`Self::hold`] that waits at most `wait` for a prune to finish.
    pub fn hold_waiting(&self, tag: &str, wait: std::time::Duration) -> Result<ImageHold, String> {
        let gate = self.gate()?;
        crate::bounded_lock::lock_bounded(
            &gate,
            crate::bounded_lock::LockMode::Shared,
            wait,
            &self.dir.join(GATE_FILE),
        )?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = self.dir.join(format!(
            "{}-{}-{nanos}{HOLD_SUFFIX}",
            std::process::id(),
            NEXT_HOLD.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        let locked = file
            .lock()
            .and_then(|()| file.write_all(format!("{tag}\n").as_bytes()));
        if let Err(e) = locked {
            let _ = std::fs::remove_file(&path);
            return Err(format!("cannot hold {tag} in {}: {e}", path.display()));
        }
        drop(gate);
        Ok(ImageHold {
            tag: tag.to_string(),
            path,
            _file: file,
        })
    }

    /// Lock the gate exclusively and read the tags live holders hold. A hold
    /// file nobody locks belongs to a holder that is gone: it is removed. The
    /// gate stays locked until the returned file drops.
    fn held_tags(&self) -> Result<(File, Vec<String>), String> {
        let gate = self.gate()?;
        crate::bounded_lock::lock_bounded(
            &gate,
            crate::bounded_lock::LockMode::Exclusive,
            GATE_WAIT,
            &self.dir.join(GATE_FILE),
        )?;
        let entries = std::fs::read_dir(&self.dir)
            .map_err(|e| format!("cannot read {}: {e}", self.dir.display()))?;
        let mut held = Vec::new();
        for entry in entries {
            let path = entry
                .map_err(|e| format!("cannot read {}: {e}", self.dir.display()))?
                .path();
            if !path.to_string_lossy().ends_with(HOLD_SUFFIX) {
                continue;
            }
            let file = match File::open(&path) {
                Ok(file) => file,
                // Released between the listing and the open.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
            };
            match file.try_lock() {
                Ok(()) => {
                    let _ = std::fs::remove_file(&path);
                }
                Err(TryLockError::WouldBlock) => {
                    let tag = std::fs::read_to_string(&path)
                        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                    held.push(tag.trim().to_string());
                }
                Err(TryLockError::Error(e)) => {
                    return Err(format!("cannot lock {}: {e}", path.display()))
                }
            }
        }
        held.sort();
        held.dedup();
        Ok((gate, held))
    }
}

/// Holds this process keeps until it exits, for callers of
/// [`crate::resolve_image_in`] that never say when their run ends.
static PROCESS_HOLDS: Mutex<Vec<ImageHold>> = Mutex::new(Vec::new());

/// Keep `hold` until this process exits. One hold per tag is enough, so a
/// second one for the same tag is released at once.
pub(crate) fn keep_for_process(hold: ImageHold) {
    let mut kept = PROCESS_HOLDS.lock().unwrap_or_else(|e| e.into_inner());
    if !kept.iter().any(|h| h.tag == hold.tag) {
        kept.push(hold);
    }
}

/// The retention rule over one image namespace and one hold directory.
/// Production uses [`Retention::system`]; a test names a prefix of its own so
/// it never touches the host's `forge-sandbox/*` tags.
#[derive(Debug, Clone)]
pub struct Retention {
    /// Repository prefix every built tag carries.
    pub prefix: String,
    /// Where the holds live.
    pub holds: ImageHolds,
}

impl Retention {
    /// `forge-sandbox/` and the host's hold directory.
    pub fn system() -> Result<Self, String> {
        Ok(Retention {
            prefix: SANDBOX_IMAGE_PREFIX.to_string(),
            holds: ImageHolds::system()?,
        })
    }

    /// The tag a Dockerfile's bytes resolve to under this prefix.
    pub fn tag_for_bytes(&self, bytes: &[u8]) -> String {
        format!("{}{:016x}", self.prefix, crate::fnv1a(bytes))
    }

    /// The policy over an injected docker, honouring the holds. Removes
    /// nothing when the holds cannot be read.
    pub fn prune(
        &self,
        keep: &[String],
        dry_run: bool,
        list: &dyn Fn() -> Vec<String>,
        rmi: &dyn Fn(&str) -> Result<(), String>,
    ) -> ImagePrune {
        match self.holds.held_tags() {
            Ok((gate, held)) => {
                let report = prune_policy(&self.prefix, keep, &held, dry_run, list, rmi);
                drop(gate);
                report
            }
            Err(why) => refuse_all(&self.prefix, keep, &why, list),
        }
    }

    /// [`Self::prune`] against the local docker.
    pub fn prune_docker(&self, keep: &[String], dry_run: bool) -> ImagePrune {
        let prefix = self.prefix.clone();
        self.prune(keep, dry_run, &move || docker_list(&prefix), &docker_rmi)
    }
}
