// agent_volume_wire.rs — the native agent volume frames of fastenv's version 1 wire protocol (feature
// `ctl-native-agent-volume-wire`, fastenv side).
//
// Canonical docs:
//   - crates/fastenv/docs/service-seam.md, "The native agent volume frames, as implemented"
//   - ctl/docs/architecture.md, "The native agent sandbox" (the client, `native_agent_volume_wire.rs`)
//
// Intent: let ctl create the two provider volumes of a native agent turn (an isolated copy of the approved
//         worktree and an empty login home), remove them on every end, and find and remove the ones a dead
//         process left behind.
// Approach: four queries `{protocol, query, token, ...}` of the `agent_endpoint` family. They name no scope:
//   a volume belongs to the presenting principal and to nothing else.
//   - `agent_volume_create {name, quota_bytes}` makes an empty volume with a byte quota. A name that is not
//     `ctl-agent-` plus letters, digits, `-` and `_`, a quota of zero or over `MAX_VOLUME_BYTES`, a volume
//     that exists and a principal over `MAX_VOLUMES` are each refused by name.
//   - `agent_volume_put {name, path, kind, ...}` adds one entry. A file arrives in chunks of at most
//     `MAX_CHUNK_BYTES`, each at the offset the file has reached. A path outside the volume, a secret path,
//     a path through a symlink, a symlink whose target leaves the volume, a byte total over the quota and an
//     entry count over `MAX_ENTRIES` are each refused by name. Nothing is truncated or clamped.
//   - `agent_volume_remove {name}` removes the volume. An absent volume has nothing to remove.
//   - `agent_volume_list {prefix}` lists the presenting principal's volumes under `prefix`. The restart reaper
//     is this frame and `agent_volume_remove`.
//   - Every frame is scoped to the presenting principal. A volume of another principal is absent: it is not
//     listed, not written and not removed.
//   - A server not configured with `Config::agent_volumes` lists none of the four and refuses each by name.
// Status: advisory. Driven at fixture tier against the real server, a real socket and a real directory.
//         No mount of a volume into a job exists. See the service-seam section.

use std::fs;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rustix::fs::{AtFlags, FileType, Mode, OFlags, CWD};
use rustix::io::Errno;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::backend::Refusal;

/// The volume queries, in the order of the frames.
pub const AGENT_VOLUME_QUERIES: [&str; 5] = [
    "agent_volume_create",
    "agent_volume_put",
    "agent_volume_remove",
    "agent_volume_list",
    "agent_volume_read",
];
/// The one secret path a login-home volume admits: the vendor login, as the owner-run delivery step writes it
/// (`ctl/crates/agent/src/presets.rs`, `credential_paths`). Exact, case-sensitive, a `file` only. No other
/// secret path is admitted in any volume, and this one is refused in a worktree-copy volume.
pub const LOGIN_FILE_PATH: &str = ".claude/.credentials.json";
/// The volume roles. A worktree copy is the default.
pub const ROLE_WORKTREE: &str = "worktree";
pub const ROLE_LOGIN: &str = "login";
/// The most tree entries one `agent_volume_read` answer carries, and the byte estimate that also stops a page.
pub const MAX_READ_ENTRIES: usize = 1000;
pub const MAX_READ_PAGE_BYTES: usize = 512 * 1024;
/// Every volume name starts with this, so a restart can find the ones a dead turn left.
pub const VOLUME_PREFIX: &str = "ctl-agent-";
/// The largest quota a volume can be created with (the worktree copy bound).
pub const MAX_VOLUME_BYTES: u64 = 4 << 30;
/// The most entries one volume holds.
pub const MAX_ENTRIES: u64 = 200_000;
/// The most volumes one principal holds at once.
pub const MAX_VOLUMES: usize = 64;
/// The most file bytes one `agent_volume_put` carries. Hex doubles it under the 1 MiB frame bound.
pub const MAX_CHUNK_BYTES: usize = 256 * 1024;
/// The longest volume name.
pub const MAX_NAME_BYTES: usize = 128;
/// The longest entry path.
pub const MAX_PATH_BYTES: usize = 4096;

pub fn is_agent_volume_query(q: &str) -> bool {
    AGENT_VOLUME_QUERIES.contains(&q)
}

/// Switches that turn one protection off so a test can show it is load-bearing. Debug builds only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VolumeDefeat {
    #[default]
    None,
    /// `agent_volume_list` lists nothing, so a restart reaper finds no leftover.
    ListNothing,
    /// The login file is admitted in every volume, so the worktree copy takes it too. Shows the role check is
    /// load-bearing.
    AdmitLoginEverywhere,
    /// A read opens the file by path again, following a link a live job swapped in after the walk. Shows
    /// the descriptor open is load-bearing.
    OpenByPath,
}

/// Why a frame was not served.
#[derive(Debug)]
pub enum VolumeFail {
    Refused(Refusal),
    Failed(String),
}

fn refuse(field: &str, reason: &str) -> VolumeFail {
    VolumeFail::Refused(Refusal::new(field, reason, Some(field)))
}

fn failed(what: &str, e: impl std::fmt::Display) -> VolumeFail {
    VolumeFail::Failed(format!("{what}: {e}"))
}

/// One writer at a time: the quota and entry counts are read, checked and written back under it.
static LOCK: Mutex<()> = Mutex::new(());

/// The directory every principal's volumes live under: `<root>/<sha256 of the principal>/<name>/`.
pub struct VolumeStore {
    root: PathBuf,
    defeat: VolumeDefeat,
    /// Test hook: runs on the tree after a read's walk and before its opens, where a live job could swap a
    /// file for a symlink.
    #[cfg(test)]
    between_walk_and_open: Option<TreeHook>,
}

/// A test hook on a volume's tree.
#[cfg(test)]
type TreeHook = Box<dyn Fn(&Path) + Send + Sync>;

/// Open the directory `name` under `dir` without following a link at it.
fn open_dir_at<Fd: AsFd, P: rustix::path::Arg>(dir: Fd, name: P) -> Result<OwnedFd, Errno> {
    rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// Open the volume's tree directory. It is fastenv's own, and never a link.
fn open_volume_tree(tree: &Path) -> Result<OwnedFd, VolumeFail> {
    open_dir_at(CWD, tree).map_err(|e| failed("the volume", e))
}

/// The kind of what an `lstat` of `name` under `dir` found, to name a refusal the open already made.
fn kind_at<Fd: AsFd>(dir: Fd, name: &str) -> Option<FileType> {
    rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
        .ok()
        .map(|st| FileType::from_raw_mode(st.st_mode))
}

/// Open the regular file `rel` of a walked tree for reading. Every directory on the way and the file
/// itself is opened relative to the descriptor before it with `O_NOFOLLOW`, and the file check runs on
/// the opened descriptor, so a symlink swapped in after the walk is refused and never followed.
fn open_walked_file(tree: &Path, rel: &str) -> Result<fs::File, VolumeFail> {
    let comps: Vec<&str> = rel.split('/').collect();
    let mut dir = open_volume_tree(tree)?;
    for c in &comps[..comps.len() - 1] {
        dir = open_dir_at(&dir, *c).map_err(|e| match e {
            Errno::LOOP | Errno::NOTDIR => refuse(
                "read-symlink",
                &format!("{rel:?} passes through a symlink; a symlink is never read back"),
            ),
            e => failed("the copy", e),
        })?;
    }
    let leaf = comps[comps.len() - 1];
    // O_NONBLOCK: a fifo swapped in is refused below, never waited on.
    let fd = rustix::fs::openat(
        &dir,
        leaf,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| match e {
        Errno::LOOP => refuse(
            "read-symlink",
            &format!("{rel:?} is a symlink; a symlink is never read back"),
        ),
        e => failed("the file", e),
    })?;
    let st = rustix::fs::fstat(&fd).map_err(|e| failed("the file", e))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(refuse(
            "read-not-file",
            &format!("{rel:?} is not a regular file"),
        ));
    }
    Ok(fs::File::from(fd))
}

fn is_secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    matches!(
        n.as_str(),
        ".env"
            | ".ssh"
            | ".aws"
            | ".gnupg"
            | ".netrc"
            | ".git-credentials"
            | ".npmrc"
            | ".pypirc"
            | ".docker"
            | ".kube"
            | "credentials"
            | "credentials.json"
            | ".credentials.json"
            | "id_rsa"
            | "id_dsa"
            | "id_ecdsa"
            | "id_ed25519"
    ) || n.starts_with(".env.")
        || n.ends_with(".pem")
        || n.ends_with(".key")
        || n.ends_with(".p12")
        || n.ends_with(".pfx")
}

/// A volume name or a prefix of one: `ctl-agent-` then letters, digits, `-` and `_`.
fn valid_name_chars(name: &str) -> bool {
    name.starts_with(VOLUME_PREFIX)
        && name.len() <= MAX_NAME_BYTES
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Split a volume-relative path into components. `..`, an absolute path, an empty or `.` component, a NUL and
/// a secret name are each refused by name.
fn components_of(path: &str) -> Result<Vec<String>, VolumeFail> {
    components_checked(path, false)
}

/// As `components_of`. `login_file` skips the secret check for the path `LOGIN_FILE_PATH` and for nothing else.
fn components_checked(path: &str, login_file: bool) -> Result<Vec<String>, VolumeFail> {
    let login_file = login_file && path == LOGIN_FILE_PATH;
    if path.is_empty() || path.len() > MAX_PATH_BYTES || path.contains('\0') {
        return Err(refuse(
            "path-escape",
            "an entry path is 1 to 4096 bytes with no NUL",
        ));
    }
    let mut out = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." | ".." => {
                return Err(refuse(
                    "path-escape",
                    &format!("{path:?} is absolute or holds an empty, `.` or `..` component"),
                ))
            }
            c if c.len() > 255 => {
                return Err(refuse("path-escape", "a component is over 255 bytes"))
            }
            c if is_secret_name(c) && !login_file => {
                return Err(refuse(
                    "path-secret",
                    &format!("{path:?} names a secret `{c}`; it is never stored in a volume"),
                ))
            }
            c => out.push(c.to_owned()),
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy)]
struct Meta {
    quota: u64,
    used: u64,
    entries: u64,
    login: bool,
}

impl Meta {
    fn read(vol: &Path) -> Result<Meta, VolumeFail> {
        let text = fs::read_to_string(vol.join("meta.json"))
            .map_err(|e| failed("the volume's record is unreadable", e))?;
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| failed("the volume's record is not JSON", e))?;
        let n = |k: &str| {
            v.get(k)
                .and_then(Value::as_u64)
                .ok_or_else(|| VolumeFail::Failed(format!("the volume's record lacks `{k}`")))
        };
        Ok(Meta {
            quota: n("quota")?,
            used: n("used")?,
            entries: n("entries")?,
            // A record without a role is a worktree copy: the login role is never implied.
            login: v.get("role").and_then(Value::as_str) == Some(ROLE_LOGIN),
        })
    }

    fn write(&self, vol: &Path) -> Result<(), VolumeFail> {
        let tmp = vol.join("meta.json.tmp");
        let body = json!({"quota": self.quota, "used": self.used, "entries": self.entries,
            "role": if self.login { ROLE_LOGIN } else { ROLE_WORKTREE }});
        fs::write(&tmp, body.to_string()).map_err(|e| failed("the volume's record", e))?;
        fs::rename(&tmp, vol.join("meta.json")).map_err(|e| failed("the volume's record", e))
    }
}

impl VolumeStore {
    pub fn new(root: PathBuf, defeat: VolumeDefeat) -> VolumeStore {
        VolumeStore {
            root,
            defeat,
            #[cfg(test)]
            between_walk_and_open: None,
        }
    }

    /// Open a file the read's walk listed. See `open_walked_file`.
    fn open_read(&self, tree: &Path, rel: &str) -> Result<fs::File, VolumeFail> {
        #[cfg(debug_assertions)]
        if self.defeat == VolumeDefeat::OpenByPath {
            return fs::File::open(tree.join(rel)).map_err(|e| failed("the file", e));
        }
        open_walked_file(tree, rel)
    }

    fn principal_dir(&self, principal: &str) -> PathBuf {
        self.root
            .join(hex::encode(Sha256::digest(principal.as_bytes())))
    }

    fn names(&self, principal: &str) -> Result<Vec<String>, VolumeFail> {
        let dir = self.principal_dir(principal);
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(failed("the volumes are unreadable", e)),
        };
        let mut out = Vec::new();
        for entry in rd {
            let entry = entry.map_err(|e| failed("the volumes are unreadable", e))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if valid_name_chars(&name) {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }

    fn name_of(req: &Value) -> Result<String, VolumeFail> {
        let name = req
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| refuse("name", "a volume query names the volume"))?;
        if !valid_name_chars(name) {
            return Err(refuse(
                "volume-name",
                &format!(
                    "{name:?} is not `{VOLUME_PREFIX}` then letters, digits, `-` or `_` (at most {MAX_NAME_BYTES} bytes)"
                ),
            ));
        }
        Ok(name.to_owned())
    }

    /// Serve one volume query. `principal` comes from the gate, never from the line.
    pub fn serve(&self, principal: &str, query: &str, req: &Value) -> Result<Value, VolumeFail> {
        if !is_agent_volume_query(query) {
            return Err(refuse(
                "query",
                &format!("{query:?} is not a query this server serves"),
            ));
        }
        let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
        match query {
            "agent_volume_create" => self.create(principal, req),
            "agent_volume_put" => self.put(principal, req),
            "agent_volume_remove" => self.remove(principal, req),
            "agent_volume_read" => self.read(principal, req),
            _ => self.list(principal, req),
        }
    }

    fn create(&self, principal: &str, req: &Value) -> Result<Value, VolumeFail> {
        let name = Self::name_of(req)?;
        let quota = req
            .get("quota_bytes")
            .and_then(Value::as_u64)
            .ok_or_else(|| refuse("quota_bytes", "a create names its byte quota as a number"))?;
        if quota == 0 || quota > MAX_VOLUME_BYTES {
            return Err(refuse(
                "volume-quota",
                &format!("a quota of {quota} bytes is not 1 to {MAX_VOLUME_BYTES}"),
            ));
        }
        let login = match req.get("role") {
            None => false,
            Some(Value::String(r)) if r == ROLE_WORKTREE => false,
            Some(Value::String(r)) if r == ROLE_LOGIN => true,
            Some(other) => {
                return Err(refuse(
                    "volume-role",
                    &format!("{other} is not `{ROLE_WORKTREE}` or `{ROLE_LOGIN}`"),
                ))
            }
        };
        if self.names(principal)?.len() >= MAX_VOLUMES {
            return Err(refuse(
                "volume-limit",
                &format!("the principal already holds {MAX_VOLUMES} volumes"),
            ));
        }
        let pdir = self.principal_dir(principal);
        fs::create_dir_all(&pdir).map_err(|e| failed("the volume root", e))?;
        let vol = pdir.join(&name);
        match fs::create_dir(&vol) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(refuse(
                    "volume-exists",
                    &format!("{name} exists; a volume is never reused"),
                ))
            }
            Err(e) => return Err(failed("the volume", e)),
        }
        let made = fs::create_dir(vol.join("tree")).map_err(|e| failed("the volume", e));
        let made = made.and_then(|()| {
            Meta {
                quota,
                used: 0,
                entries: 0,
                login,
            }
            .write(&vol)
        });
        if let Err(e) = made {
            // Never leave a half-made volume behind.
            let _ = fs::remove_dir_all(&vol);
            return Err(e);
        }
        Ok(json!({"name": name, "quota_bytes": quota,
            "role": if login { ROLE_LOGIN } else { ROLE_WORKTREE }}))
    }

    fn put(&self, principal: &str, req: &Value) -> Result<Value, VolumeFail> {
        let name = Self::name_of(req)?;
        let vol = self.principal_dir(principal).join(&name);
        if !vol.is_dir() {
            return Err(refuse("volume-absent", &format!("{name} does not exist")));
        }
        let path = req
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| refuse("path", "a put names the entry path"))?;
        let mut meta = Meta::read(&vol)?;
        let kind = req
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| refuse("kind", "a put names the entry kind"))?;
        // The login file is admitted only in a login-home volume, only as a file, only at its exact path.
        #[allow(unused_mut)]
        let mut admit_login = meta.login;
        #[cfg(debug_assertions)]
        if self.defeat == VolumeDefeat::AdmitLoginEverywhere {
            admit_login = true;
        }
        let comps = components_checked(path, admit_login && kind == "file")?;
        let tree = vol.join("tree");
        // Every parent must already exist as a real directory. Each is opened relative to the one before
        // with O_NOFOLLOW, so a symlink on the way is never followed, even one swapped in mid-frame.
        let mut parent = open_volume_tree(&tree)?;
        for c in &comps[..comps.len() - 1] {
            parent = match open_dir_at(&parent, c.as_str()) {
                Ok(fd) => fd,
                Err(_) if kind_at(&parent, c) == Some(FileType::Symlink) => {
                    return Err(refuse(
                        "path-through-symlink",
                        &format!("{path:?} passes through a symlink"),
                    ))
                }
                Err(Errno::NOTDIR) => {
                    return Err(refuse(
                        "parent-absent",
                        &format!("a parent of {path:?} is not a directory"),
                    ))
                }
                Err(_) => {
                    return Err(refuse(
                        "parent-absent",
                        &format!("the parent of {path:?} does not exist; send directories first"),
                    ))
                }
            };
        }
        let leaf = comps[comps.len() - 1].as_str();
        let existing = kind_at(&parent, leaf);
        let exists = |e: Errno, what: &str| -> VolumeFail {
            if e == Errno::EXIST {
                refuse("path-exists", &format!("{path:?} exists"))
            } else {
                failed(what, e)
            }
        };
        let add_entry = |meta: &mut Meta| -> Result<(), VolumeFail> {
            if meta.entries >= MAX_ENTRIES {
                return Err(refuse(
                    "volume-entries-exceeded",
                    &format!("the volume holds {MAX_ENTRIES} entries"),
                ));
            }
            meta.entries += 1;
            Ok(())
        };
        let written = match kind {
            "dir" => {
                if existing.is_some() {
                    return Err(refuse("path-exists", &format!("{path:?} exists")));
                }
                add_entry(&mut meta)?;
                rustix::fs::mkdirat(&parent, leaf, Mode::from_raw_mode(0o777))
                    .map_err(|e| exists(e, "the directory"))?;
                0
            }
            "symlink" => {
                if existing.is_some() {
                    return Err(refuse("path-exists", &format!("{path:?} exists")));
                }
                let target = req
                    .get("target")
                    .and_then(Value::as_str)
                    .ok_or_else(|| refuse("target", "a symlink names its target in the volume"))?;
                let t = components_of(target).map_err(|e| match e {
                    VolumeFail::Refused(r) if r.field == "path-secret" => {
                        refuse("path-secret", "the symlink points at a secret")
                    }
                    _ => refuse(
                        "symlink-escapes-volume",
                        &format!("the symlink target {target:?} is not a path inside the volume"),
                    ),
                })?;
                // The link is relative: up to the volume root, then down to the target.
                let mut link = PathBuf::new();
                for _ in 0..comps.len() - 1 {
                    link.push("..");
                }
                for c in &t {
                    link.push(c);
                }
                add_entry(&mut meta)?;
                rustix::fs::symlinkat(&link, &parent, leaf)
                    .map_err(|e| exists(e, "the symlink"))?;
                0
            }
            "file" => {
                let offset = req
                    .get("offset")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| refuse("offset", "a file chunk names its offset"))?;
                let hex_data = req
                    .get("data_hex")
                    .and_then(Value::as_str)
                    .ok_or_else(|| refuse("data_hex", "a file chunk carries its bytes as hex"))?;
                if hex_data.len() > 2 * MAX_CHUNK_BYTES {
                    return Err(refuse(
                        "chunk-too-large",
                        &format!("a chunk is at most {MAX_CHUNK_BYTES} bytes"),
                    ));
                }
                let data = hex::decode(hex_data)
                    .map_err(|_| refuse("data_hex", "the chunk is not hex"))?;
                if meta.used.saturating_add(data.len() as u64) > meta.quota {
                    return Err(refuse(
                        "volume-quota-exceeded",
                        &format!(
                            "{} bytes would pass the {} byte quota; nothing was truncated",
                            meta.used + data.len() as u64,
                            meta.quota
                        ),
                    ));
                }
                let mut f = if offset == 0 {
                    if existing.is_some() {
                        return Err(refuse("path-exists", &format!("{path:?} exists")));
                    }
                    add_entry(&mut meta)?;
                    let fd = rustix::fs::openat(
                        &parent,
                        leaf,
                        OFlags::WRONLY
                            | OFlags::CREATE
                            | OFlags::EXCL
                            | OFlags::NOFOLLOW
                            | OFlags::CLOEXEC,
                        Mode::from_raw_mode(0o666),
                    )
                    .map_err(|e| exists(e, "the file"))?;
                    fs::File::from(fd)
                } else {
                    // Opened with O_NOFOLLOW relative to the parent's descriptor, and checked on the
                    // opened descriptor: a symlink swapped in is refused, never followed.
                    let fd = rustix::fs::openat(
                        &parent,
                        leaf,
                        OFlags::WRONLY
                            | OFlags::APPEND
                            | OFlags::NOFOLLOW
                            | OFlags::NONBLOCK
                            | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(|_| {
                        refuse(
                            "offset-mismatch",
                            "a chunk past offset 0 needs the regular file its earlier chunks made",
                        )
                    })?;
                    let st = rustix::fs::fstat(&fd).map_err(|e| failed("the file", e))?;
                    let len = st.st_size as u64;
                    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile || len != offset
                    {
                        return Err(refuse(
                            "offset-mismatch",
                            &format!("the file is at {len} bytes, the chunk is at {offset}"),
                        ));
                    }
                    fs::File::from(fd)
                };
                f.write_all(&data).map_err(|e| failed("the file", e))?;
                data.len() as u64
            }
            other => {
                return Err(refuse(
                    "kind",
                    &format!("{other:?} is not `dir`, `file` or `symlink`"),
                ))
            }
        };
        meta.used += written;
        meta.write(&vol)?;
        Ok(json!({"name": name, "path": path, "used_bytes": meta.used, "entries": meta.entries}))
    }

    /// `agent_volume_read`: the worktree copy back out, so ctl can return the agent's edits. Two modes.
    /// `what: "tree"` answers a page of the sorted file tree with kind, size, mode and sha256, after `after`.
    /// `what: "file"` answers one chunk of one regular file. Both validate the whole tree first and refuse by
    /// name: a login-home volume (the login is never read back), a symlink, a special file, a secret path, a
    /// path that escapes, a tree over the volume's byte quota or entry bound. Nothing is skipped or clamped.
    fn read(&self, principal: &str, req: &Value) -> Result<Value, VolumeFail> {
        let name = Self::name_of(req)?;
        let vol = self.principal_dir(principal).join(&name);
        if !vol.is_dir() {
            return Err(refuse("volume-absent", &format!("{name} does not exist")));
        }
        let meta = Meta::read(&vol)?;
        if meta.login {
            return Err(refuse(
                "read-login-volume",
                "a login-home volume is never read back",
            ));
        }
        let tree = vol.join("tree");
        let mut found: Vec<(String, TreeItem)> = Vec::new();
        let mut bytes = 0u64;
        walk(open_volume_tree(&tree)?, "", &mut found, &mut bytes)?;
        if found.len() as u64 > MAX_ENTRIES {
            return Err(refuse(
                "volume-entries-exceeded",
                &format!("the copy holds {} entries, over {MAX_ENTRIES}", found.len()),
            ));
        }
        if bytes > meta.quota {
            return Err(refuse(
                "volume-quota-exceeded",
                &format!(
                    "the copy holds {bytes} bytes, over the {} byte quota",
                    meta.quota
                ),
            ));
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        #[cfg(test)]
        if let Some(hook) = &self.between_walk_and_open {
            hook(&tree);
        }
        match req.get("what").and_then(Value::as_str) {
            Some("tree") => {
                let after = req.get("after").and_then(Value::as_str);
                let mut out = Vec::new();
                let mut size = 0usize;
                let mut complete = true;
                let mut next = Value::Null;
                for (rel, item) in found
                    .iter()
                    .filter(|(rel, _)| after.is_none_or(|a| rel.as_str() > a))
                {
                    if !out.is_empty()
                        && (out.len() >= MAX_READ_ENTRIES || size >= MAX_READ_PAGE_BYTES)
                    {
                        complete = false;
                        break;
                    }
                    let entry = item.describe(rel, || self.open_read(&tree, rel))?;
                    size += entry.to_string().len();
                    next = json!(rel);
                    out.push(entry);
                }
                if complete {
                    next = Value::Null;
                }
                Ok(
                    json!({"name": name, "what": "tree", "entries": out, "complete": complete,
                    "next": next, "total_entries": found.len(), "total_bytes": bytes}),
                )
            }
            Some("file") => {
                let path = req
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| refuse("path", "a file read names the path"))?;
                components_of(path)?;
                let offset = req.get("offset").and_then(Value::as_u64).unwrap_or(0);
                match found.iter().find(|(rel, _)| rel == path) {
                    Some((_, TreeItem::File { size, .. })) => {
                        use std::io::{Read, Seek, SeekFrom};
                        if offset > *size {
                            return Err(refuse(
                                "offset-mismatch",
                                &format!("the file has {size} bytes, the read is at {offset}"),
                            ));
                        }
                        let mut f = self.open_read(&tree, path)?;
                        f.seek(SeekFrom::Start(offset))
                            .map_err(|e| failed("the file", e))?;
                        let want = (*size - offset).min(MAX_CHUNK_BYTES as u64) as usize;
                        let mut buf = vec![0u8; want];
                        f.read_exact(&mut buf).map_err(|e| failed("the file", e))?;
                        Ok(
                            json!({"name": name, "what": "file", "path": path, "offset": offset,
                            "size": size, "data_hex": hex::encode(&buf),
                            "complete": offset + want as u64 >= *size}),
                        )
                    }
                    Some(_) => Err(refuse("read-not-file", &format!("{path:?} is not a file"))),
                    None => Err(refuse(
                        "read-path-absent",
                        &format!("{path:?} is not in the copy"),
                    )),
                }
            }
            _ => Err(refuse("what", "a read names `tree` or `file`")),
        }
    }

    fn remove(&self, principal: &str, req: &Value) -> Result<Value, VolumeFail> {
        let name = Self::name_of(req)?;
        let vol = self.principal_dir(principal).join(&name);
        match fs::symlink_metadata(&vol) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json!({"name": name, "removed": false}))
            }
            Err(e) => return Err(failed("the volume", e)),
            Ok(m) if !m.is_dir() => return Err(failed("the volume", "not a directory")),
            Ok(_) => {}
        }
        fs::remove_dir_all(&vol).map_err(|e| failed(&format!("{name} was not removed"), e))?;
        if vol.exists() {
            return Err(failed(&name, "still present after removal"));
        }
        Ok(json!({"name": name, "removed": true}))
    }

    fn list(&self, principal: &str, req: &Value) -> Result<Value, VolumeFail> {
        let prefix = req
            .get("prefix")
            .and_then(Value::as_str)
            .ok_or_else(|| refuse("prefix", "a list names its prefix"))?;
        if !valid_name_chars(prefix) {
            return Err(refuse(
                "volume-prefix",
                &format!("{prefix:?} is not `{VOLUME_PREFIX}` then letters, digits, `-` or `_`"),
            ));
        }
        #[cfg(debug_assertions)]
        if self.defeat == VolumeDefeat::ListNothing {
            return Ok(json!({"prefix": prefix, "volumes": [], "complete": true}));
        }
        let _ = self.defeat;
        let volumes: Vec<String> = self
            .names(principal)?
            .into_iter()
            .filter(|n| n.starts_with(prefix))
            .collect();
        Ok(json!({"prefix": prefix, "volumes": volumes, "complete": true}))
    }
}

/// What the walk found at one path. Symlinks and special files never get this far: they are refused.
enum TreeItem {
    Dir { mode: u32 },
    File { size: u64, mode: u32 },
}

impl TreeItem {
    fn describe(
        &self,
        rel: &str,
        open: impl FnOnce() -> Result<fs::File, VolumeFail>,
    ) -> Result<Value, VolumeFail> {
        Ok(match self {
            TreeItem::Dir { mode } => {
                json!({"path": rel, "kind": "dir", "mode": format!("{mode:o}")})
            }
            TreeItem::File { size, mode } => {
                use std::io::Read;
                let mut f = open()?;
                let mut h = Sha256::new();
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let n = f.read(&mut buf).map_err(|e| failed("the file", e))?;
                    if n == 0 {
                        break;
                    }
                    h.update(&buf[..n]);
                }
                json!({"path": rel, "kind": "file", "size": size, "mode": format!("{mode:o}"),
                    "sha256": hex::encode(h.finalize())})
            }
        })
    }
}

/// Walk the copy without following a link. A symlink, a special file, a secret name, a name that is not UTF-8
/// and a path past the bound are each refused by name.
fn walk(
    dir: OwnedFd,
    rel: &str,
    out: &mut Vec<(String, TreeItem)>,
    bytes: &mut u64,
) -> Result<(), VolumeFail> {
    // The walk reads each directory through the descriptor its parent opened with O_NOFOLLOW, and looks at
    // each entry relative to that descriptor, so a directory swapped for a symlink is never entered.
    let mut rd = rustix::fs::Dir::new(dir).map_err(|e| failed("the copy is unreadable", e))?;
    while let Some(entry) = rd.next() {
        let entry = entry.map_err(|e| failed("the copy is unreadable", e))?;
        let Ok(n) = entry.file_name().to_str() else {
            return Err(refuse(
                "path-escape",
                "an entry name in the copy is not UTF-8",
            ));
        };
        if n == "." || n == ".." {
            continue;
        }
        let path = if rel.is_empty() {
            n.to_owned()
        } else {
            format!("{rel}/{n}")
        };
        if path.len() > MAX_PATH_BYTES {
            return Err(refuse(
                "path-escape",
                "an entry path in the copy is over 4096 bytes",
            ));
        }
        if is_secret_name(n) {
            return Err(refuse(
                "path-secret",
                &format!("{path:?} names a secret `{n}`; it is never read back"),
            ));
        }
        let dfd = rd.fd().map_err(|e| failed("the copy", e))?;
        let m = rustix::fs::statat(dfd, n, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|e| failed("the copy", e))?;
        let ft = FileType::from_raw_mode(m.st_mode);
        let mode = (m.st_mode as u32) & 0o7777;
        if ft == FileType::Symlink {
            return Err(refuse(
                "read-symlink",
                &format!("{path:?} is a symlink; a symlink is never read back"),
            ));
        } else if ft == FileType::Directory {
            out.push((path.clone(), TreeItem::Dir { mode }));
            let sub = open_dir_at(dfd, n).map_err(|e| match e {
                Errno::LOOP | Errno::NOTDIR => refuse(
                    "read-symlink",
                    &format!("{path:?} is a symlink; a symlink is never read back"),
                ),
                e => failed("the copy is unreadable", e),
            })?;
            walk(sub, &path, out, bytes)?;
        } else if ft == FileType::RegularFile {
            let len = m.st_size as u64;
            *bytes = bytes.saturating_add(len);
            out.push((path, TreeItem::File { size: len, mode }));
        } else {
            return Err(refuse(
                "read-special-file",
                &format!("{path:?} is not a file, a directory or a symlink"),
            ));
        }
        if out.len() as u64 > MAX_ENTRIES {
            return Err(refuse(
                "volume-entries-exceeded",
                &format!("the copy holds more than {MAX_ENTRIES} entries"),
            ));
        }
    }
    Ok(())
}

/// The root of a store under `Config::dir`. Exposed for tests that inspect the disk.
pub fn store_root(dir: &Path) -> PathBuf {
    dir.join("agent-volumes")
}

/// True for a name in the agent volume namespace. The server routes such a name to the agent store only,
/// never to the operator's volumes.
pub fn is_agent_volume_name(name: &str) -> bool {
    name.starts_with(VOLUME_PREFIX)
}

/// The data directory of `principal`'s volume `name` under the store `root`, for a job mount. `None` for a
/// name that is not a valid agent volume name, a volume that principal does not hold (another principal's
/// volume is `None`, never found), and a tree that is not a real directory (a symlink is refused).
pub fn tree_dir(root: &Path, principal: &str, name: &str) -> Option<PathBuf> {
    if !valid_name_chars(name) {
        return None;
    }
    let tree = root
        .join(hex::encode(Sha256::digest(principal.as_bytes())))
        .join(name)
        .join("tree");
    let meta = fs::symlink_metadata(&tree).ok()?;
    (meta.is_dir() && !meta.file_type().is_symlink()).then_some(tree)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(tag: &str) -> (VolumeStore, PathBuf) {
        let d = std::env::temp_dir().join(format!("agent-vol-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        (VolumeStore::new(d.clone(), VolumeDefeat::None), d)
    }

    fn call(s: &VolumeStore, who: &str, q: &str, mut v: Value) -> Result<Value, String> {
        v["query"] = json!(q);
        v["protocol"] = json!(1);
        s.serve(who, q, &v).map_err(|e| match e {
            VolumeFail::Refused(r) => r.field,
            VolumeFail::Failed(m) => format!("failed:{m}"),
        })
    }

    fn put(
        s: &VolumeStore,
        name: &str,
        path: &str,
        kind: &str,
        extra: Value,
    ) -> Result<Value, String> {
        let mut v = json!({"name": name, "path": path, "kind": kind});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        call(s, "p", "agent_volume_put", v)
    }

    const N: &str = "ctl-agent-t1-wt";

    fn made(tag: &str, quota: u64) -> (VolumeStore, PathBuf) {
        let (s, d) = store(tag);
        call(
            &s,
            "p",
            "agent_volume_create",
            json!({"name": N, "quota_bytes": quota}),
        )
        .unwrap();
        (s, d)
    }

    #[test]
    fn create_put_list_remove_round_trip() {
        let (s, d) = made("rt", 1024);
        put(&s, N, "src", "dir", json!({})).unwrap();
        put(
            &s,
            N,
            "src/a.txt",
            "file",
            json!({"offset": 0, "data_hex": hex::encode("hel")}),
        )
        .unwrap();
        let r = put(
            &s,
            N,
            "src/a.txt",
            "file",
            json!({"offset": 3, "data_hex": hex::encode("lo")}),
        )
        .unwrap();
        assert_eq!(r["used_bytes"], 5);
        put(&s, N, "link", "symlink", json!({"target": "src/a.txt"})).unwrap();
        let tree = d
            .join(hex::encode(Sha256::digest(b"p")))
            .join(N)
            .join("tree");
        assert_eq!(fs::read(tree.join("src/a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(tree.join("link")).unwrap(), b"hello");
        let l = call(
            &s,
            "p",
            "agent_volume_list",
            json!({"prefix": VOLUME_PREFIX}),
        )
        .unwrap();
        assert_eq!(l["volumes"], json!([N]));
        assert_eq!(
            call(&s, "p", "agent_volume_remove", json!({"name": N})).unwrap()["removed"],
            true
        );
        assert_eq!(
            call(&s, "p", "agent_volume_remove", json!({"name": N})).unwrap()["removed"],
            false
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn malformed_frames_and_bad_names_are_refused_by_name() {
        let (s, d) = store("bad");
        assert_eq!(
            call(&s, "p", "agent_volume_create", json!({})).unwrap_err(),
            "name"
        );
        for bad in ["evil", "ctl-agent-../x", "ctl-agent-a b", "ctl-agent-é"] {
            assert_eq!(
                call(
                    &s,
                    "p",
                    "agent_volume_create",
                    json!({"name": bad, "quota_bytes": 1})
                )
                .unwrap_err(),
                "volume-name",
                "{bad}"
            );
        }
        assert_eq!(
            call(&s, "p", "agent_volume_create", json!({"name": N})).unwrap_err(),
            "quota_bytes"
        );
        assert_eq!(
            call(&s, "p", "agent_volume_nope", json!({})).unwrap_err(),
            "query"
        );
        assert_eq!(
            call(&s, "p", "agent_volume_list", json!({"prefix": "x"})).unwrap_err(),
            "volume-prefix"
        );
        assert_eq!(
            call(&s, "p", "agent_volume_list", json!({})).unwrap_err(),
            "prefix"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_oversize_quota_is_refused_not_clamped() {
        let (s, d) = store("quota");
        for q in [0, MAX_VOLUME_BYTES + 1, u64::MAX] {
            assert_eq!(
                call(
                    &s,
                    "p",
                    "agent_volume_create",
                    json!({"name": N, "quota_bytes": q})
                )
                .unwrap_err(),
                "volume-quota",
                "{q}"
            );
        }
        assert!(call(
            &s,
            "p",
            "agent_volume_list",
            json!({"prefix": VOLUME_PREFIX})
        )
        .unwrap()["volumes"]
            .as_array()
            .unwrap()
            .is_empty());
        call(
            &s,
            "p",
            "agent_volume_create",
            json!({"name": N, "quota_bytes": MAX_VOLUME_BYTES}),
        )
        .unwrap();
        assert_eq!(
            call(
                &s,
                "p",
                "agent_volume_create",
                json!({"name": N, "quota_bytes": 5})
            )
            .unwrap_err(),
            "volume-exists"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_path_escape_is_refused_by_name() {
        let (s, d) = made("esc", 1024);
        for p in ["../x", "/etc/passwd", "a//b", "a/./b", "a/../b", ""] {
            assert_eq!(
                put(&s, N, p, "dir", json!({})).unwrap_err(),
                "path-escape",
                "{p:?}"
            );
        }
        assert_eq!(
            put(&s, N, ".ssh", "dir", json!({})).unwrap_err(),
            "path-secret"
        );
        assert_eq!(
            put(&s, N, "a/id_rsa", "dir", json!({})).unwrap_err(),
            "path-secret"
        );
        assert_eq!(
            put(&s, N, "missing/x", "dir", json!({})).unwrap_err(),
            "parent-absent"
        );
        assert_eq!(put(&s, N, "x", "device", json!({})).unwrap_err(), "kind");
        for t in ["../outside", "/etc/passwd", "a/../../b"] {
            assert_eq!(
                put(&s, N, "l", "symlink", json!({"target": t})).unwrap_err(),
                "symlink-escapes-volume",
                "{t}"
            );
        }
        assert_eq!(
            put(&s, N, "l", "symlink", json!({"target": ".env"})).unwrap_err(),
            "path-secret"
        );
        // Nothing was written outside or inside the tree.
        let tree = d
            .join(hex::encode(Sha256::digest(b"p")))
            .join(N)
            .join("tree");
        assert_eq!(fs::read_dir(tree).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_write_never_passes_through_a_symlink() {
        let (s, d) = made("sym", 1024);
        put(&s, N, "real", "dir", json!({})).unwrap();
        put(&s, N, "l", "symlink", json!({"target": "real"})).unwrap();
        assert_eq!(
            put(&s, N, "l/x", "dir", json!({})).unwrap_err(),
            "path-through-symlink"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_quota_chunks_and_offsets_are_enforced() {
        let (s, d) = made("q", 8);
        let f = |off: u64, n: &str| json!({"offset": off, "data_hex": hex::encode(n)});
        put(&s, N, "a", "file", f(0, "12345")).unwrap();
        assert_eq!(
            put(&s, N, "b", "file", f(0, "6789")).unwrap_err(),
            "volume-quota-exceeded"
        );
        assert_eq!(
            put(&s, N, "a", "file", f(2, "x")).unwrap_err(),
            "offset-mismatch"
        );
        assert_eq!(
            put(&s, N, "a", "file", f(0, "x")).unwrap_err(),
            "path-exists"
        );
        assert_eq!(
            put(&s, N, "c", "file", f(3, "x")).unwrap_err(),
            "offset-mismatch"
        );
        put(&s, N, "a", "file", f(5, "678")).unwrap();
        assert_eq!(
            put(&s, N, "a", "file", f(8, "9")).unwrap_err(),
            "volume-quota-exceeded"
        );
        assert_eq!(
            put(&s, N, "z", "file", json!({"offset": 0, "data_hex": "zz"})).unwrap_err(),
            "data_hex"
        );
        let big = "00".repeat(MAX_CHUNK_BYTES + 1);
        assert_eq!(
            put(&s, N, "z", "file", json!({"offset": 0, "data_hex": big})).unwrap_err(),
            "chunk-too-large"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn another_principal_sees_no_volume_and_removes_nothing() {
        let (s, d) = made("who", 64);
        let l = call(
            &s,
            "other",
            "agent_volume_list",
            json!({"prefix": VOLUME_PREFIX}),
        )
        .unwrap();
        assert_eq!(l["volumes"], json!([]));
        assert_eq!(
            call(&s, "other", "agent_volume_remove", json!({"name": N})).unwrap()["removed"],
            false
        );
        assert_eq!(
            call(
                &s,
                "other",
                "agent_volume_put",
                json!({"name": N, "path": "a", "kind": "dir"})
            )
            .unwrap_err(),
            "volume-absent"
        );
        let l = call(
            &s,
            "p",
            "agent_volume_list",
            json!({"prefix": VOLUME_PREFIX}),
        )
        .unwrap();
        assert_eq!(l["volumes"], json!([N]));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_volume_limit_is_enforced() {
        let (s, d) = store("lim");
        for i in 0..MAX_VOLUMES {
            call(
                &s,
                "p",
                "agent_volume_create",
                json!({"name": format!("ctl-agent-{i}"), "quota_bytes": 1}),
            )
            .unwrap();
        }
        assert_eq!(
            call(
                &s,
                "p",
                "agent_volume_create",
                json!({"name": "ctl-agent-over", "quota_bytes": 1})
            )
            .unwrap_err(),
            "volume-limit"
        );
        let _ = fs::remove_dir_all(&d);
    }

    const LOGIN: &str = "ctl-agent-t1-home";
    const FAKE_LOGIN: &[u8] = b"{\"fake\":\"not-a-real-login\"}";

    fn login_vol(s: &VolumeStore) {
        call(
            s,
            "p",
            "agent_volume_create",
            json!({"name": LOGIN, "quota_bytes": 4096, "role": "login"}),
        )
        .unwrap();
    }

    fn put_login(s: &VolumeStore, vol: &str) -> Result<Value, String> {
        let mut r = put(s, vol, ".claude", "dir", json!({}));
        if r.is_ok() {
            r = put(
                s,
                vol,
                LOGIN_FILE_PATH,
                "file",
                json!({"offset": 0, "data_hex": hex::encode(FAKE_LOGIN)}),
            );
        }
        r
    }

    /// The isolation property: the login lands in the login volume and is refused in the worktree volume.
    fn login_isolation_holds(s: &VolumeStore) -> bool {
        login_vol(s);
        put_login(s, LOGIN).is_ok() && put_login(s, N).err().as_deref() == Some("path-secret")
    }

    #[test]
    fn the_login_file_lands_only_in_the_login_volume() {
        let (s, d) = made("login", 4096);
        assert!(login_isolation_holds(&s));
        let tree = d.join(hex::encode(Sha256::digest(b"p")));
        assert_eq!(
            fs::read(tree.join(LOGIN).join("tree").join(LOGIN_FILE_PATH)).unwrap(),
            FAKE_LOGIN
        );
        assert!(!tree.join(N).join("tree/.claude/.credentials.json").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn every_other_secret_path_stays_refused_in_both_volumes() {
        let (s, d) = made("othersec", 4096);
        login_vol(&s);
        for vol in [N, LOGIN] {
            put(&s, vol, ".claude", "dir", json!({})).unwrap();
            for p in [
                ".credentials.json",
                ".claude/.Credentials.json",
                ".claude/credentials.json",
                ".claude/.env",
                ".claude/id_rsa",
                ".ssh",
                ".aws",
                ".netrc",
                "x.pem",
            ] {
                assert_eq!(
                    put(&s, vol, p, "file", json!({"offset": 0, "data_hex": "00"})).unwrap_err(),
                    "path-secret",
                    "{vol} {p}"
                );
            }
            // The login path as a directory or a symlink is not the login file.
            for kind in ["dir", "symlink"] {
                assert_eq!(
                    put(&s, vol, LOGIN_FILE_PATH, kind, json!({"target": "x"})).unwrap_err(),
                    "path-secret",
                    "{vol} {kind}"
                );
            }
        }
        // A symlink at an ordinary path may not point at the login file.
        assert_eq!(
            put(
                &s,
                LOGIN,
                "l",
                "symlink",
                json!({"target": LOGIN_FILE_PATH})
            )
            .unwrap_err(),
            "path-secret"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_login_volume_is_never_read_back_and_a_bad_role_is_refused() {
        let (s, d) = made("noread", 4096);
        login_vol(&s);
        put_login(&s, LOGIN).unwrap();
        assert_eq!(
            call(
                &s,
                "p",
                "agent_volume_read",
                json!({"name": LOGIN, "what": "tree"})
            )
            .unwrap_err(),
            "read-login-volume"
        );
        assert_eq!(
            call(
                &s,
                "p",
                "agent_volume_create",
                json!({"name": "ctl-agent-r", "quota_bytes": 1, "role": "root"})
            )
            .unwrap_err(),
            "volume-role"
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// Defeat run: with the role check removed the login is admitted in the worktree volume too, and the
    /// isolation property fails.
    #[test]
    fn defeat_run_admitting_the_login_everywhere_breaks_isolation() {
        let (s, d) = made("defl", 4096);
        assert!(login_isolation_holds(&s));
        let _ = fs::remove_dir_all(&d);
        let (_, d2) = made("defl2", 4096);
        let bad = VolumeStore::new(d2.clone(), VolumeDefeat::AdmitLoginEverywhere);
        assert!(
            !login_isolation_holds(&bad),
            "the defeat must let the worktree volume take the login"
        );
        let _ = fs::remove_dir_all(&d2);
    }

    fn read_tree(s: &VolumeStore, extra: Value) -> Result<Value, String> {
        let mut v = json!({"name": N, "what": "tree"});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        call(s, "p", "agent_volume_read", v)
    }

    #[test]
    fn the_copy_reads_back_with_sizes_modes_and_sha256_after_an_edit() {
        let (s, d) = made("rb", 4096);
        put(&s, N, "src", "dir", json!({})).unwrap();
        put(
            &s,
            N,
            "src/a.txt",
            "file",
            json!({"offset": 0, "data_hex": hex::encode("hello")}),
        )
        .unwrap();
        let tree = d
            .join(hex::encode(Sha256::digest(b"p")))
            .join(N)
            .join("tree");
        // The agent edits the copy.
        fs::write(tree.join("src/a.txt"), b"hello edited").unwrap();
        fs::write(tree.join("new.txt"), b"new").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(tree.join("src/a.txt"), fs::Permissions::from_mode(0o644)).unwrap();
        }
        let r = read_tree(&s, json!({})).unwrap();
        let entries = r["entries"].as_array().unwrap();
        let paths: Vec<_> = entries
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["new.txt", "src", "src/a.txt"]);
        assert_eq!(r["complete"], true);
        let a = &entries[2];
        assert_eq!(a["size"], 12);
        assert_eq!(a["sha256"], hex::encode(Sha256::digest(b"hello edited")));
        assert_eq!(a["mode"], "644");
        assert_eq!(entries[1]["kind"], "dir");
        let f = call(
            &s,
            "p",
            "agent_volume_read",
            json!({"name": N, "what": "file", "path": "src/a.txt", "offset": 6}),
        )
        .unwrap();
        assert_eq!(f["data_hex"], hex::encode("edited"));
        assert_eq!(f["complete"], true);
        // A page cursor continues after a path.
        let p = read_tree(&s, json!({"after": "src"})).unwrap();
        assert_eq!(p["entries"].as_array().unwrap().len(), 1);
        let _ = fs::remove_dir_all(&d);
    }

    /// A volume holding the file `a`, a host file outside it, and a hook that swaps `a` for a symlink to
    /// the host file after the read's walk and before its open, as a live job could.
    fn swapped(tag: &str, defeat: VolumeDefeat) -> (VolumeStore, PathBuf) {
        let (_, d) = made(tag, 4096);
        let tree = d
            .join(hex::encode(Sha256::digest(b"p")))
            .join(N)
            .join("tree");
        fs::create_dir(tree.join("src")).unwrap();
        fs::write(tree.join("src/a"), b"inside").unwrap();
        let host = d.join("host-secret");
        fs::write(&host, b"HOSTDATA").unwrap();
        let mut s = VolumeStore::new(d.clone(), defeat);
        s.between_walk_and_open = Some(Box::new(move |tree: &Path| {
            let a = tree.join("src/a");
            if fs::symlink_metadata(&a).is_ok_and(|m| m.is_file()) {
                fs::remove_file(&a).unwrap();
                std::os::unix::fs::symlink(&host, &a).unwrap();
            }
        }));
        (s, d)
    }

    fn read_a(s: &VolumeStore) -> Result<Value, String> {
        call(
            s,
            "p",
            "agent_volume_read",
            json!({"name": N, "what": "file", "path": "src/a"}),
        )
    }

    #[test]
    fn a_symlink_swapped_in_between_check_and_open_is_refused() {
        let (s, d) = swapped("swap", VolumeDefeat::None);
        assert_eq!(read_a(&s).unwrap_err(), "read-symlink");
        // The tree page hashes each file through the same open.
        let tree = d
            .join(hex::encode(Sha256::digest(b"p")))
            .join(N)
            .join("tree");
        fs::remove_file(tree.join("src/a")).unwrap();
        fs::write(tree.join("src/a"), b"inside").unwrap();
        assert_eq!(read_tree(&s, json!({})).unwrap_err(), "read-symlink");
        let _ = fs::remove_dir_all(&d);
    }

    /// Defeat run: with the open by path restored, the swapped link is followed and the host file is read.
    #[test]
    fn defeat_run_an_open_by_path_reads_the_host_file_through_a_swapped_symlink() {
        let (s, d) = swapped("swapdef", VolumeDefeat::OpenByPath);
        let r = read_a(&s).expect("the defeat must follow the link");
        let got = hex::decode(r["data_hex"].as_str().unwrap()).unwrap();
        assert_eq!(got, b"HOSTDA", "the defeat reads the host file's bytes");
        let _ = fs::remove_dir_all(&d);
    }

    /// An append whose file a live job swapped for a symlink is refused on the opened descriptor, and the
    /// host file is never written.
    #[test]
    fn an_append_to_a_file_swapped_for_a_symlink_never_writes_the_host_file() {
        let (s, d) = made("swapput", 4096);
        put(
            &s,
            N,
            "f",
            "file",
            json!({"offset": 0, "data_hex": hex::encode("abc")}),
        )
        .unwrap();
        let tree = d
            .join(hex::encode(Sha256::digest(b"p")))
            .join(N)
            .join("tree");
        let host = d.join("host-file");
        fs::write(&host, b"xyz").unwrap();
        fs::remove_file(tree.join("f")).unwrap();
        std::os::unix::fs::symlink(&host, tree.join("f")).unwrap();
        assert_eq!(
            put(
                &s,
                N,
                "f",
                "file",
                json!({"offset": 3, "data_hex": hex::encode("def")})
            )
            .unwrap_err(),
            "offset-mismatch"
        );
        assert_eq!(fs::read(&host).unwrap(), b"xyz");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_read_refuses_symlinks_secrets_specials_and_oversize_trees_by_name() {
        let (s, d) = made("rbref", 8);
        let tree = d
            .join(hex::encode(Sha256::digest(b"p")))
            .join(N)
            .join("tree");
        fs::write(tree.join("a"), b"1234").unwrap();
        assert!(read_tree(&s, json!({})).is_ok());
        // Over the quota: the agent grew the copy.
        fs::write(tree.join("big"), b"123456789").unwrap();
        assert_eq!(
            read_tree(&s, json!({})).unwrap_err(),
            "volume-quota-exceeded"
        );
        fs::remove_file(tree.join("big")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/target", tree.join("l")).unwrap();
        assert_eq!(read_tree(&s, json!({})).unwrap_err(), "read-symlink");
        fs::remove_file(tree.join("l")).unwrap();
        fs::write(tree.join(".env"), b"K=1").unwrap();
        assert_eq!(read_tree(&s, json!({})).unwrap_err(), "path-secret");
        fs::remove_file(tree.join(".env")).unwrap();
        // A unix socket is a special file (bind makes no mknod call, which the namespace guardrail forbids).
        // The socket path is bound through the directory's descriptor to stay under SUN_LEN.
        let dirf = fs::File::open(&tree).unwrap();
        let via = format!(
            "/proc/self/fd/{}/sock",
            std::os::fd::AsRawFd::as_raw_fd(&dirf)
        );
        let sock = std::os::unix::net::UnixListener::bind(via).unwrap();
        assert_eq!(read_tree(&s, json!({})).unwrap_err(), "read-special-file");
        drop(sock);
        fs::remove_file(tree.join("sock")).unwrap();
        assert!(read_tree(&s, json!({})).is_ok());
        for (p, want) in [
            ("../x", "path-escape"),
            ("/abs/path", "path-escape"),
            (".env", "path-secret"),
            ("nope", "read-path-absent"),
        ] {
            assert_eq!(
                call(
                    &s,
                    "p",
                    "agent_volume_read",
                    json!({"name": N, "what": "file", "path": p})
                )
                .unwrap_err(),
                want,
                "{p}"
            );
        }
        assert_eq!(
            call(
                &s,
                "p",
                "agent_volume_read",
                json!({"name": N, "what": "x"})
            )
            .unwrap_err(),
            "what"
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// Defeat run: a list that finds nothing makes a restart reaper leave the leak the real list would find.
    #[test]
    fn defeat_run_a_list_that_finds_nothing_hides_a_leaked_volume() {
        let (s, d) = made("def", 8);
        let real = call(
            &s,
            "p",
            "agent_volume_list",
            json!({"prefix": VOLUME_PREFIX}),
        )
        .unwrap();
        assert_eq!(real["volumes"], json!([N]));
        let blind = VolumeStore::new(d.clone(), VolumeDefeat::ListNothing);
        let hidden = call(
            &blind,
            "p",
            "agent_volume_list",
            json!({"prefix": VOLUME_PREFIX}),
        )
        .unwrap();
        assert_eq!(
            hidden["volumes"],
            json!([]),
            "the defeat must hide the volume"
        );
        let _ = fs::remove_dir_all(&d);
    }
}
